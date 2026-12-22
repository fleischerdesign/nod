//! Text file input port used by application operations.
//!
//! Reading operator-supplied files (provider settings, desired-state files)
//! is an adapter concern; the application layer receives the text through
//! this port so it remains free of filesystem I/O.

use std::path::Path;

use crate::errors::NodError;

/// Reads operator input files.
pub trait InputFilePort: Send + Sync {
    /// Reads the UTF-8 text at `path`.
    fn read_text(&self, path: &Path) -> Result<String, NodError>;
}
