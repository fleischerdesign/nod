//! Local filesystem reader for operator input files.

use std::path::Path;

use nod_domain::errors::NodError;
use nod_domain::ports::input_files::InputFilePort;

/// Reads UTF-8 files from the local filesystem.
#[derive(Debug, Clone, Default)]
pub struct LocalInputFiles;

impl InputFilePort for LocalInputFiles {
    fn read_text(&self, path: &Path) -> Result<String, NodError> {
        std::fs::read_to_string(path)
            .map_err(|error| NodError::config(format!("cannot read {}: {error}", path.display())))
    }
}
