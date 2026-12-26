//! Bounded-memory external sorting spool for closure pages and Nix CLI output.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use nod_domain::store_path::StorePathError;
use uuid::Uuid;

use crate::state::shared::{ensure_shared_dir, write_atomic_shared};

const DEFAULT_MAX_LINES: usize = 8192;
const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// External line sorter writing sorted (optionally deduplicated) lines to a
/// temporary file. Peak memory is bounded by the configured line/byte budget.
pub struct ExternalSorter {
    temp_dir: PathBuf,
    prefix: String,
    dedup: bool,
    max_lines: usize,
    max_bytes: usize,
    buffer: Vec<String>,
    buffer_bytes: usize,
    spills: Vec<PathBuf>,
    total_lines: u64,
}

impl ExternalSorter {
    /// Creates a sorter whose scratch files live under `temp_dir`.
    pub fn new(temp_dir: impl Into<PathBuf>, prefix: impl Into<String>, dedup: bool) -> Self {
        Self::with_budget(
            temp_dir,
            prefix,
            dedup,
            DEFAULT_MAX_LINES,
            DEFAULT_MAX_BYTES,
        )
    }

    /// Creates a sorter with an explicit in-memory budget.
    pub fn with_budget(
        temp_dir: impl Into<PathBuf>,
        prefix: impl Into<String>,
        dedup: bool,
        max_lines: usize,
        max_bytes: usize,
    ) -> Self {
        Self {
            temp_dir: temp_dir.into(),
            prefix: prefix.into(),
            dedup,
            max_lines: max_lines.max(1),
            max_bytes: max_bytes.max(1),
            buffer: Vec::new(),
            buffer_bytes: 0,
            spills: Vec::new(),
            total_lines: 0,
        }
    }

    fn ensure_dir(&self) -> Result<(), StorePathError> {
        ensure_shared_dir(&self.temp_dir).map_err(|error| {
            StorePathError::Io(format!(
                "cannot create spool directory {}: {error}",
                self.temp_dir.display()
            ))
        })
    }

    /// Pushes one line. Lines must not contain newlines.
    pub fn push(&mut self, mut line: String) -> Result<(), StorePathError> {
        if line.contains('\n') || line.contains('\r') {
            return Err(StorePathError::Invalid(
                "spool line must not contain newlines".into(),
            ));
        }
        self.total_lines = self.total_lines.saturating_add(1);
        let line_bytes = line.len().saturating_add(1);
        if !self.buffer.is_empty()
            && (self.buffer.len() >= self.max_lines
                || self.buffer_bytes.saturating_add(line_bytes) > self.max_bytes)
        {
            self.flush_spill()?;
        }
        line.shrink_to_fit();
        self.buffer_bytes = self.buffer_bytes.saturating_add(line_bytes);
        self.buffer.push(line);
        Ok(())
    }

    fn write_sorted_chunk(&mut self, path: &Path) -> Result<(), StorePathError> {
        self.buffer
            .sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
        if self.dedup {
            self.buffer.dedup();
        }
        let file = File::create(path).map_err(|error| {
            StorePathError::Io(format!(
                "cannot create spool file {}: {error}",
                path.display()
            ))
        })?;
        let mut writer = BufWriter::new(file);
        for line in &self.buffer {
            writer
                .write_all(line.as_bytes())
                .and_then(|_| writer.write_all(b"\n"))
                .map_err(|error| StorePathError::Io(format!("cannot write spool file: {error}")))?;
        }
        writer
            .flush()
            .map_err(|error| StorePathError::Io(format!("cannot flush spool file: {error}")))?;
        Ok(())
    }

    fn flush_spill(&mut self) -> Result<(), StorePathError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.ensure_dir()?;
        let path = self.temp_dir.join(format!(
            "{}-spill-{}-{}.tmp",
            sanitize_prefix(&self.prefix),
            std::process::id(),
            Uuid::new_v4()
        ));
        self.write_sorted_chunk(&path)?;
        self.spills.push(path);
        self.buffer.clear();
        self.buffer_bytes = 0;
        Ok(())
    }

    /// Finishes sorting and returns a temporary file containing sorted lines.
    pub fn finish(mut self) -> Result<SortedSpool, StorePathError> {
        self.ensure_dir()?;
        let output_path = self.temp_dir.join(format!(
            "{}-sorted-{}-{}.tmp",
            sanitize_prefix(&self.prefix),
            std::process::id(),
            Uuid::new_v4()
        ));
        if self.spills.is_empty() {
            self.write_sorted_chunk(&output_path)?;
            let count = if self.dedup {
                self.buffer.len() as u64
            } else {
                self.total_lines
            };
            self.buffer.clear();
            return Ok(SortedSpool {
                path: output_path,
                lines: count,
                temp_files: Vec::new(),
            });
        }
        self.flush_spill()?;
        let spills = std::mem::take(&mut self.spills);
        let mut readers: Vec<BufReader<File>> = Vec::with_capacity(spills.len());
        for spill in &spills {
            let file = File::open(spill)
                .map_err(|error| StorePathError::Io(format!("cannot open spool chunk: {error}")))?;
            readers.push(BufReader::new(file));
        }
        let mut heap: BinaryHeap<Reverse<(String, usize)>> = BinaryHeap::new();
        let mut current = vec![String::new(); readers.len()];
        let mut active = vec![false; readers.len()];
        for (index, reader) in readers.iter_mut().enumerate() {
            if let Some(line) = read_line(reader)? {
                current[index] = line;
                active[index] = true;
                heap.push(Reverse((current[index].clone(), index)));
            }
        }
        let file = File::create(&output_path)
            .map_err(|error| StorePathError::Io(format!("cannot create sorted spool: {error}")))?;
        let mut writer = BufWriter::new(file);
        let mut written = 0u64;
        let mut last: Option<String> = None;
        while let Some(Reverse((line, index))) = heap.pop() {
            if let Some(next) = read_line(&mut readers[index])? {
                current[index] = next;
                heap.push(Reverse((current[index].clone(), index)));
            }
            if self.dedup && last.as_deref() == Some(line.as_str()) {
                continue;
            }
            last = Some(line.clone());
            writer
                .write_all(line.as_bytes())
                .and_then(|_| writer.write_all(b"\n"))
                .map_err(|error| {
                    StorePathError::Io(format!("cannot write sorted spool: {error}"))
                })?;
            written = written.saturating_add(1);
        }
        writer
            .flush()
            .map_err(|error| StorePathError::Io(format!("cannot flush sorted spool: {error}")))?;
        let _ = active;
        for spill in &spills {
            let _ = std::fs::remove_file(spill);
        }
        Ok(SortedSpool {
            path: output_path,
            lines: written,
            temp_files: spills,
        })
    }
}

fn sanitize_prefix(prefix: &str) -> String {
    let mut out: String = prefix
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .take(32)
        .collect();
    if out.is_empty() {
        out.push_str("spool");
    }
    out
}

fn read_line(reader: &mut BufReader<File>) -> Result<Option<String>, StorePathError> {
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|error| StorePathError::Io(format!("cannot read spool: {error}")))?;
    if read == 0 {
        return Ok(None);
    }
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(Some(line))
}

/// Sorted temporary line file. Dropping removes it best-effort.
pub struct SortedSpool {
    path: PathBuf,
    lines: u64,
    temp_files: Vec<PathBuf>,
}

impl SortedSpool {
    /// Creates an empty placeholder (used when closing a stream).
    pub(crate) fn empty() -> Self {
        Self {
            path: PathBuf::new(),
            lines: 0,
            temp_files: Vec::new(),
        }
    }

    /// Path of the sorted file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of lines (post-dedup when enabled).
    pub fn len(&self) -> u64 {
        self.lines
    }

    /// Whether the spool is empty.
    pub fn is_empty(&self) -> bool {
        self.lines == 0
    }

    /// Opens a streaming reader over the sorted lines.
    pub fn open_reader(&self) -> Result<SortedSpoolReader, StorePathError> {
        let file = File::open(&self.path)
            .map_err(|error| StorePathError::Io(format!("cannot open sorted spool: {error}")))?;
        Ok(SortedSpoolReader {
            reader: BufReader::new(file),
        })
    }

    /// Explicitly removes the temporary file(s).
    pub fn remove(mut self) -> Result<(), StorePathError> {
        self.cleanup();
        Ok(())
    }

    fn cleanup(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        for path in self.temp_files.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for SortedSpool {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Streaming reader over a [`SortedSpool`].
pub struct SortedSpoolReader {
    reader: BufReader<File>,
}

impl SortedSpoolReader {
    /// Returns up to `max_lines` next lines.
    pub fn next_batch(&mut self, max_lines: usize) -> Result<Option<Vec<String>>, StorePathError> {
        let limit = max_lines.max(1);
        let mut batch = Vec::new();
        while batch.len() < limit {
            match read_line(&mut self.reader)? {
                Some(line) => batch.push(line),
                None => break,
            }
        }
        if batch.is_empty() {
            Ok(None)
        } else {
            Ok(Some(batch))
        }
    }
}

/// Writes one line file atomically (used for spool tests/diagnostics).
pub fn write_lines_atomic(path: &Path, lines: &[String]) -> Result<(), StorePathError> {
    let mut data = Vec::new();
    for line in lines {
        data.extend_from_slice(line.as_bytes());
        data.push(b'\n');
    }
    write_atomic_shared(path, &data)
        .map_err(|error| StorePathError::Io(format!("cannot write lines: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_sort_is_bounded_and_deduplicates() {
        let temp = tempfile::tempdir().unwrap();
        let mut sorter = ExternalSorter::with_budget(temp.path(), "test", true, 2, 64);
        let values = ["z", "a", "m", "a", "b", "z", "c", "a", "n", "b", "y"];
        for value in values {
            sorter.push(value.to_string()).unwrap();
        }
        let spool = sorter.finish().unwrap();
        assert_eq!(spool.len(), 7);
        let mut reader = spool.open_reader().unwrap();
        let first = reader.next_batch(4).unwrap().unwrap();
        assert_eq!(first, vec!["a", "b", "c", "m"]);
        let second = reader.next_batch(4).unwrap().unwrap();
        assert_eq!(second, vec!["n", "y", "z"]);
        assert!(reader.next_batch(4).unwrap().is_none());
        let path = spool.path().to_path_buf();
        spool.remove().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn external_sort_rejects_embedded_newlines() {
        let temp = tempfile::tempdir().unwrap();
        let mut sorter = ExternalSorter::new(temp.path(), "test", false);
        assert!(sorter.push("bad\nline".into()).is_err());
    }
}
