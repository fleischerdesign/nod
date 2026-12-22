//! OS subprocess runner adapter implementing [`ProcessRunnerPort`].

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use nod_domain::errors::NodError;
use nod_domain::ports::process::{CommandOutput, ProcessRunnerPort};

/// Runs local commands and captures their output.
#[derive(Debug, Clone, Default)]
pub struct OsProcessRunner;

#[async_trait]
impl ProcessRunnerPort for OsProcessRunner {
    async fn run(
        &self,
        program: &Path,
        args: &[String],
        stdin: Option<Vec<u8>>,
    ) -> Result<CommandOutput, NodError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            NodError::internal(format!("cannot start {}: {error}", program.display()))
        })?;
        if let Some(payload) = stdin {
            if let Some(mut handle) = child.stdin.take() {
                handle.write_all(&payload).await.map_err(|error| {
                    NodError::internal(format!(
                        "cannot write stdin to {}: {error}",
                        program.display()
                    ))
                })?;
            }
        }
        let output = child.wait_with_output().await.map_err(|error| {
            NodError::internal(format!("cannot wait for {}: {error}", program.display()))
        })?;
        Ok(CommandOutput {
            status: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}
