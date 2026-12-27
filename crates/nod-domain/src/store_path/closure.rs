//! Shared signed closure graph model, pagination and deterministic digest.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactHash;
use crate::canonical::{canonical_json, canonical_json_without_fields};
use crate::identity::{NodeId, NodeKeypair, Signature};
use crate::store_path::error::StorePathError;
use crate::store_path::limits::StorePathLimits;
use crate::store_path::manifest::{validate_label, validate_reference_list, validate_sig_list};
use crate::store_path::path::{validate_ca_field, validate_nix_store_path, NixSha256};
use crate::time::Timestamp;

/// Supported closure page format version.
pub const STORE_CLOSURE_VERSION: u32 = 1;
/// Maximum length of an Iroh source ticket string.
pub const MAX_SOURCE_TICKET_BYTES: usize = 8192;

/// One store path entry in a closure graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureEntry {
    /// Full store path.
    pub path: String,
    /// Direct references of the path, sorted and unique.
    #[serde(default)]
    pub references: Vec<String>,
    /// Deriver store path, when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// SHA-256 of the raw NAR.
    pub nar_hash: NixSha256,
    /// Raw NAR size in bytes.
    pub nar_size: u64,
    /// Nix signatures preserved from the source store.
    #[serde(default)]
    pub sigs: Vec<String>,
    /// Nix CA field, when content-addressed.
    #[serde(default)]
    pub ca: Option<String>,
    /// Whether the path is content-addressed.
    #[serde(default)]
    pub content_addressed: bool,
}

impl StoreClosureEntry {
    /// Validates entry syntax, references, sizes, signatures and CA consistency.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        validate_nix_store_path(&self.path)?;
        if self.references.len() > limits.max_references_per_path {
            return Err(StorePathError::Limit(format!(
                "closure entry references exceed {} per-path limit",
                limits.max_references_per_path
            )));
        }
        validate_reference_list(&self.references)?;
        if let Some(deriver) = &self.deriver {
            validate_nix_store_path(deriver)?;
        }
        if self.nar_size == 0 {
            return Err(StorePathError::Invalid(format!(
                "closure entry `{}` must have a non-zero nar_size",
                self.path
            )));
        }
        if limits.max_nar_bytes > 0 && self.nar_size > limits.max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "closure entry NAR size {} exceeds max_nar_bytes {}",
                self.nar_size, limits.max_nar_bytes
            )));
        }
        validate_sig_list(&self.sigs)?;
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
            crate::store_path::ca::verify_closure_entry_ca_static(self)?;
        }
        if self.content_addressed != self.ca.is_some() {
            return Err(StorePathError::Invalid(format!(
                "closure entry `{}` content_addressed flag disagrees with ca field",
                self.path
            )));
        }
        Ok(())
    }
}

/// Closure header metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureHeader {
    /// Closure format version.
    pub version: u32,
    /// Root store path of the closure.
    pub root: String,
    /// Deterministic closure digest (see [`closure_digest`]).
    pub closure_digest: ArtifactHash,
    /// Number of paths in the closure.
    pub path_count: u64,
    /// Total raw NAR bytes across all closure paths.
    pub total_nar_bytes: u64,
    /// Serving node identity.
    pub serving_node_id: NodeId,
    /// Header generation time.
    pub generated_at: Timestamp,
}

impl StoreClosureHeader {
    /// Validates header fields.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        if self.version != STORE_CLOSURE_VERSION {
            return Err(StorePathError::Invalid(format!(
                "unsupported store closure version {}",
                self.version
            )));
        }
        validate_nix_store_path(&self.root)?;
        if self.path_count == 0 || self.path_count > limits.max_closure_paths as u64 {
            return Err(StorePathError::Limit(format!(
                "closure path_count {} is outside 1..={}",
                self.path_count, limits.max_closure_paths
            )));
        }
        if self.total_nar_bytes == 0 {
            return Err(StorePathError::Invalid(
                "closure total_nar_bytes must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// One signed page of a closure graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosurePage {
    /// Closure page format version.
    pub version: u32,
    /// Request id echoed from the page request.
    pub request_id: String,
    /// Root store path of the closure.
    pub root: String,
    /// Deterministic closure digest this page belongs to.
    pub closure_digest: ArtifactHash,
    /// Zero-based monotonic page index.
    pub page_index: u64,
    /// Offset of the first entry in the complete sorted closure entry list.
    pub offset: u64,
    /// Total number of paths in the closure.
    pub total_paths: u64,
    /// Sorted entries in this page (bounded page size).
    pub entries: Vec<StoreClosureEntry>,
    /// Offset of the next page; `None` on the final page.
    #[serde(default)]
    pub next_offset: Option<u64>,
    /// Whether this is the final page.
    pub complete: bool,
    /// Node that signed this page.
    pub serving_node_id: NodeId,
    /// Ed25519 signature over canonical page bytes without this field.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl StoreClosurePage {
    /// Validates page structure, bounds, ordering and entry syntax. Sequence
    /// and signature/trust checks are performed by the caller/validator.
    pub fn validate_structure(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        if self.version != STORE_CLOSURE_VERSION {
            return Err(StorePathError::Invalid(format!(
                "unsupported store closure page version {}",
                self.version
            )));
        }
        validate_label("request_id", &self.request_id)?;
        validate_nix_store_path(&self.root)?;
        if self.total_paths == 0 || self.total_paths > limits.max_closure_paths as u64 {
            return Err(StorePathError::Limit(format!(
                "closure total_paths {} is outside 0..={}",
                self.total_paths, limits.max_closure_paths
            )));
        }
        if self.entries.len() > limits.max_closure_page_entries {
            return Err(StorePathError::Limit(format!(
                "closure page has {} entries, maximum is {}",
                self.entries.len(),
                limits.max_closure_page_entries
            )));
        }
        if self.entries.is_empty() {
            return Err(StorePathError::Invalid(
                "closure page must contain at least one entry".into(),
            ));
        }
        let mut previous: Option<&str> = None;
        for entry in &self.entries {
            entry.validate(limits)?;
            if let Some(previous) = previous {
                if entry.path.as_str() <= previous {
                    return Err(StorePathError::Invalid(
                        "closure page entries must be sorted and unique".into(),
                    ));
                }
            }
            previous = Some(entry.path.as_str());
        }
        let end = self
            .offset
            .checked_add(self.entries.len() as u64)
            .ok_or_else(|| StorePathError::Limit("closure page offset overflow".into()))?;
        if end > self.total_paths {
            return Err(StorePathError::Closure(format!(
                "closure page offset {}+{} exceeds total_paths {}",
                self.offset,
                self.entries.len(),
                self.total_paths
            )));
        }
        if self.complete {
            if self.next_offset.is_some() {
                return Err(StorePathError::Invalid(
                    "complete closure page must not declare next_offset".into(),
                ));
            }
            if end != self.total_paths {
                return Err(StorePathError::Closure(format!(
                    "complete closure page ends at {end}, total_paths is {}",
                    self.total_paths
                )));
            }
        } else {
            match self.next_offset {
                Some(next) if next == end => {}
                _ => return Err(StorePathError::Invalid(
                    "non-final closure page must have next_offset equal to offset + entries.len()"
                        .into(),
                )),
            }
        }
        Ok(())
    }

    /// Canonical signing bytes: page bytes without `signature`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, StorePathError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| StorePathError::Invalid(error.to_string()))
    }

    /// Signs the page with the serving node key.
    pub fn sign(&mut self, key: &NodeKeypair) -> Result<(), StorePathError> {
        self.serving_node_id = key.node_id();
        let bytes = self.signing_bytes()?;
        self.signature = Some(key.sign(&bytes));
        Ok(())
    }

    /// Verifies the page signature against `serving_node_id`.
    pub fn verify_signature(&self) -> Result<(), StorePathError> {
        let signature = self.signature.as_ref().ok_or_else(|| {
            StorePathError::TrustSignature("closure page signature is missing".into())
        })?;
        let bytes = self.signing_bytes()?;
        if !self.serving_node_id.verify(&bytes, signature) {
            return Err(StorePathError::TrustSignature(
                "closure page signature does not verify".into(),
            ));
        }
        Ok(())
    }
}

/// Pinned closure reference used by GitOps, build evidence and permits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureRef {
    /// Root store path of the closure.
    pub root: String,
    /// Pinned deterministic closure digest.
    pub closure_digest: ArtifactHash,
    /// Serving node identity (must equal the ticket node id).
    pub source_node_id: NodeId,
    /// Optional public Iroh endpoint ticket (public node id and relay/direct
    /// addressing metadata only; never a private key, token or credential).
    #[serde(default)]
    pub source_ticket: Option<String>,
}

impl StoreClosureRef {
    /// Validates fields and bounds.
    pub fn validate(&self) -> Result<(), StorePathError> {
        validate_nix_store_path(&self.root)?;
        if let Some(ticket) = &self.source_ticket {
            validate_source_ticket(ticket)?;
        }
        Ok(())
    }
}

/// Validates an Iroh source ticket string. An endpoint ticket is public
/// addressing metadata (public node id + addresses/relay URL), never secret
/// key material or credentials; validation bounds its shape but not trust.
pub fn validate_source_ticket(ticket: &str) -> Result<(), StorePathError> {
    if ticket.trim().is_empty() || ticket.len() > MAX_SOURCE_TICKET_BYTES {
        return Err(StorePathError::Invalid(
            "source ticket must be 1..=8192 characters".into(),
        ));
    }
    if ticket.trim() != ticket || ticket.chars().any(char::is_control) {
        return Err(StorePathError::Invalid(
            "source ticket must not contain control characters or surrounding whitespace".into(),
        ));
    }
    Ok(())
}

/// Published root/closure binding carried by manifest requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureBinding {
    /// Published root store path.
    pub root: String,
    /// Published deterministic closure digest.
    pub closure_digest: ArtifactHash,
}

impl StoreClosureBinding {
    /// Validates the binding root path.
    pub fn validate(&self) -> Result<(), StorePathError> {
        validate_nix_store_path(&self.root)
    }
}

/// Request to fetch one closure page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosurePageRequest {
    /// Request id echoed in the response page/error.
    pub request_id: String,
    /// Root store path of the closure.
    pub root: String,
    /// Optional expected closure digest to detect stale source closures.
    #[serde(default)]
    pub closure_digest: Option<ArtifactHash>,
    /// Offset of the first entry to return.
    pub offset: u64,
    /// Optional requested page size; server caps by limits.
    #[serde(default)]
    pub limit: Option<u16>,
}

impl StoreClosurePageRequest {
    /// Validates request fields and bounds.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        validate_label("request_id", &self.request_id)?;
        validate_nix_store_path(&self.root)?;
        if let Some(limit) = self.limit {
            if limit == 0 || usize::from(limit) > limits.max_closure_page_entries {
                return Err(StorePathError::Limit(format!(
                    "page limit must be 1..={}",
                    limits.max_closure_page_entries
                )));
            }
        }
        if self.offset > limits.max_closure_paths as u64 {
            return Err(StorePathError::Limit(
                "closure page offset exceeds max_closure_paths".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct DigestEntryView<'a> {
    path: &'a str,
    references: &'a [String],
    deriver: &'a Option<String>,
    nar_hash: NixSha256,
    nar_size: u64,
    ca: &'a Option<String>,
}

/// Streaming closure digest builder. Entries must be pushed in sorted path
/// order; the resulting digest is independent of pagination, source node,
/// timestamps, manifest chunking/provenance and Nix signature rotation.
pub struct ClosureDigestAccumulator {
    hasher: blake3::Hasher,
    root: String,
    limits: StorePathLimits,
    count: u64,
    last_path: Option<String>,
    finished: bool,
}

impl ClosureDigestAccumulator {
    /// Starts a digest accumulator for `root`.
    pub fn new(root: &str, limits: &StorePathLimits) -> Result<Self, StorePathError> {
        validate_nix_store_path(root)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"{\"entries\":[");
        Ok(Self {
            hasher,
            root: root.to_string(),
            limits: limits.clone(),
            count: 0,
            last_path: None,
            finished: false,
        })
    }

    /// Pushes one entry; paths must be strictly increasing.
    pub fn push_entry(&mut self, entry: &StoreClosureEntry) -> Result<(), StorePathError> {
        if self.finished {
            return Err(StorePathError::Invalid(
                "closure digest accumulator is already finished".into(),
            ));
        }
        entry.validate(&self.limits)?;
        if let Some(last) = &self.last_path {
            if entry.path.as_str() <= last.as_str() {
                return Err(StorePathError::Invalid(
                    "closure entries must be pushed in strictly sorted path order".into(),
                ));
            }
        }
        if self.count >= self.limits.max_closure_paths as u64 {
            return Err(StorePathError::Limit(format!(
                "closure exceeds {} paths",
                self.limits.max_closure_paths
            )));
        }
        if self.count > 0 {
            self.hasher.update(b",");
        }
        let view = DigestEntryView {
            path: &entry.path,
            references: &entry.references,
            deriver: &entry.deriver,
            nar_hash: entry.nar_hash,
            nar_size: entry.nar_size,
            ca: &entry.ca,
        };
        let bytes =
            canonical_json(&view).map_err(|error| StorePathError::Invalid(error.to_string()))?;
        self.hasher.update(&bytes);
        self.last_path = Some(entry.path.clone());
        self.count += 1;
        Ok(())
    }

    /// Number of entries pushed so far.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Last pushed path, if any.
    pub fn last_path(&self) -> Option<&str> {
        self.last_path.as_deref()
    }

    /// Finishes and returns the deterministic closure digest.
    pub fn finish(mut self) -> Result<ArtifactHash, StorePathError> {
        if self.count == 0 {
            return Err(StorePathError::Closure("closure contains no paths".into()));
        }
        self.hasher.update(b"],\"root\":");
        let root_bytes = serde_json::to_string(&self.root)
            .map_err(|error| StorePathError::Invalid(error.to_string()))?;
        self.hasher.update(root_bytes.as_bytes());
        self.hasher.update(b",\"version\":1}");
        self.finished = true;
        let digest = self.hasher.finalize();
        Ok(ArtifactHash::from_bytes(*digest.as_bytes()))
    }
}

/// Computes the deterministic closure digest over entries sorted by path.
pub fn closure_digest(
    root: &str,
    entries: &[StoreClosureEntry],
    limits: &StorePathLimits,
) -> Result<ArtifactHash, StorePathError> {
    let mut sorted: Vec<&StoreClosureEntry> = entries.iter().collect();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    let mut accumulator = ClosureDigestAccumulator::new(root, limits)?;
    for entry in sorted {
        accumulator.push_entry(entry)?;
    }
    accumulator.finish()
}

/// Validates a complete in-memory closure and computes its digest.
pub fn validate_closure(
    root: &str,
    entries: &[StoreClosureEntry],
    limits: &StorePathLimits,
) -> Result<ArtifactHash, StorePathError> {
    validate_nix_store_path(root)?;
    if entries.is_empty() {
        return Err(StorePathError::Closure("closure contains no paths".into()));
    }
    if entries.len() > limits.max_closure_paths {
        return Err(StorePathError::Limit(format!(
            "closure has {} paths, maximum is {}",
            entries.len(),
            limits.max_closure_paths
        )));
    }
    let mut previous: Option<&str> = None;
    let mut set = BTreeSet::new();
    for entry in entries {
        entry.validate(limits)?;
        if let Some(previous) = previous {
            if entry.path.as_str() <= previous {
                return Err(StorePathError::Invalid(
                    "closure entries must be sorted and unique".into(),
                ));
            }
        }
        previous = Some(entry.path.as_str());
        set.insert(entry.path.as_str());
    }
    if !set.contains(root) {
        return Err(StorePathError::Closure(format!(
            "root `{root}` is not part of the closure"
        )));
    }
    for entry in entries {
        for reference in &entry.references {
            if !set.contains(reference.as_str()) {
                return Err(StorePathError::Closure(format!(
                    "path `{}` references `{reference}` which is missing from the closure",
                    entry.path
                )));
            }
        }
    }
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    closure_digest(root, &sorted, limits)
}

/// Returns a deterministic import order where references precede referrers.
///
/// Entries must already be sorted and unique by path. Strongly connected
/// components (dependency cycles) are ordered sequentially as a unit in
/// deterministic path order; the condensation DAG is then traversed so every
/// dependency component precedes its dependents.
pub fn topological_order(entries: &[StoreClosureEntry]) -> Result<Vec<usize>, StorePathError> {
    let by_path: BTreeMap<&str, usize> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.path.as_str(), index))
        .collect();
    if by_path.len() != entries.len() {
        return Err(StorePathError::Invalid(
            "closure entries must have unique paths".into(),
        ));
    }
    let count = entries.len();
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (index, entry) in entries.iter().enumerate() {
        for reference in &entry.references {
            if reference == &entry.path {
                continue;
            }
            if let Some(&reference_index) = by_path.get(reference.as_str()) {
                edges.push((reference_index, index));
                adjacency[reference_index].push(index);
                reverse[index].push(reference_index);
            }
        }
    }
    for targets in adjacency.iter_mut().chain(reverse.iter_mut()) {
        targets.sort_unstable();
        targets.dedup();
    }

    // Iterative Kosaraju first pass (postorder on the dependency graph).
    let mut visited = vec![false; count];
    let mut postorder = Vec::with_capacity(count);
    for start in 0..count {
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

    let mut component_of = vec![usize::MAX; count];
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

    // Condensation DAG: dependency component -> dependent component.
    let mut dep_counts = vec![0usize; components.len()];
    let mut component_edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); components.len()];
    for &(dependency, dependent) in &edges {
        let from = component_of[dependency];
        let to = component_of[dependent];
        if from != to && component_edges[from].insert(to) {
            dep_counts[to] += 1;
        }
    }
    let mut ready: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (id, members) in components.iter().enumerate() {
        if dep_counts[id] == 0 {
            ready.insert((members[0], id));
        }
    }
    let mut ordered = Vec::with_capacity(count);
    while let Some((_, component_id)) = ready.iter().next().copied() {
        ready.remove(&(components[component_id][0], component_id));
        ordered.extend(components[component_id].iter().copied());
        for &dependent in &component_edges[component_id] {
            dep_counts[dependent] = dep_counts[dependent].saturating_sub(1);
            if dep_counts[dependent] == 0 {
                ready.insert((components[dependent][0], dependent));
            }
        }
    }
    if ordered.len() != count {
        return Err(StorePathError::Closure(
            "closure dependency graph could not be topologically ordered".into(),
        ));
    }
    Ok(ordered)
}

/// Stateful page sequence validator (pagination, order, digest and counts).
pub struct ClosurePageValidator {
    request_id: String,
    root: String,
    expected_digest: Option<ArtifactHash>,
    limits: StorePathLimits,
    next_page_index: u64,
    next_offset: u64,
    total_paths: Option<u64>,
    serving_node_id: Option<NodeId>,
    accumulator: Option<ClosureDigestAccumulator>,
    finished: bool,
}

impl ClosurePageValidator {
    /// Creates a validator for a closure page stream.
    pub fn new(
        request_id: &str,
        root: &str,
        expected_digest: Option<ArtifactHash>,
        limits: &StorePathLimits,
    ) -> Result<Self, StorePathError> {
        validate_label("request_id", request_id)?;
        validate_nix_store_path(root)?;
        Ok(Self {
            request_id: request_id.to_string(),
            root: root.to_string(),
            expected_digest,
            limits: limits.clone(),
            next_page_index: 0,
            next_offset: 0,
            total_paths: None,
            serving_node_id: None,
            accumulator: None,
            finished: false,
        })
    }

    /// Accepts and validates the next page, returning its entries for spooling.
    pub fn accept_page<'a>(
        &mut self,
        page: &'a StoreClosurePage,
    ) -> Result<&'a [StoreClosureEntry], StorePathError> {
        if self.finished {
            return Err(StorePathError::Invalid(
                "closure page received after final page".into(),
            ));
        }
        page.validate_structure(&self.limits)?;
        if page.request_id != self.request_id || page.root != self.root {
            return Err(StorePathError::Invalid(
                "closure page request_id/root mismatch".into(),
            ));
        }
        match self.expected_digest {
            Some(expected) if expected != page.closure_digest => {
                return Err(StorePathError::ClosureMismatch(format!(
                    "closure digest {} does not match expected {expected}",
                    page.closure_digest
                )))
            }
            None => self.expected_digest = Some(page.closure_digest),
            _ => {}
        }
        if page.page_index != self.next_page_index {
            return Err(StorePathError::Invalid(format!(
                "closure page index {} does not match expected {}",
                page.page_index, self.next_page_index
            )));
        }
        if page.offset != self.next_offset {
            return Err(StorePathError::Invalid(format!(
                "closure page offset {} does not match expected {}",
                page.offset, self.next_offset
            )));
        }
        match self.total_paths {
            Some(total) if total != page.total_paths => {
                return Err(StorePathError::Closure(
                    "closure total_paths changed between pages".into(),
                ))
            }
            None => self.total_paths = Some(page.total_paths),
            _ => {}
        }
        match self.serving_node_id {
            Some(node) if node != page.serving_node_id => {
                return Err(StorePathError::Closure(
                    "closure serving_node_id changed between pages".into(),
                ))
            }
            None => self.serving_node_id = Some(page.serving_node_id),
            _ => {}
        }
        let mut accumulator = match self.accumulator.take() {
            Some(accumulator) => accumulator,
            None => ClosureDigestAccumulator::new(&self.root, &self.limits)?,
        };
        for entry in &page.entries {
            accumulator.push_entry(entry)?;
        }
        self.accumulator = Some(accumulator);
        let end = page.offset + page.entries.len() as u64;
        self.next_page_index = self.next_page_index.saturating_add(1);
        self.next_offset = end;
        if page.complete {
            self.finished = true;
        }
        Ok(&page.entries)
    }

    /// Finishes the stream, verifying completeness and the closure digest.
    pub fn finish(self) -> Result<ArtifactHash, StorePathError> {
        if !self.finished {
            return Err(StorePathError::Closure(
                "closure page stream ended before final page".into(),
            ));
        }
        let Some(total) = self.total_paths else {
            return Err(StorePathError::Closure(
                "closure page stream contained no pages".into(),
            ));
        };
        if self.next_offset != total {
            return Err(StorePathError::Closure(format!(
                "closure page stream covered {} paths, expected {total}",
                self.next_offset
            )));
        }
        let Some(accumulator) = self.accumulator else {
            return Err(StorePathError::Closure(
                "closure page stream contained no entries".into(),
            ));
        };
        if accumulator.count() != total {
            return Err(StorePathError::Closure(format!(
                "closure entries {} do not match total_paths {total}",
                accumulator.count()
            )));
        }
        let digest = accumulator.finish()?;
        if let Some(expected) = self.expected_digest {
            if digest != expected {
                return Err(StorePathError::ClosureMismatch(format!(
                    "recomputed closure digest {digest} does not match expected {expected}"
                )));
            }
        }
        Ok(digest)
    }

    /// Total paths declared by the stream, once seen.
    pub fn total_paths(&self) -> Option<u64> {
        self.total_paths
    }

    /// Offset expected for the next page.
    pub fn next_offset(&self) -> u64 {
        self.next_offset
    }

    /// Whether the final page has been accepted.
    pub fn is_complete(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn entry(path: &str, refs: &[&str], nar: &[u8]) -> StoreClosureEntry {
        let mut references: Vec<String> = refs.iter().map(|value| (*value).to_string()).collect();
        references.sort();
        references.dedup();
        StoreClosureEntry {
            path: path.to_string(),
            references,
            deriver: None,
            nar_hash: NixSha256::of_bytes(nar),
            nar_size: nar.len() as u64,
            sigs: Vec::new(),
            ca: None,
            content_addressed: false,
        }
    }

    fn sample_entries() -> Vec<StoreClosureEntry> {
        let base = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        vec![entry(base, &[], b"base"), entry(root, &[base], b"root")]
    }

    fn sample_pages(entries: &[StoreClosureEntry], page_size: usize) -> Vec<StoreClosurePage> {
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let digest = closure_digest(root, entries, &StorePathLimits::default()).unwrap();
        entries
            .chunks(page_size)
            .enumerate()
            .map(|(index, chunk)| {
                let offset = index * page_size;
                let end = offset + chunk.len();
                let complete = end == entries.len();
                let mut page = StoreClosurePage {
                    version: STORE_CLOSURE_VERSION,
                    request_id: "req-1".into(),
                    root: root.into(),
                    closure_digest: digest,
                    page_index: index as u64,
                    offset: offset as u64,
                    total_paths: entries.len() as u64,
                    entries: chunk.to_vec(),
                    next_offset: (!complete).then_some(end as u64),
                    complete,
                    serving_node_id: key(7).node_id(),
                    signature: None,
                };
                page.sign(&key(7)).unwrap();
                page
            })
            .collect()
    }

    #[test]
    fn closure_digest_is_deterministic_and_independent_of_metadata() {
        let entries = sample_entries();
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let limits = StorePathLimits::default();
        let digest = validate_closure(root, &entries, &limits).unwrap();
        let reversed = [entries[1].clone(), entries[0].clone()];
        assert_eq!(closure_digest(root, &reversed, &limits).unwrap(), digest);

        // Signatures, content_addressed flag, pagination, source node,
        // timestamps and chunking do not enter the digest.
        let mut signed = entries.clone();
        signed[0].sigs = vec![format!(
            "test-1:{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [3u8; 64])
        )];
        assert_eq!(closure_digest(root, &signed, &limits).unwrap(), digest);

        // Content, references and CA do change the digest.
        let mut changed = entries.clone();
        changed[0].nar_size += 1;
        changed[0].nar_hash = NixSha256::of_bytes(b"different");
        assert_ne!(closure_digest(root, &changed, &limits).unwrap(), digest);
        let mut changed = entries.clone();
        changed[1].references = vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-other".into()];
        assert_ne!(closure_digest(root, &changed, &limits).unwrap(), digest);
        let roots = entries;
        let ca_hash = NixSha256::of_bytes(b"ca-content");
        let ca = format!("fixed:r:{}", ca_hash.to_narinfo());
        let ca_path = crate::store_path::derive_ca_store_path(&ca, "ca", &[], ca_hash).unwrap();
        let ca_entry = StoreClosureEntry {
            path: ca_path.clone(),
            references: Vec::new(),
            deriver: None,
            nar_hash: ca_hash,
            nar_size: 10,
            sigs: Vec::new(),
            ca: Some(ca),
            content_addressed: true,
        };
        let ca_root = entry(&roots[1].path, &[&ca_path], b"root");
        let mut changed = vec![ca_entry, ca_root];
        changed.sort_by(|left, right| left.path.cmp(&right.path));
        assert_ne!(closure_digest(root, &changed, &limits).unwrap(), digest);
    }

    #[test]
    fn closure_validation_requires_root_references_and_sorted_entries() {
        let entries = sample_entries();
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let limits = StorePathLimits::default();
        validate_closure(root, &entries, &limits).unwrap();

        let mut missing_root = entries.clone();
        missing_root.pop();
        assert!(validate_closure(root, &missing_root, &limits).is_err());

        let mut missing_ref = entries.clone();
        missing_ref[1].references =
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing".into()];
        assert!(validate_closure(root, &missing_ref, &limits).is_err());

        let swapped = [entries[1].clone(), entries[0].clone()];
        assert!(validate_closure(root, &swapped, &limits).is_err());
    }

    #[test]
    fn page_validation_and_stream_acceptance_roundtrip() {
        let entries = sample_entries();
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let limits = StorePathLimits::default();
        let pages = sample_pages(&entries, 1);
        let mut validator = ClosurePageValidator::new("req-1", root, None, &limits).unwrap();
        for page in &pages {
            page.validate_structure(&limits).unwrap();
            page.verify_signature().unwrap();
            validator.accept_page(page).unwrap();
        }
        let digest = validator.finish().unwrap();
        assert_eq!(digest, closure_digest(root, &entries, &limits).unwrap());

        // Wrong page order fails.
        let mut validator = ClosurePageValidator::new("req-1", root, None, &limits).unwrap();
        assert!(validator.accept_page(&pages[1]).is_err());

        // Duplicate/out-of-order paths within page fail.
        let mut bad = pages[0].clone();
        bad.entries[0].path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into();
        bad.entries.push(bad.entries[0].clone());
        assert!(bad.validate_structure(&limits).is_err());
    }

    #[test]
    fn page_signing_sets_serving_node_before_signature_bytes() {
        let mut page = sample_pages(&sample_entries(), 1).remove(0);
        page.serving_node_id = key(9).node_id();
        page.signature = None;
        page.sign(&key(7)).unwrap();
        assert_eq!(page.serving_node_id, key(7).node_id());
        page.verify_signature().unwrap();
        let mut wrong = page.clone();
        wrong.serving_node_id = key(9).node_id();
        assert!(wrong.verify_signature().is_err());
    }

    #[test]
    fn page_bounds_and_tampering_are_rejected() {
        let entries = sample_entries();
        let pages = sample_pages(&entries, 2);
        let mut page = pages[0].clone();
        page.serving_node_id = key(9).node_id();
        assert!(page.verify_signature().is_err());

        let mut page = sample_pages(&entries, 1)[0].clone();
        page.next_offset = Some(99);
        assert!(page
            .validate_structure(&StorePathLimits::default())
            .is_err());

        let mut page = sample_pages(&entries, 1)[0].clone();
        page.signature = None;
        assert!(matches!(
            page.verify_signature(),
            Err(StorePathError::TrustSignature(_))
        ));
    }

    #[test]
    fn topological_order_places_references_before_referrers_and_handles_cycles() {
        let a = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a";
        let b = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-b";
        let c = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-c";
        let entries = vec![
            entry(a, &[c], b"a"),
            entry(b, &[a], b"b"),
            entry(c, &[], b"c"),
        ];
        let order = topological_order(&entries).unwrap();
        let position = |path: &str| order.iter().position(|i| entries[*i].path == path).unwrap();
        assert!(position(c) < position(a));
        assert!(position(c) < position(b));
        assert_eq!(order.len(), 3);

        let entries = vec![
            entry(a, &[], b"a"),
            entry(b, &[a], b"b"),
            entry(c, &[b], b"c"),
        ];
        let order = topological_order(&entries).unwrap();
        assert_eq!(order, vec![0, 1, 2]);

        // A root whose path sorts before its cyclic dependencies must still
        // follow the cycle SCC, and nodes inside the SCC use path order.
        let entries = vec![
            entry(a, &[b], b"root"),
            entry(b, &[c], b"cycle-b"),
            entry(c, &[b], b"cycle-c"),
        ];
        let order = topological_order(&entries).unwrap();
        let position = |path: &str| {
            order
                .iter()
                .position(|index| entries[*index].path == path)
                .unwrap()
        };
        assert!(position(b) < position(c) || position(c) < position(b));
        assert!(position(b) < position(a));
        assert!(position(c) < position(a));
        assert_eq!(order, vec![1, 2, 0]);
    }

    #[test]
    fn closure_ref_and_page_request_validate_bounds() {
        let reference = StoreClosureRef {
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: ArtifactHash::of_bytes(b"digest"),
            source_node_id: key(7).node_id(),
            source_ticket: Some("nod-iroh:v1:abcdef".into()),
        };
        reference.validate().unwrap();
        let mut bad = reference.clone();
        bad.source_ticket = Some("line\nbreak".into());
        assert!(bad.validate().is_err());
        let mut bad = reference;
        bad.root = "/etc/passwd".into();
        assert!(bad.validate().is_err());

        let limits = StorePathLimits::default();
        let request = StoreClosurePageRequest {
            request_id: "req-1".into(),
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: None,
            offset: 0,
            limit: Some(16),
        };
        request.validate(&limits).unwrap();
        let mut bad = request;
        bad.limit = Some(0);
        assert!(bad.validate(&limits).is_err());
        let _ = from_unix_secs(1);
    }
}
