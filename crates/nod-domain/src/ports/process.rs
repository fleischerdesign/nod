//! Subprocess execution port for application use cases.
//!
//! Use cases that need to run a local helper binary (for example
//! `switch-to-configuration dry-activate` or notification hooks) ask the
//! bound adapter to execute it; the application layer contains no process
//! spawning code.

use std::path::Path;

use async_trait::async_trait;

use crate::errors::NodError;

/// Captured result of one completed subprocess invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit status code, when the process exited normally.
    pub status: Option<i32>,
    /// Captured standard output bytes.
    pub stdout: Vec<u8>,
    /// Captured standard error bytes.
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// Whether the command exited with status zero.
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

/// Runs a command to completion with optional standard input.
#[async_trait]
pub trait ProcessRunnerPort: Send + Sync {
    /// Runs `program` with `args`, writing `stdin` when supplied, and returns
    /// its captured output.
    async fn run(
        &self,
        program: &Path,
        args: &[String],
        stdin: Option<Vec<u8>>,
    ) -> Result<CommandOutput, NodError>;
}
