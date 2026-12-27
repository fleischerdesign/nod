//! Disk-backed verified closure spool and bounded-memory delta/dependency
//! planner.
//!
//! Closure pages are validated and spooled to a JSONL file with a fixed-size
//! offset index. Validation, local delta classification, dependency counts and
//! reverse edges are all disk-backed; only bounded ready/in-flight batches,
//! small fixed-size edge-sort runs and a bounded frontier are kept in memory.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nod_domain::artifact::ArtifactHash;
use nod_domain::ports::store_path::{
    StorePathNixPort, StorePathScratchFile, StorePathScratchPort, StorePathStagingPort,
};
use nod_domain::store_path::{
    ClosureDigestAccumulator, StoreClosureEntry, StorePathCancellation, StorePathError,
    StorePathLimits, StorePathValidity,
};

const EDGE_BYTES: usize = 16;
const EDGE_RUN_RECORDS: usize = 8192;
const EDGE_MERGE_FANIN: usize = 16;
const READY_SCAN_BYTES: usize = 512;

const STATE_PRESENT: u8 = 0;
const STATE_PENDING: u8 = 1;
const STATE_IMPORTED: u8 = 2;

/// Best-effort temporary-file tracker; files are removed on drop.
pub(crate) struct TempFiles {
    paths: Vec<PathBuf>,
    scratch: Arc<dyn StorePathScratchPort>,
}

impl std::fmt::Debug for TempFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TempFiles")
            .field("paths", &self.paths)
            .finish()
    }
}

impl TempFiles {
    pub(crate) fn new(scratch: Arc<dyn StorePathScratchPort>) -> Self {
        Self {
            paths: Vec::new(),
            scratch,
        }
    }

    pub(crate) fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    pub(crate) fn forget(&mut self, path: &Path) {
        self.paths.retain(|candidate| candidate != path);
    }

    pub(crate) fn remove(&mut self, path: &Path) {
        let _ = self.scratch.remove_file(path);
        self.forget(path);
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in self.paths.drain(..) {
            let _ = self.scratch.remove_file(&path);
        }
    }
}

fn io_error(context: &str, error: std::io::Error) -> StorePathError {
    if error.kind() == std::io::ErrorKind::StorageFull || error.raw_os_error() == Some(28) {
        StorePathError::DiskSpace {
            required: 0,
            available: 0,
        }
    } else {
        StorePathError::Io(format!("{context}: {error}"))
    }
}

fn plan_fixed_bytes(count: u64) -> Result<u64, StorePathError> {
    let counts_bytes = count
        .checked_mul(4)
        .ok_or_else(|| StorePathError::Limit("closure plan metadata size overflow".into()))?;
    let ready_bytes = count.div_ceil(8);
    count
        .checked_add(counts_bytes)
        .and_then(|bytes| bytes.checked_add(ready_bytes))
        .ok_or_else(|| StorePathError::Limit("closure plan metadata size overflow".into()))
}

fn read_exact_at(
    file: &dyn StorePathScratchFile,
    mut buffer: &mut [u8],
    mut offset: u64,
) -> Result<(), StorePathError> {
    while !buffer.is_empty() {
        let read = file
            .read_at(buffer, offset)
            .map_err(|error| io_error("cannot read spool file", error))?;
        if read == 0 {
            return Err(StorePathError::Io("unexpected end of spool file".into()));
        }
        offset = offset.saturating_add(read as u64);
        buffer = &mut buffer[read..];
    }
    Ok(())
}

fn write_all_at(
    file: &dyn StorePathScratchFile,
    mut buffer: &[u8],
    mut offset: u64,
) -> Result<(), StorePathError> {
    while !buffer.is_empty() {
        let written = file
            .write_at(buffer, offset)
            .map_err(|error| io_error("cannot write spool file", error))?;
        if written == 0 {
            return Err(StorePathError::Io("short write to spool file".into()));
        }
        offset = offset.saturating_add(written as u64);
        buffer = &buffer[written..];
    }
    Ok(())
}

/// Extracts the leading `path` field from a serialized closure entry line.
/// Nix store paths contain no JSON escape characters; fall back to full
/// deserialization if the shape differs.
fn line_path(line: &[u8]) -> Result<String, StorePathError> {
    const PREFIX: &[u8] = b"{\"path\":\"";
    if let Some(rest) = line.strip_prefix(PREFIX) {
        if let Some(end) = rest.iter().position(|byte| *byte == b'"') {
            if let Ok(value) = std::str::from_utf8(&rest[..end]) {
                return Ok(value.to_string());
            }
        }
    }
    let entry: StoreClosureEntry = serde_json::from_slice(line).map_err(|error| {
        StorePathError::Invalid(format!("cannot decode closure spool: {error}"))
    })?;
    Ok(entry.path)
}

fn decode_entry(line: &[u8]) -> Result<StoreClosureEntry, StorePathError> {
    serde_json::from_slice(line)
        .map_err(|error| StorePathError::Invalid(format!("cannot decode closure spool: {error}")))
}

/// Sequential reader over the spool file.
pub(crate) struct SpoolEntryReader {
    reader: BufReader<Box<dyn StorePathScratchFile>>,
    line: Vec<u8>,
    position: u64,
    count: u64,
}

impl SpoolEntryReader {
    /// Returns the next entry, or `None` at the end of the spool.
    pub(crate) fn next_entry(&mut self) -> Result<Option<StoreClosureEntry>, StorePathError> {
        if self.position >= self.count {
            return Ok(None);
        }
        self.line.clear();
        let read = self
            .reader
            .read_until(b'\n', &mut self.line)
            .map_err(|error| io_error("cannot read closure spool", error))?;
        if read == 0 {
            return Err(StorePathError::Io(
                "closure spool ended before its declared entry count".into(),
            ));
        }
        let mut end = self.line.len();
        if self.line.last() == Some(&b'\n') {
            end -= 1;
        }
        if end > 0 && self.line[end - 1] == b'\r' {
            end -= 1;
        }
        if end == 0 {
            return Err(StorePathError::Invalid(
                "closure spool contains an empty entry".into(),
            ));
        }
        let entry = decode_entry(&self.line[..end])?;
        self.position += 1;
        Ok(Some(entry))
    }

    /// Number of entries already yielded.
    pub(crate) fn position(&self) -> u64 {
        self.position
    }
}

/// Streaming writer that creates a spool + fixed-width offset index.
pub(crate) struct ClosureSpoolWriter {
    files: TempFiles,
    scratch: Arc<dyn StorePathScratchPort>,
    spool_path: PathBuf,
    offsets_path: PathBuf,
    spool: BufWriter<Box<dyn StorePathScratchFile>>,
    offsets: BufWriter<Box<dyn StorePathScratchFile>>,
    spool_len: u64,
    count: u64,
    max_bytes: u64,
}

impl ClosureSpoolWriter {
    /// Creates spool and offset files under the staging temp directory with
    /// the configured cumulative metadata byte budget.
    pub(crate) async fn create(
        staging: &dyn StorePathStagingPort,
        limits: &StorePathLimits,
    ) -> Result<Self, StorePathError> {
        let scratch = staging.scratch();
        let spool_path = staging.create_temp_path("closure-spool").await?;
        let offsets_path = staging.create_temp_path("closure-offsets").await?;
        Self::create_with_paths(
            scratch,
            spool_path,
            offsets_path,
            limits.max_closure_spool_bytes,
        )
    }

    pub(crate) fn create_with_paths(
        scratch: Arc<dyn StorePathScratchPort>,
        spool_path: PathBuf,
        offsets_path: PathBuf,
        max_bytes: u64,
    ) -> Result<Self, StorePathError> {
        let mut files = TempFiles::new(scratch.clone());
        files.track(spool_path.clone());
        files.track(offsets_path.clone());
        let spool = BufWriter::new(
            scratch
                .create(&spool_path)
                .map_err(|error| io_error("cannot create closure spool", error))?,
        );
        let offsets = BufWriter::new(
            scratch
                .create(&offsets_path)
                .map_err(|error| io_error("cannot create closure offset index", error))?,
        );
        Ok(Self {
            files,
            scratch,
            spool_path,
            offsets_path,
            spool,
            offsets,
            spool_len: 0,
            count: 0,
            max_bytes,
        })
    }

    /// Appends one sorted entry line and records its byte offset, enforcing
    /// the cumulative spool + offset-index byte cap before writing.
    pub(crate) fn push(&mut self, entry: &StoreClosureEntry) -> Result<(), StorePathError> {
        let line = serde_json::to_vec(entry)
            .map_err(|error| StorePathError::Invalid(error.to_string()))?;
        let new_spool_len = self
            .spool_len
            .checked_add(line.len() as u64)
            .and_then(|bytes| bytes.checked_add(1))
            .ok_or_else(|| StorePathError::Limit("closure spool size overflow".into()))?;
        let new_count = self
            .count
            .checked_add(1)
            .ok_or_else(|| StorePathError::Limit("closure spool entry count overflow".into()))?;
        let index_bytes = new_count
            .checked_add(1)
            .and_then(|entries| entries.checked_mul(8))
            .ok_or_else(|| StorePathError::Limit("closure offset index size overflow".into()))?;
        let total = new_spool_len
            .checked_add(index_bytes)
            .ok_or_else(|| StorePathError::Limit("closure spool size overflow".into()))?;
        if total > self.max_bytes {
            return Err(StorePathError::Limit(format!(
                "closure spool metadata {total} bytes exceeds max_closure_spool_bytes {}",
                self.max_bytes
            )));
        }
        self.offsets
            .write_all(&self.spool_len.to_le_bytes())
            .map_err(|error| io_error("cannot write closure offset index", error))?;
        self.spool
            .write_all(&line)
            .and_then(|_| self.spool.write_all(b"\n"))
            .map_err(|error| io_error("cannot write closure spool", error))?;
        self.spool_len = new_spool_len;
        self.count = new_count;
        Ok(())
    }

    /// Flushes buffered spool writes so quota checks observe current bytes.
    pub(crate) fn flush(&mut self) -> Result<(), StorePathError> {
        self.spool
            .flush()
            .map_err(|error| io_error("cannot flush closure spool", error))?;
        self.offsets
            .flush()
            .map_err(|error| io_error("cannot flush closure offset index", error))
    }

    /// Flushes files and appends the terminating spool-length sentinel.
    pub(crate) fn finish(mut self) -> Result<ClosureSpool, StorePathError> {
        self.spool
            .flush()
            .map_err(|error| io_error("cannot flush closure spool", error))?;
        self.offsets
            .write_all(&self.spool_len.to_le_bytes())
            .map_err(|error| io_error("cannot write closure offset sentinel", error))?;
        self.offsets
            .flush()
            .map_err(|error| io_error("cannot flush closure offset index", error))?;
        let spool_file = self
            .scratch
            .open_read(&self.spool_path)
            .map_err(|error| io_error("cannot reopen closure spool", error))?;
        let offsets_file = self
            .scratch
            .open_read(&self.offsets_path)
            .map_err(|error| io_error("cannot reopen closure offset index", error))?;
        Ok(ClosureSpool {
            _files: self.files,
            scratch: self.scratch,
            spool_path: self.spool_path,
            spool_file,
            offsets_file,
            count: self.count,
            spool_len: self.spool_len,
        })
    }
}

/// Disk-backed verified closure spool with O(1)-memory path lookup.
pub(crate) struct ClosureSpool {
    _files: TempFiles,
    scratch: Arc<dyn StorePathScratchPort>,
    spool_path: PathBuf,
    spool_file: Box<dyn StorePathScratchFile>,
    offsets_file: Box<dyn StorePathScratchFile>,
    count: u64,
    spool_len: u64,
}

impl ClosureSpool {
    /// Number of entries in the spool.
    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    fn sibling_path(&self, suffix: &str) -> PathBuf {
        let parent = self.spool_path.parent().unwrap_or_else(|| Path::new("."));
        let name = self
            .spool_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("closure-spool");
        parent.join(format!("{name}.{suffix}"))
    }

    pub(crate) fn derive_path(&self, suffix: &str) -> PathBuf {
        self.sibling_path(suffix)
    }

    /// Opens a sequential entry reader from the beginning of the spool.
    pub(crate) fn reader(&self) -> Result<SpoolEntryReader, StorePathError> {
        Ok(SpoolEntryReader {
            reader: BufReader::new(
                self.scratch
                    .open_read(&self.spool_path)
                    .map_err(|error| io_error("cannot open closure spool", error))?,
            ),
            line: Vec::new(),
            position: 0,
            count: self.count,
        })
    }

    fn offset_at(&self, index: u64) -> Result<u64, StorePathError> {
        if index > self.count {
            return Err(StorePathError::Invalid(format!(
                "spool offset index {index} out of bounds"
            )));
        }
        let mut bytes = [0u8; 8];
        read_exact_at(&*self.offsets_file, &mut bytes, index * 8)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn record_bounds(&self, index: u64) -> Result<(u64, u64), StorePathError> {
        if index >= self.count {
            return Err(StorePathError::Invalid(format!(
                "spool entry index {index} out of bounds"
            )));
        }
        let start = self.offset_at(index)?;
        let end = self.offset_at(index + 1)?;
        if end <= start || end > self.spool_len {
            return Err(StorePathError::Io(
                "closure offset index is inconsistent with spool length".into(),
            ));
        }
        Ok((start, end))
    }

    /// Reads and decodes one entry by index with one pread of its line.
    pub(crate) fn entry_at(&self, index: u64) -> Result<StoreClosureEntry, StorePathError> {
        let (start, end) = self.record_bounds(index)?;
        let length = usize::try_from(end - start).map_err(|_| {
            StorePathError::Limit("closure entry line exceeds addressable size".into())
        })?;
        let mut line = vec![0u8; length];
        read_exact_at(&*self.spool_file, &mut line, start)?;
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        decode_entry(&line)
    }

    fn path_at(&self, index: u64) -> Result<String, StorePathError> {
        let (start, end) = self.record_bounds(index)?;
        let length = usize::try_from(end - start).map_err(|_| {
            StorePathError::Limit("closure entry line exceeds addressable size".into())
        })?;
        let mut line = vec![0u8; length];
        read_exact_at(&*self.spool_file, &mut line, start)?;
        line_path(&line)
    }

    /// Binary-searches the sorted spool for `path` using the offset index.
    pub(crate) fn path_index(&self, path: &str) -> Result<Option<u64>, StorePathError> {
        let mut low = 0u64;
        let mut high = self.count;
        while low < high {
            let mid = low + (high - low) / 2;
            let candidate = self.path_at(mid)?;
            match candidate.as_str().cmp(path) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(Some(mid)),
            }
        }
        Ok(None)
    }

    pub(crate) fn entry_for_path(
        &self,
        path: &str,
    ) -> Result<Option<StoreClosureEntry>, StorePathError> {
        match self.path_index(path)? {
            Some(index) => Ok(Some(self.entry_at(index)?)),
            None => Ok(None),
        }
    }

    /// Validates a complete spool: streamed digest equality, root presence and
    /// closure reference membership, with bounded memory.
    pub(crate) fn validate_verified(
        &self,
        root: &str,
        limits: &StorePathLimits,
        expected_digest: Option<ArtifactHash>,
        page_digest: ArtifactHash,
    ) -> Result<ArtifactHash, StorePathError> {
        if self.count == 0 {
            return Err(StorePathError::Closure("closure contains no paths".into()));
        }
        if self.count > limits.max_closure_paths as u64 {
            return Err(StorePathError::Limit(format!(
                "closure has {} paths, maximum is {}",
                self.count, limits.max_closure_paths
            )));
        }
        let mut accumulator = ClosureDigestAccumulator::new(root, limits)?;
        let mut reader = self.reader()?;
        let mut root_seen = false;
        let mut cached_path: Option<String> = None;
        let mut cached_index = 0u64;
        while let Some(entry) = reader.next_entry()? {
            if entry.path == root {
                root_seen = true;
            }
            for reference in &entry.references {
                let found = if cached_path.as_deref() == Some(reference.as_str()) {
                    Some(cached_index)
                } else {
                    let index = self.path_index(reference)?;
                    if let Some(index) = index {
                        cached_path = Some(reference.clone());
                        cached_index = index;
                    }
                    index
                };
                if found.is_none() {
                    return Err(StorePathError::Closure(format!(
                        "path `{}` references `{reference}` which is missing from the closure",
                        entry.path
                    )));
                }
            }
            accumulator.push_entry(&entry)?;
        }
        if reader.position() != self.count {
            return Err(StorePathError::Closure(format!(
                "closure spool has {} entries, expected {}",
                reader.position(),
                self.count
            )));
        }
        if !root_seen {
            return Err(StorePathError::Closure(format!(
                "root `{root}` is not part of the closure"
            )));
        }
        let digest = accumulator.finish()?;
        if digest != page_digest {
            return Err(StorePathError::ClosureMismatch(
                "recomputed closure digest does not match signed page digest".into(),
            ));
        }
        if let Some(expected) = expected_digest {
            if digest != expected {
                return Err(StorePathError::ClosureMismatch(format!(
                    "closure digest {digest} does not match expected {expected}"
                )));
            }
        }
        Ok(digest)
    }
}

/// Delta summary computed without retaining closure entries in memory.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeltaStats {
    pub(crate) present: u64,
    pub(crate) missing: u64,
    pub(crate) bytes_missing: u64,
    /// Largest `min(max_parallel_paths, missing)` NAR sizes, descending.
    pub(crate) largest_missing_sizes: Vec<u64>,
}

#[derive(Clone, Copy, Debug)]
struct Edge {
    dep: u64,
    child: u64,
}

impl Edge {
    fn encode(self) -> [u8; EDGE_BYTES] {
        let mut bytes = [0u8; EDGE_BYTES];
        bytes[..8].copy_from_slice(&self.dep.to_le_bytes());
        bytes[8..].copy_from_slice(&self.child.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8; EDGE_BYTES]) -> Self {
        let mut dep = [0u8; 8];
        let mut child = [0u8; 8];
        dep.copy_from_slice(&bytes[..8]);
        child.copy_from_slice(&bytes[8..]);
        Self {
            dep: u64::from_le_bytes(dep),
            child: u64::from_le_bytes(child),
        }
    }
}

fn read_edge<R: Read>(reader: &mut R) -> Result<Option<Edge>, StorePathError> {
    let mut bytes = [0u8; EDGE_BYTES];
    let mut read = 0usize;
    while read < EDGE_BYTES {
        let count = reader
            .read(&mut bytes[read..])
            .map_err(|error| io_error("cannot read closure edge file", error))?;
        if count == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(StorePathError::Io("truncated closure edge record".into()));
        }
        read += count;
    }
    Ok(Some(Edge::decode(&bytes)))
}

fn merge_edge_runs(
    runs: &[PathBuf],
    destination: &Path,
    scratch: &Arc<dyn StorePathScratchPort>,
) -> Result<(), StorePathError> {
    let mut readers: Vec<BufReader<Box<dyn StorePathScratchFile>>> = Vec::with_capacity(runs.len());
    let mut heap: BinaryHeap<Reverse<(u64, u64, usize)>> = BinaryHeap::new();
    for (index, path) in runs.iter().enumerate() {
        let file = scratch
            .open_read(path)
            .map_err(|error| io_error("cannot open closure edge run", error))?;
        let mut reader = BufReader::new(file);
        if let Some(edge) = read_edge(&mut reader)? {
            heap.push(Reverse((edge.dep, edge.child, index)));
        }
        readers.push(reader);
    }
    let file = scratch
        .create(destination)
        .map_err(|error| io_error("cannot create sorted closure edge file", error))?;
    let mut writer = BufWriter::new(file);
    while let Some(Reverse((dep, child, index))) = heap.pop() {
        writer
            .write_all(&Edge { dep, child }.encode())
            .map_err(|error| io_error("cannot write sorted closure edge file", error))?;
        if let Some(edge) = read_edge(&mut readers[index])? {
            heap.push(Reverse((edge.dep, edge.child, index)));
        }
    }
    writer
        .flush()
        .map_err(|error| io_error("cannot flush sorted closure edge file", error))?;
    Ok(())
}

/// Bounded-memory external sort of reverse dependency edges by `(dep, child)`.
struct EdgeSorter {
    files: TempFiles,
    scratch: Arc<dyn StorePathScratchPort>,
    base_path: PathBuf,
    final_path: PathBuf,
    buffer: Vec<Edge>,
    runs: Vec<PathBuf>,
    sequence: u64,
    count: u64,
    fixed_bytes: u64,
    max_bytes: u64,
}

impl EdgeSorter {
    fn new(
        scratch: Arc<dyn StorePathScratchPort>,
        base_path: PathBuf,
        final_path: PathBuf,
        fixed_bytes: u64,
        max_bytes: u64,
    ) -> Self {
        Self {
            files: TempFiles::new(scratch.clone()),
            scratch,
            base_path,
            final_path,
            buffer: Vec::with_capacity(EDGE_RUN_RECORDS),
            runs: Vec::new(),
            sequence: 0,
            count: 0,
            fixed_bytes,
            max_bytes,
        }
    }

    fn next_run_path(&mut self) -> PathBuf {
        let path = self.base_path.with_file_name(format!(
            "{}-run-{}",
            self.base_path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("edges"),
            self.sequence
        ));
        self.sequence = self.sequence.saturating_add(1);
        self.files.track(path.clone());
        path
    }

    fn push(&mut self, edge: Edge) -> Result<(), StorePathError> {
        let next_count = self
            .count
            .checked_add(1)
            .ok_or_else(|| StorePathError::Limit("closure edge count overflow".into()))?;
        // Edge sorting keeps sorted runs plus the merged output on disk at
        // peak; reserve a conservative 2x edge-byte budget along with the
        // fixed state/count/ready index files.
        let peak_edges = next_count
            .checked_mul(EDGE_BYTES as u64)
            .and_then(|bytes| bytes.checked_mul(2))
            .ok_or_else(|| StorePathError::Limit("closure plan edge bytes overflow".into()))?;
        let total = self
            .fixed_bytes
            .checked_add(peak_edges)
            .ok_or_else(|| StorePathError::Limit("closure plan metadata size overflow".into()))?;
        if total > self.max_bytes {
            return Err(StorePathError::Limit(format!(
                "closure plan metadata {total} bytes exceeds max_plan_metadata_bytes {}",
                self.max_bytes
            )));
        }
        self.buffer.push(edge);
        self.count = next_count;
        if self.buffer.len() >= EDGE_RUN_RECORDS {
            self.flush_run()?;
        }
        Ok(())
    }

    fn flush_run(&mut self) -> Result<(), StorePathError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.buffer
            .sort_unstable_by_key(|edge| (edge.dep, edge.child));
        let path = self.next_run_path();
        write_edge_file(&self.scratch, &path, &mut self.buffer)?;
        self.runs.push(path);
        Ok(())
    }

    fn finish(mut self) -> Result<u64, StorePathError> {
        if self.runs.is_empty() {
            self.buffer
                .sort_unstable_by_key(|edge| (edge.dep, edge.child));
            write_edge_file(&self.scratch, &self.final_path, &mut self.buffer)?;
            return Ok(self.count);
        }
        if !self.buffer.is_empty() {
            self.flush_run()?;
        }
        while self.runs.len() > EDGE_MERGE_FANIN {
            let mut next_runs = Vec::new();
            let chunks: Vec<Vec<PathBuf>> = self
                .runs
                .chunks(EDGE_MERGE_FANIN)
                .map(|chunk| chunk.to_vec())
                .collect();
            for chunk in chunks {
                let merged = self.next_run_path();
                merge_edge_runs(&chunk, &merged, &self.scratch)?;
                for path in &chunk {
                    self.files.remove(path);
                }
                next_runs.push(merged);
            }
            self.runs = next_runs;
        }
        merge_edge_runs(&self.runs, &self.final_path, &self.scratch)?;
        for path in &self.runs {
            self.files.remove(path);
        }
        Ok(self.count)
    }
}

fn write_edge_file(
    scratch: &Arc<dyn StorePathScratchPort>,
    path: &Path,
    edges: &mut Vec<Edge>,
) -> Result<(), StorePathError> {
    let file = scratch
        .create(path)
        .map_err(|error| io_error("cannot create closure edge run", error))?;
    let mut writer = BufWriter::new(file);
    for edge in edges.iter() {
        writer
            .write_all(&edge.encode())
            .map_err(|error| io_error("cannot write closure edge run", error))?;
    }
    writer
        .flush()
        .map_err(|error| io_error("cannot flush closure edge run", error))?;
    edges.clear();
    Ok(())
}

/// Disk-backed delta/dependency plan for a verified closure.
pub(crate) struct ClosurePlan {
    spool: Arc<ClosureSpool>,
    _files: TempFiles,
    states: Box<dyn StorePathScratchFile>,
    counts: Box<dyn StorePathScratchFile>,
    edges: Box<dyn StorePathScratchFile>,
    ready: Box<dyn StorePathScratchFile>,
    count: u64,
    remaining: u64,
    ready_bits: u64,
    edge_count: u64,
    fallback: bool,
    fallback_group: Vec<u64>,
    fallback_cursor: usize,
    stats: DeltaStats,
}

impl ClosurePlan {
    /// Classifies local presence, builds deterministic dependency counts and
    /// reverse edges, and initializes the ready frontier, all on disk.
    pub(crate) async fn build(
        spool: Arc<ClosureSpool>,
        nix: &dyn StorePathNixPort,
        max_parallel_paths: usize,
        limits: &StorePathLimits,
        staging: &dyn StorePathStagingPort,
        min_free_bytes: u64,
        cancellation: &StorePathCancellation,
    ) -> Result<Self, StorePathError> {
        let count = spool.count();
        let fixed_bytes = plan_fixed_bytes(count)?;
        if fixed_bytes > limits.max_plan_metadata_bytes {
            return Err(StorePathError::Limit(format!(
                "closure plan metadata {fixed_bytes} bytes exceeds max_plan_metadata_bytes {}",
                limits.max_plan_metadata_bytes
            )));
        }
        if min_free_bytes > 0 {
            let available = staging.available_bytes().await?;
            let required = fixed_bytes.saturating_add(min_free_bytes);
            if available < required {
                return Err(StorePathError::DiskSpace {
                    required,
                    available,
                });
            }
        }
        let scratch = staging.scratch();
        let mut files = TempFiles::new(scratch.clone());
        let states_path = spool.derive_path("states");
        files.track(states_path.clone());
        let mut states_writer = BufWriter::new(
            scratch
                .create(&states_path)
                .map_err(|error| io_error("cannot create closure state index", error))?,
        );
        let mut present = 0u64;
        let mut missing = 0u64;
        let mut bytes_missing = 0u64;
        let mut largest: Vec<u64> = Vec::with_capacity(max_parallel_paths.max(1));
        let mut reader = spool.reader()?;
        let mut index = 0u64;
        const CLASSIFY_BATCH: usize = 256;
        let mut entries_batch: Vec<StoreClosureEntry> = Vec::with_capacity(CLASSIFY_BATCH);
        loop {
            entries_batch.clear();
            while entries_batch.len() < CLASSIFY_BATCH {
                match reader.next_entry()? {
                    Some(entry) => entries_batch.push(entry),
                    None => break,
                }
            }
            if entries_batch.is_empty() {
                break;
            }
            cancellation.check()?;
            if min_free_bytes > 0 {
                let available = staging.available_bytes().await?;
                if available < min_free_bytes {
                    return Err(StorePathError::DiskSpace {
                        required: min_free_bytes,
                        available,
                    });
                }
            }
            let outcomes = nix.classify_paths_batch(&entries_batch).await?;
            if outcomes.len() != entries_batch.len() {
                return Err(StorePathError::Io(
                    "batched path classification returned a mismatched result count".into(),
                ));
            }
            for (entry, validity) in entries_batch.iter().zip(outcomes) {
                let state = match validity {
                    StorePathValidity::Valid => {
                        present = present.saturating_add(1);
                        STATE_PRESENT
                    }
                    StorePathValidity::Conflict => {
                        return Err(StorePathError::PathConflict(format!(
                            "local store path `{}` has a different NAR hash than the verified closure",
                            entry.path
                        )))
                    }
                    StorePathValidity::Missing | StorePathValidity::Invalid => {
                        missing = missing.saturating_add(1);
                        bytes_missing =
                            bytes_missing.checked_add(entry.nar_size).ok_or_else(|| {
                                StorePathError::Limit("missing NAR bytes overflow u64".into())
                            })?;
                        largest.push(entry.nar_size);
                        largest.sort_unstable_by(|left, right| right.cmp(left));
                        largest.truncate(max_parallel_paths.max(1));
                        STATE_PENDING
                    }
                };
                states_writer
                    .write_all(&[state])
                    .map_err(|error| io_error("cannot write closure state index", error))?;
                index = index.saturating_add(1);
            }
        }
        states_writer
            .flush()
            .map_err(|error| io_error("cannot flush closure state index", error))?;
        if index != count {
            return Err(StorePathError::Closure(format!(
                "closure spool has {index} entries, expected {count}"
            )));
        }
        let stats = DeltaStats {
            present,
            missing,
            bytes_missing,
            largest_missing_sizes: largest,
        };

        let counts_path = spool.derive_path("counts");
        let edges_path = spool.derive_path("edges");
        let ready_path = spool.derive_path("ready");
        files.track(counts_path.clone());
        files.track(edges_path.clone());
        files.track(ready_path.clone());

        let states = scratch
            .open_read_write(&states_path)
            .map_err(|error| io_error("cannot open closure state index", error))?;
        if missing == 0 {
            for path in [&counts_path, &edges_path, &ready_path] {
                scratch
                    .create(path)
                    .map_err(|error| io_error("cannot create plan index", error))?;
            }
            return Ok(Self {
                spool,
                _files: files,
                states,
                counts: scratch
                    .open_read(&counts_path)
                    .map_err(|error| io_error("cannot open closure count index", error))?,
                edges: scratch
                    .open_read(&edges_path)
                    .map_err(|error| io_error("cannot open closure edge file", error))?,
                ready: scratch
                    .open_read(&ready_path)
                    .map_err(|error| io_error("cannot open closure ready index", error))?,
                count,
                remaining: 0,
                ready_bits: 0,
                edge_count: 0,
                fallback: false,
                fallback_group: Vec::new(),
                fallback_cursor: 0,
                stats,
            });
        }

        let mut counts_writer = BufWriter::new(
            scratch
                .create(&counts_path)
                .map_err(|error| io_error("cannot create closure count index", error))?,
        );
        let mut state_reader = BufReader::new(
            scratch
                .open_read(&states_path)
                .map_err(|error| io_error("cannot open closure state index", error))?,
        );
        let mut edge_sorter = EdgeSorter::new(
            scratch.clone(),
            spool.derive_path("edges"),
            edges_path.clone(),
            fixed_bytes,
            limits.max_plan_metadata_bytes,
        );
        let mut reader = spool.reader()?;
        let mut index = 0u64;
        let mut cached_path: Option<String> = None;
        let mut cached_index = 0u64;
        while let Some(entry) = reader.next_entry()? {
            cancellation.check()?;
            if index.is_multiple_of(1024) && min_free_bytes > 0 {
                let available = staging.available_bytes().await?;
                if available < min_free_bytes {
                    return Err(StorePathError::DiskSpace {
                        required: min_free_bytes,
                        available,
                    });
                }
            }
            let mut state = [0u8; 1];
            state_reader
                .read_exact(&mut state)
                .map_err(|error| io_error("cannot read closure state index", error))?;
            let mut dependencies = 0u32;
            if state[0] == STATE_PENDING {
                for reference in &entry.references {
                    if reference == &entry.path {
                        continue;
                    }
                    let reference_index = if cached_path.as_deref() == Some(reference.as_str()) {
                        Some(cached_index)
                    } else {
                        let found = spool.path_index(reference)?;
                        if let Some(found) = found {
                            cached_path = Some(reference.clone());
                            cached_index = found;
                        }
                        found
                    };
                    let Some(reference_index) = reference_index else {
                        return Err(StorePathError::Closure(format!(
                            "path `{}` references `{reference}` which is missing from the closure",
                            entry.path
                        )));
                    };
                    let mut ref_state = [0u8; 1];
                    read_exact_at(&*states, &mut ref_state, reference_index)?;
                    if ref_state[0] == STATE_PENDING {
                        dependencies = dependencies.checked_add(1).ok_or_else(|| {
                            StorePathError::Limit("closure dependency count overflow".into())
                        })?;
                        edge_sorter.push(Edge {
                            dep: reference_index,
                            child: index,
                        })?;
                    }
                }
            }
            counts_writer
                .write_all(&dependencies.to_le_bytes())
                .map_err(|error| io_error("cannot write closure count index", error))?;
            index = index.saturating_add(1);
        }
        counts_writer
            .flush()
            .map_err(|error| io_error("cannot flush closure count index", error))?;
        let edge_count = edge_sorter.finish()?;
        let ready_len = count.div_ceil(8);
        let mut state_reader = BufReader::new(
            scratch
                .open_read(&states_path)
                .map_err(|error| io_error("cannot open closure state index", error))?,
        );
        let mut counts_reader = BufReader::new(
            scratch
                .open_read(&counts_path)
                .map_err(|error| io_error("cannot open closure count index", error))?,
        );
        let mut ready_writer = BufWriter::new(
            scratch
                .create(&ready_path)
                .map_err(|error| io_error("cannot create closure ready index", error))?,
        );
        let mut ready_bits = 0u64;
        for byte_index in 0..ready_len {
            let mut byte = 0u8;
            for bit in 0..8u64 {
                let entry_index = byte_index * 8 + bit;
                if entry_index >= count {
                    break;
                }
                let mut state = [0u8; 1];
                state_reader
                    .read_exact(&mut state)
                    .map_err(|error| io_error("cannot read closure state index", error))?;
                let mut count_bytes = [0u8; 4];
                counts_reader
                    .read_exact(&mut count_bytes)
                    .map_err(|error| io_error("cannot read closure count index", error))?;
                if state[0] == STATE_PENDING && u32::from_le_bytes(count_bytes) == 0 {
                    byte |= 1 << bit;
                    ready_bits = ready_bits.saturating_add(1);
                }
            }
            ready_writer
                .write_all(&[byte])
                .map_err(|error| io_error("cannot write closure ready index", error))?;
        }
        ready_writer
            .flush()
            .map_err(|error| io_error("cannot flush closure ready index", error))?;
        let staging_stats = staging.stats().await?;
        if staging_stats.effective_max_bytes > 0 {
            let used = staging_stats
                .used_bytes
                .saturating_add(staging_stats.reserved_bytes);
            if used > staging_stats.effective_max_bytes {
                return Err(StorePathError::StagingQuota(format!(
                    "closure plan staging usage {used} bytes exceeds quota {}",
                    staging_stats.effective_max_bytes
                )));
            }
        }

        let counts = scratch
            .open_read_write(&counts_path)
            .map_err(|error| io_error("cannot open closure count index", error))?;
        let edges = scratch
            .open_read(&edges_path)
            .map_err(|error| io_error("cannot open closure edge file", error))?;
        let ready = scratch
            .open_read_write(&ready_path)
            .map_err(|error| io_error("cannot open closure ready index", error))?;
        Ok(Self {
            spool,
            _files: files,
            states,
            counts,
            edges,
            ready,
            count,
            remaining: missing,
            ready_bits,
            edge_count,
            fallback: false,
            fallback_group: Vec::new(),
            fallback_cursor: 0,
            stats,
        })
    }

    /// Delta statistics gathered during plan construction.
    pub(crate) fn stats(&self) -> &DeltaStats {
        &self.stats
    }

    /// Number of missing paths still not marked complete.
    pub(crate) fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Whether the planner has entered deterministic sequential cycle fallback.
    #[cfg(test)]
    pub(crate) fn in_cycle_fallback(&self) -> bool {
        self.fallback
    }

    /// Number of ready bits currently set.
    #[cfg(test)]
    pub(crate) fn ready_count(&self) -> u64 {
        self.ready_bits
    }

    fn state_at(&self, index: u64) -> Result<u8, StorePathError> {
        if index >= self.count {
            return Err(StorePathError::Invalid(format!(
                "closure state index {index} out of bounds"
            )));
        }
        let mut state = [0u8; 1];
        read_exact_at(&*self.states, &mut state, index)?;
        Ok(state[0])
    }

    fn set_state(&self, index: u64, state: u8) -> Result<(), StorePathError> {
        if index >= self.count {
            return Err(StorePathError::Invalid(format!(
                "closure state index {index} out of bounds"
            )));
        }
        write_all_at(&*self.states, &[state], index)
    }

    fn count_at(&self, index: u64) -> Result<u32, StorePathError> {
        if index >= self.count {
            return Err(StorePathError::Invalid(format!(
                "closure count index {index} out of bounds"
            )));
        }
        let mut bytes = [0u8; 4];
        read_exact_at(&*self.counts, &mut bytes, index * 4)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn set_count(&self, index: u64, count: u32) -> Result<(), StorePathError> {
        if index >= self.count {
            return Err(StorePathError::Invalid(format!(
                "closure count index {index} out of bounds"
            )));
        }
        write_all_at(&*self.counts, &count.to_le_bytes(), index * 4)
    }

    fn set_ready_bit(&mut self, index: u64) -> Result<(), StorePathError> {
        let byte_index = index / 8;
        let mut byte = [0u8; 1];
        read_exact_at(&*self.ready, &mut byte, byte_index)?;
        let mask = 1u8 << (index % 8);
        if byte[0] & mask == 0 {
            byte[0] |= mask;
            write_all_at(&*self.ready, &byte, byte_index)?;
            self.ready_bits = self.ready_bits.saturating_add(1);
        }
        Ok(())
    }

    fn clear_ready_bit(&mut self, index: u64) -> Result<bool, StorePathError> {
        let byte_index = index / 8;
        let mut byte = [0u8; 1];
        read_exact_at(&*self.ready, &mut byte, byte_index)?;
        let mask = 1u8 << (index % 8);
        if byte[0] & mask != 0 {
            byte[0] &= !mask;
            write_all_at(&*self.ready, &byte, byte_index)?;
            self.ready_bits = self.ready_bits.saturating_sub(1);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Selects up to `max_paths` ready entries in deterministic path order.
    /// When no ready path remains (cycles or nodes blocked by cycles), selects
    /// one bottom strongly connected component (SCC) and returns its pending
    /// members one at a time in deterministic path order. Once that SCC is
    /// complete, normal parallel scheduling resumes for unlocked dependents.
    pub(crate) fn take_ready_batch(
        &mut self,
        max_paths: usize,
    ) -> Result<Vec<(u64, StoreClosureEntry)>, StorePathError> {
        let limit = max_paths.max(1);
        if self.remaining == 0 {
            return Ok(Vec::new());
        }
        loop {
            if self.fallback {
                while self.fallback_cursor < self.fallback_group.len() {
                    let index = self.fallback_group[self.fallback_cursor];
                    self.fallback_cursor += 1;
                    if self.state_at(index)? == STATE_PENDING {
                        let entry = self.spool.entry_at(index)?;
                        return Ok(vec![(index, entry)]);
                    }
                }
                self.fallback = false;
                self.fallback_group.clear();
                self.fallback_cursor = 0;
            }
            if self.ready_bits > 0 {
                let selected = self.scan_ready_batch(limit)?;
                if !selected.is_empty() {
                    return Ok(selected);
                }
                // All remaining ready bits were stale; recompute/fallback.
                continue;
            }
            if !self.begin_cycle_group()? {
                return Ok(Vec::new());
            }
        }
    }

    fn scan_ready_batch(
        &mut self,
        limit: usize,
    ) -> Result<Vec<(u64, StoreClosureEntry)>, StorePathError> {
        let ready_len = self.count.div_ceil(8);
        let mut selected = Vec::with_capacity(limit.min(16));
        let mut block = vec![0u8; READY_SCAN_BYTES];
        let mut offset = 0u64;
        while offset < ready_len && selected.len() < limit {
            let length = usize::try_from((ready_len - offset).min(READY_SCAN_BYTES as u64))
                .unwrap_or(READY_SCAN_BYTES);
            let slice = &mut block[..length];
            read_exact_at(&*self.ready, slice, offset)?;
            let mut dirty = false;
            let mut stop = false;
            for (byte_offset, slot) in slice.iter_mut().enumerate() {
                let mut value = *slot;
                if value != 0 {
                    for bit in 0..8u64 {
                        if value & (1 << bit) == 0 {
                            continue;
                        }
                        let index = (offset + byte_offset as u64) * 8 + bit;
                        if index >= self.count {
                            value &= !(1 << bit);
                            dirty = true;
                            continue;
                        }
                        if self.state_at(index)? != STATE_PENDING {
                            value &= !(1 << bit);
                            dirty = true;
                            self.ready_bits = self.ready_bits.saturating_sub(1);
                            continue;
                        }
                        let entry = self.spool.entry_at(index)?;
                        value &= !(1 << bit);
                        dirty = true;
                        self.ready_bits = self.ready_bits.saturating_sub(1);
                        selected.push((index, entry));
                        if selected.len() >= limit {
                            stop = true;
                            break;
                        }
                    }
                    *slot = value;
                }
                if stop {
                    break;
                }
            }
            if dirty {
                write_all_at(&*self.ready, slice, offset)?;
            }
            offset = offset.saturating_add(length as u64);
        }
        Ok(selected)
    }

    /// Computes one bottom SCC of the remaining pending dependency graph.
    /// Its members become the next sequential cycle fallback group.
    fn begin_cycle_group(&mut self) -> Result<bool, StorePathError> {
        let mut pending: Vec<u64> = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut offset = 0u64;
        while offset < self.count {
            let length = usize::try_from((self.count - offset).min(buffer.len() as u64))
                .unwrap_or(buffer.len());
            read_exact_at(&*self.states, &mut buffer[..length], offset)?;
            for (slot, state) in buffer[..length].iter().enumerate() {
                if *state == STATE_PENDING {
                    pending.push(offset + slot as u64);
                }
            }
            offset = offset.saturating_add(length as u64);
        }
        if pending.is_empty() {
            return Ok(false);
        }
        let local_ids: HashMap<u64, usize> = pending
            .iter()
            .enumerate()
            .map(|(local, global)| (*global, local))
            .collect();
        let total = pending.len();
        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); total];
        let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); total];
        let mut edges: Vec<(usize, usize)> = Vec::new();
        const EDGE_CHUNK: usize = 512;
        let mut edge_offset = 0u64;
        let mut raw = [0u8; EDGE_BYTES * EDGE_CHUNK];
        while edge_offset < self.edge_count {
            let take = usize::try_from((self.edge_count - edge_offset).min(EDGE_CHUNK as u64))
                .unwrap_or(EDGE_CHUNK);
            read_exact_at(
                &*self.edges,
                &mut raw[..take * EDGE_BYTES],
                edge_offset * EDGE_BYTES as u64,
            )?;
            for slot in 0..take {
                let mut bytes = [0u8; EDGE_BYTES];
                bytes.copy_from_slice(&raw[slot * EDGE_BYTES..(slot + 1) * EDGE_BYTES]);
                let edge = Edge::decode(&bytes);
                let Some(&from) = local_ids.get(&edge.dep) else {
                    continue;
                };
                let Some(&to) = local_ids.get(&edge.child) else {
                    continue;
                };
                if from != to {
                    edges.push((from, to));
                    adjacency[from].push(to);
                    reverse[to].push(from);
                }
            }
            edge_offset = edge_offset.saturating_add(take as u64);
        }
        for targets in adjacency.iter_mut().chain(reverse.iter_mut()) {
            targets.sort_unstable();
            targets.dedup();
        }

        // Iterative Kosaraju SCC decomposition over pending nodes only.
        let mut visited = vec![false; total];
        let mut postorder = Vec::with_capacity(total);
        for start in 0..total {
            if visited[start] {
                continue;
            }
            let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
            visited[start] = true;
            while let Some((node, next)) = stack.last_mut() {
                if let Some(&child) = adjacency[*node].get(*next) {
                    *next += 1;
                    if !visited[child] {
                        visited[child] = true;
                        stack.push((child, 0));
                    }
                } else {
                    postorder.push(*node);
                    stack.pop();
                }
            }
        }
        let mut component_of = vec![usize::MAX; total];
        let mut components: Vec<Vec<usize>> = Vec::new();
        for &start in postorder.iter().rev() {
            if component_of[start] != usize::MAX {
                continue;
            }
            let component_id = components.len();
            let mut members = Vec::new();
            let mut stack = vec![start];
            component_of[start] = component_id;
            while let Some(node) = stack.pop() {
                members.push(node);
                for &parent in &reverse[node] {
                    if component_of[parent] == usize::MAX {
                        component_of[parent] = component_id;
                        stack.push(parent);
                    }
                }
            }
            members.sort_unstable();
            components.push(members);
        }
        let mut external_dependencies = vec![0usize; components.len()];
        let mut seen_component_edges: BTreeSet<(usize, usize)> = BTreeSet::new();
        for &(dependency, dependent) in &edges {
            let from = component_of[dependency];
            let to = component_of[dependent];
            if from != to && seen_component_edges.insert((from, to)) {
                external_dependencies[to] = external_dependencies[to].saturating_add(1);
            }
        }
        // A source SCC in dependency order has no pending dependency outside
        // itself. Pick the deterministic component with the smallest path
        // index; it must contain a cycle when no ready path remains.
        let chosen = components
            .iter()
            .enumerate()
            .filter(|(id, _)| external_dependencies[*id] == 0)
            .min_by_key(|(_, members)| {
                members
                    .iter()
                    .map(|local| pending[*local])
                    .min()
                    .unwrap_or(u64::MAX)
            });
        let Some((_, members)) = chosen else {
            return Ok(false);
        };
        let mut group: Vec<u64> = members.iter().map(|local| pending[*local]).collect();
        group.sort_unstable();
        group.dedup();
        self.fallback = true;
        self.fallback_group = group;
        self.fallback_cursor = 0;
        Ok(true)
    }

    /// Marks one missing path complete and unlocks ready dependents.
    pub(crate) fn complete(&mut self, index: u64) -> Result<(), StorePathError> {
        if index >= self.count {
            return Err(StorePathError::Invalid(format!(
                "closure completion index {index} out of bounds"
            )));
        }
        let state = self.state_at(index)?;
        if state == STATE_IMPORTED {
            return Ok(());
        }
        if state != STATE_PENDING {
            return Err(StorePathError::Invalid(format!(
                "closure entry {index} is not a pending missing path"
            )));
        }
        self.set_state(index, STATE_IMPORTED)?;
        self.remaining = self.remaining.saturating_sub(1);
        let _ = self.clear_ready_bit(index)?;
        if self.edge_count == 0 {
            return Ok(());
        }
        let mut low = 0u64;
        let mut high = self.edge_count;
        while low < high {
            let mid = low + (high - low) / 2;
            let edge = self.edge_at(mid)?;
            if edge.dep < index {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let mut position = low;
        while position < self.edge_count {
            let edge = self.edge_at(position)?;
            if edge.dep != index {
                break;
            }
            if self.state_at(edge.child)? == STATE_PENDING {
                let remaining_deps = self.count_at(edge.child)?;
                if remaining_deps > 0 {
                    let next = remaining_deps - 1;
                    self.set_count(edge.child, next)?;
                    if next == 0 {
                        self.set_ready_bit(edge.child)?;
                    }
                }
            }
            position = position.saturating_add(1);
        }
        Ok(())
    }

    fn edge_at(&self, index: u64) -> Result<Edge, StorePathError> {
        if index >= self.edge_count {
            return Err(StorePathError::Invalid(format!(
                "closure edge index {index} out of bounds"
            )));
        }
        let mut bytes = [0u8; EDGE_BYTES];
        read_exact_at(&*self.edges, &mut bytes, index * EDGE_BYTES as u64)?;
        Ok(Edge::decode(&bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::ports::store_path::{StoreClosureStream, StorePathListStream};
    use nod_domain::store_path::{
        NixSha256, StorePathManifest, StorePathStageChunkNeed, StorePathStageLease,
        StorePathStageRelease, StorePathStageStats,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestNix {
        missing: AtomicU64,
    }

    #[async_trait::async_trait]
    impl StorePathNixPort for TestNix {
        async fn query_path_metadata(
            &self,
            path: &str,
        ) -> Result<nod_domain::store_path::StorePathMetadata, StorePathError> {
            Err(StorePathError::NotFound(path.to_string()))
        }

        async fn query_closure(
            &self,
            _root: &str,
            _limits: &StorePathLimits,
        ) -> Result<Box<dyn StoreClosureStream>, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn query_requisites(
            &self,
            _root: &str,
            _limits: &StorePathLimits,
        ) -> Result<Box<dyn StorePathListStream>, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn export_nar(
            &self,
            _path: &str,
            _destination: &Path,
            _limits: &StorePathLimits,
        ) -> Result<nod_domain::store_path::ExportedNar, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn import_nar(
            &self,
            _nar_path: &Path,
            _manifest: &StorePathManifest,
            _limits: &StorePathLimits,
        ) -> Result<nod_domain::store_path::StorePathImportOutcome, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn chunk_nar_file(
            &self,
            _nar_path: &Path,
            _chunking: &nod_domain::store_path::ChunkingSpec,
            _limits: &StorePathLimits,
        ) -> Result<Vec<nod_domain::store_path::NarChunk>, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn path_validity(
            &self,
            _path: &str,
            _expected: &StoreClosureEntry,
        ) -> Result<StorePathValidity, StorePathError> {
            self.missing.fetch_add(1, Ordering::SeqCst);
            Ok(StorePathValidity::Missing)
        }

        async fn verify_closure_complete(
            &self,
            _root: &str,
            _expected_paths: &[String],
        ) -> Result<(), StorePathError> {
            Ok(())
        }

        async fn validate_nar_file(
            &self,
            _nar_path: &Path,
            _limits: &StorePathLimits,
        ) -> Result<(), StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn flat_nar_content_digest(
            &self,
            _nar_path: &Path,
            _limits: &StorePathLimits,
        ) -> Result<Option<NixSha256>, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn available_bytes(&self) -> Result<u64, StorePathError> {
            Ok(u64::MAX)
        }
    }

    struct TestScratchFile(std::fs::File);

    impl Read for TestScratchFile {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Write for TestScratchFile {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.write(buffer)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl StorePathScratchFile for TestScratchFile {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
            use std::os::unix::fs::FileExt;
            self.0.read_at(buffer, offset)
        }

        fn write_at(&self, buffer: &[u8], offset: u64) -> std::io::Result<usize> {
            use std::os::unix::fs::FileExt;
            self.0.write_at(buffer, offset)
        }

        fn sync_all(&self) -> std::io::Result<()> {
            self.0.sync_all()
        }
    }

    struct TestScratch;

    impl StorePathScratchPort for TestScratch {
        fn create(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
            Ok(Box::new(TestScratchFile(std::fs::File::create(path)?)))
        }

        fn open_read_write(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
            Ok(Box::new(TestScratchFile(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)?,
            )))
        }

        fn open_read(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
            Ok(Box::new(TestScratchFile(std::fs::File::open(path)?)))
        }

        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }
    }

    struct DummyStaging;

    #[async_trait::async_trait]
    impl StorePathStagingPort for DummyStaging {
        fn scratch(&self) -> Arc<dyn StorePathScratchPort> {
            Arc::new(TestScratch)
        }

        async fn acquire_operation(
            &self,
            _scope: &str,
            _owner: &str,
            _needs: &[StorePathStageChunkNeed],
        ) -> Result<StorePathStageLease, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn put_chunk(
            &self,
            _lease: &StorePathStageLease,
            _content_hash: &ArtifactHash,
            _data: &[u8],
            _max_chunk_bytes: u64,
        ) -> Result<(), StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn get_chunk(
            &self,
            _scope: &str,
            _content_hash: &ArtifactHash,
            _max_bytes: u64,
        ) -> Result<Option<Vec<u8>>, StorePathError> {
            Ok(None)
        }

        async fn assemble_chunks(
            &self,
            _scope: &str,
            _manifest: &StorePathManifest,
            _destination: &Path,
            _limits: &StorePathLimits,
        ) -> Result<(), StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn finish_success(
            &self,
            _lease: &StorePathStageLease,
            _imported_hashes: &[ArtifactHash],
        ) -> Result<StorePathStageRelease, StorePathError> {
            Err(StorePathError::Unavailable("not used".into()))
        }

        async fn finish_failure(&self, _lease: &StorePathStageLease) -> Result<(), StorePathError> {
            Ok(())
        }

        async fn cleanup_expired(&self) -> Result<(), StorePathError> {
            Ok(())
        }

        async fn stats(&self) -> Result<StorePathStageStats, StorePathError> {
            Ok(StorePathStageStats::default())
        }

        async fn create_temp_path(&self, prefix: &str) -> Result<PathBuf, StorePathError> {
            Ok(std::env::temp_dir().join(format!("{prefix}-{}.tmp", uuid::Uuid::new_v4())))
        }

        async fn remove_temp_path(&self, path: &Path) -> Result<(), StorePathError> {
            let _ = std::fs::remove_file(path);
            Ok(())
        }

        async fn cleanup_temp(&self) -> Result<u64, StorePathError> {
            Ok(0)
        }

        async fn available_bytes(&self) -> Result<u64, StorePathError> {
            Ok(u64::MAX)
        }
    }

    fn test_path(index: u64) -> String {
        const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
        let mut value = index;
        let mut digits = vec![b'0'; 10];
        for slot in (0..10).rev() {
            digits[slot] = ALPHABET[(value % 32) as usize];
            value /= 32;
        }
        let mut hash = digits;
        hash.resize(32, b'0');
        format!(
            "/nix/store/{}-node-{index:06}",
            String::from_utf8(hash).unwrap()
        )
    }

    fn synthetic_entry(index: u64, references: Vec<String>) -> StoreClosureEntry {
        let path = test_path(index);
        StoreClosureEntry {
            path,
            references,
            deriver: None,
            nar_hash: NixSha256::of_bytes(format!("synthetic-{index}").as_bytes()),
            nar_size: 16 + (index % 97),
            sigs: Vec::new(),
            ca: None,
            content_addressed: false,
        }
    }

    fn synthetic_references(
        index: u64,
        chain_end: u64,
        wide_start: u64,
        cycle_start: u64,
    ) -> Vec<String> {
        if index == 0 {
            Vec::new()
        } else if index < chain_end {
            vec![test_path(index - 1)]
        } else if index >= wide_start && index < cycle_start {
            vec![test_path(0)]
        } else if index == cycle_start {
            vec![test_path(cycle_start + 1)]
        } else {
            vec![test_path(cycle_start)]
        }
    }

    #[tokio::test]
    async fn spool_validation_and_lookup_use_bounded_structures() {
        let staging = DummyStaging;
        let limits = StorePathLimits::default();
        let mut writer = ClosureSpoolWriter::create(&staging, &limits).await.unwrap();
        let root_index = 4u64;
        let mut accumulator =
            ClosureDigestAccumulator::new(&test_path(root_index), &StorePathLimits::default())
                .unwrap();
        for index in 0..root_index + 1 {
            let references = if index == 0 {
                Vec::new()
            } else {
                vec![test_path(index - 1)]
            };
            let entry = synthetic_entry(index, references);
            accumulator.push_entry(&entry).unwrap();
            writer.push(&entry).unwrap();
        }
        let digest = accumulator
            .finish()
            .unwrap_or_else(|error| panic!("digest: {error}"));
        let spool = writer.finish().unwrap();
        let limits = StorePathLimits::default();
        assert_eq!(
            spool
                .validate_verified(&test_path(root_index), &limits, Some(digest), digest)
                .unwrap(),
            digest
        );
        assert_eq!(spool.count(), root_index + 1);
        assert_eq!(spool.path_index(&test_path(2)).unwrap(), Some(2));
        assert_eq!(spool.path_index(&test_path(99)).unwrap(), None);
        assert_eq!(spool.entry_at(3).unwrap().path, test_path(3));
        drop(spool);
    }

    #[tokio::test]
    async fn synthetic_100k_closure_spool_plan_is_bounded_and_deterministic() {
        // 100,000 entries: 40k deep chain, ~60k wide fan-out referencing
        // node-000000, a 2-node cycle, and a root depending on the cycle.
        let total = 100_000u64;
        let chain_end = 40_000u64;
        let wide_start = 40_000u64;
        let cycle_start = 99_997u64;
        let root_index = 99_999u64;
        let root = test_path(root_index);
        let staging = DummyStaging;
        let limits = StorePathLimits::default();
        let mut writer = ClosureSpoolWriter::create(&staging, &limits).await.unwrap();
        let mut accumulator = ClosureDigestAccumulator::new(&root, &limits).unwrap();
        for index in 0..total {
            let references = synthetic_references(index, chain_end, wide_start, cycle_start);
            let entry = synthetic_entry(index, references);
            accumulator.push_entry(&entry).unwrap();
            writer.push(&entry).unwrap();
        }
        let digest = accumulator
            .finish()
            .unwrap_or_else(|error| panic!("digest: {error}"));
        let spool = Arc::new(writer.finish().unwrap());
        // Validate the complete closure digest/reference membership without
        // ever materializing entries in a collection.
        assert_eq!(
            spool
                .validate_verified(&root, &limits, Some(digest), digest)
                .unwrap(),
            digest
        );
        let nix = TestNix {
            missing: AtomicU64::new(0),
        };
        let cancellation = StorePathCancellation::new();
        let mut plan =
            ClosurePlan::build(spool.clone(), &nix, 8, &limits, &staging, 0, &cancellation)
                .await
                .unwrap();
        assert_eq!(plan.stats().missing, total);
        assert_eq!(plan.stats().present, 0);
        assert_eq!(plan.stats().largest_missing_sizes.len(), 8);
        assert_eq!(plan.ready_count(), 1);
        assert!(std::mem::size_of::<ClosurePlan>() < 1024);

        let mut completed = 0u64;
        let mut max_wave = 0usize;
        let mut saw_fallback = false;
        let mut first_batch: Option<Vec<u64>> = None;
        let mut second_batch: Option<Vec<u64>> = None;
        let mut batch_index = 0usize;
        while plan.remaining() > 0 {
            let batch = plan.take_ready_batch(8).unwrap();
            assert!(!batch.is_empty(), "scheduler stalled with remaining paths");
            max_wave = max_wave.max(batch.len());
            assert!(batch.len() <= 8);
            if batch_index == 0 {
                first_batch = Some(batch.iter().map(|(index, _)| *index).collect());
            } else if batch_index == 1 {
                second_batch = Some(batch.iter().map(|(index, _)| *index).collect());
            }
            if plan.in_cycle_fallback() {
                saw_fallback = true;
                assert_eq!(batch.len(), 1, "cycle fallback must be sequential");
            }
            for index in batch.iter().map(|(index, _)| *index) {
                plan.complete(index).unwrap();
                completed += 1;
            }
            batch_index += 1;
        }
        assert_eq!(completed, total);
        assert_eq!(first_batch, Some(vec![0]));
        // After node 0: chain node 1 plus the first seven wide nodes in path
        // order (indices 40000..40006).
        assert_eq!(
            second_batch,
            Some(vec![
                1, 40_000, 40_001, 40_002, 40_003, 40_004, 40_005, 40_006
            ])
        );
        assert!(saw_fallback, "cycle/root fallback must run sequentially");
        assert_eq!(max_wave, 8);
        // Root was only unlocked after the cycle nodes completed, and the
        // cycle/root fallback preserved dependency order in path order.
        assert_eq!(plan.remaining(), 0);
        assert_eq!(spool.path_index(&root).unwrap(), Some(root_index));
    }
}
