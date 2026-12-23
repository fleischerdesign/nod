//! Verified Git bundle/snapshot and local repository source delivery.
//!
//! `source.import` and `git.sync` never use Git-over-SSH: Git subprocesses
//! run with `GIT_ALLOW_PROTOCOL=file:http:https` and a bundle/repository is
//! verified (commit exists, tree exists, expected commit matches, destination
//! worktree is clean) before it is returned to the build capability.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio::process::Command;

use nod_domain::errors::NodError;

/// Runs `git` with the allowed local/HTTP protocols and no terminal prompts.
async fn git(cwd: Option<&Path>, args: &[&str]) -> Result<String, NodError> {
    let mut command = Command::new("git");
    if let Some(cwd) = cwd {
        command.arg("-C").arg(cwd);
    }
    command
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "file:http:https")
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);
    let output = command.output().await.map_err(|error| {
        NodError::deployment(format!("cannot launch git {}: {error}", args.join(" ")))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(NodError::deployment(format!(
            "git {} failed: {stderr}",
            args.join(" ")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn git_ok(cwd: Option<&Path>, args: &[&str]) -> bool {
    let mut command = Command::new("git");
    if let Some(cwd) = cwd {
        command.arg("-C").arg(cwd);
    }
    command
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "file:http:https")
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .status()
        .await
        .map(|status| status.success())
        .unwrap_or(false)
}

async fn verify_commit_and_tree(repo: &Path, commit: &str) -> Result<String, NodError> {
    let resolved = git(
        Some(repo),
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )
    .await?;
    let tree = git(Some(repo), &["rev-parse", &format!("{resolved}^{{tree}}")]).await?;
    if tree.len() != 40 {
        return Err(NodError::deployment(format!(
            "source verification produced an invalid tree hash `{tree}`"
        )));
    }
    Ok(tree)
}

async fn ensure_destination_clean(destination: &Path) -> Result<bool, NodError> {
    if !destination.exists() {
        return Ok(false);
    }
    if !destination.is_dir() {
        return Err(NodError::config(format!(
            "source destination {} is not a directory",
            destination.display()
        )));
    }
    let is_git = git_ok(Some(destination), &["rev-parse", "--is-inside-work-tree"]).await;
    if !is_git {
        let mut entries = tokio::fs::read_dir(destination).await.map_err(|error| {
            NodError::deployment(format!(
                "cannot inspect source destination {}: {error}",
                destination.display()
            ))
        })?;
        if entries
            .next_entry()
            .await
            .map_err(|error| {
                NodError::deployment(format!("cannot read source destination: {error}"))
            })?
            .is_some()
        {
            return Err(NodError::config(format!(
                "source destination {} is not empty and is not a Git repository",
                destination.display()
            )));
        }
        return Ok(false);
    }
    let status = git(
        Some(destination),
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .await?;
    if !status.is_empty() {
        return Err(NodError::conflict(format!(
            "source destination {} has uncommitted changes; refusing to overwrite local state",
            destination.display()
        )));
    }
    Ok(true)
}

/// Imports a verified Git bundle or local repository snapshot into a
/// destination worktree.
pub async fn import_source(arguments: &Value) -> Result<Value, NodError> {
    let destination = arguments
        .get("destination")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| NodError::config("source.import requires `destination`"))?;
    let expected_commit = arguments
        .get("expected_commit")
        .and_then(Value::as_str)
        .or_else(|| arguments.get("commit").and_then(Value::as_str));
    let branch = arguments.get("branch").and_then(Value::as_str);
    let bundle = arguments
        .get("bundle_path")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let repository = arguments
        .get("repository")
        .and_then(Value::as_str)
        .map(PathBuf::from);

    if let Some(repository) = repository {
        if !repository.is_dir() {
            return Err(NodError::config(format!(
                "source repository {} does not exist",
                repository.display()
            )));
        }
        let head = git(Some(&repository), &["rev-parse", "HEAD"]).await?;
        let commit = expected_commit.unwrap_or(head.as_str());
        let tree = verify_commit_and_tree(&repository, commit).await?;
        let head_commit = git(Some(&repository), &["rev-parse", "HEAD"]).await?;
        if expected_commit.is_some_and(|expected| expected != head_commit) {
            return Err(NodError::conflict(format!(
                "local repository {} is at {}, expected {}",
                repository.display(),
                head_commit,
                expected_commit.unwrap_or("")
            )));
        }
        let dirty = !git(
            Some(&repository),
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .await?
        .is_empty();
        if dirty && expected_commit.is_some() {
            return Err(NodError::conflict(format!(
                "local repository {} has uncommitted changes; refusing to build an unverified snapshot",
                repository.display()
            )));
        }
        if destination != repository {
            let target_clean = ensure_destination_clean(&destination).await?;
            if !target_clean {
                if let Some(parent) = destination.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|error| {
                        NodError::deployment(format!(
                            "cannot create source destination parent: {error}"
                        ))
                    })?;
                }
                git(
                    None,
                    &[
                        "clone",
                        "--no-checkout",
                        repository.to_str().unwrap_or_default(),
                        destination.to_str().unwrap_or_default(),
                    ],
                )
                .await?;
            }
            git(
                Some(&destination),
                &[
                    "fetch",
                    "--no-tags",
                    repository.to_str().unwrap_or_default(),
                    &head,
                ],
            )
            .await?;
            git(Some(&destination), &["checkout", "--detach", commit]).await?;
            let checked = git(Some(&destination), &["rev-parse", "HEAD"]).await?;
            if checked != commit {
                return Err(NodError::deployment(format!(
                    "source checkout is at {checked}, expected {commit}"
                )));
            }
            let tree = verify_commit_and_tree(&destination, commit).await?;
            return Ok(json!({
                "path": destination.display().to_string(),
                "commit": commit,
                "tree": tree,
                "source": "repository",
                "verified": true,
            }));
        }
        return Ok(json!({
            "path": repository.display().to_string(),
            "commit": commit,
            "tree": tree,
            "source": "repository",
            "verified": true,
        }));
    }

    let bundle = bundle
        .ok_or_else(|| NodError::config("source.import requires `bundle_path` or `repository`"))?;
    if !bundle.is_file() {
        return Err(NodError::config(format!(
            "source bundle {} does not exist",
            bundle.display()
        )));
    }
    let bundle_text = bundle.to_str().unwrap_or_default();
    // `git bundle verify` requires an existing repository; `list-heads`
    // validates the bundle format and refs from any working directory. The
    // clone/fetch below and the commit/tree verification validate objects.
    let heads = git(None, &["bundle", "list-heads", bundle_text]).await?;
    if heads.trim().is_empty() {
        return Err(NodError::deployment(format!(
            "source bundle {} contains no refs",
            bundle.display()
        )));
    }
    let target_clean = ensure_destination_clean(&destination).await?;
    if !target_clean {
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                NodError::deployment(format!("cannot create source destination parent: {error}"))
            })?;
        }
        let refspec = branch
            .map(|branch| format!("refs/heads/{branch}"))
            .unwrap_or_else(|| "HEAD".to_string());
        git(
            None,
            &[
                "clone",
                "--no-checkout",
                bundle_text,
                destination.to_str().unwrap_or_default(),
            ],
        )
        .await?;
        let checkout_ref = expected_commit.unwrap_or(refspec.as_str());
        git(Some(&destination), &["checkout", "--detach", checkout_ref]).await?;
    } else {
        let refspec = branch
            .map(|branch| format!("refs/heads/{branch}"))
            .unwrap_or_else(|| "HEAD".to_string());
        git(
            Some(&destination),
            &["fetch", "--no-tags", bundle_text, &refspec],
        )
        .await?;
        let checkout_ref = expected_commit.unwrap_or("FETCH_HEAD");
        git(Some(&destination), &["checkout", "--detach", checkout_ref]).await?;
    }
    let head = git(Some(&destination), &["rev-parse", "HEAD"]).await?;
    if let Some(expected) = expected_commit {
        if head != expected {
            return Err(NodError::conflict(format!(
                "imported source commit {head} does not match expected commit {expected}"
            )));
        }
    }
    let tree = verify_commit_and_tree(&destination, &head).await?;
    Ok(json!({
        "path": destination.display().to_string(),
        "commit": head,
        "tree": tree,
        "source": "bundle",
        "verified": true,
    }))
}

/// Synchronises a local repository or imports a bundle into a destination.
pub async fn sync_source(arguments: &Value) -> Result<Value, NodError> {
    if arguments.get("bundle_path").is_some() || arguments.get("repository").is_some() {
        let mut result = import_source(arguments).await?;
        if let Some(object) = result.as_object_mut() {
            object.insert("synced".to_string(), Value::Bool(true));
        }
        return Ok(result);
    }
    let repository = arguments
        .get("repository")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| NodError::config("git.sync requires `repository`"))?;
    if !repository.is_dir() {
        return Err(NodError::config(format!(
            "repository {} does not exist",
            repository.display()
        )));
    }
    let remote = arguments
        .get("remote")
        .and_then(Value::as_str)
        .unwrap_or("origin");
    let branch = arguments
        .get("branch")
        .and_then(Value::as_str)
        .unwrap_or("main");
    let expected_commit = arguments.get("expected_commit").and_then(Value::as_str);
    let dirty = !git(
        Some(&repository),
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .await?
    .is_empty();
    if dirty {
        return Err(NodError::conflict(format!(
            "repository {} has uncommitted changes; sync deploys commits only",
            repository.display()
        )));
    }
    let before = git(Some(&repository), &["rev-parse", "HEAD"]).await?;
    git(Some(&repository), &["fetch", "--prune", remote, branch]).await?;
    let fetched = match git(
        Some(&repository),
        &["rev-parse", &format!("{remote}/{branch}")],
    )
    .await
    {
        Ok(value) => value,
        Err(_) => git(Some(&repository), &["rev-parse", "FETCH_HEAD"]).await?,
    };
    let target = expected_commit.unwrap_or(fetched.as_str());
    if let Some(expected) = expected_commit {
        if fetched != expected {
            return Err(NodError::conflict(format!(
                "fetched commit {fetched} does not match expected commit {expected}"
            )));
        }
    }
    let current_branch = git(Some(&repository), &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    if current_branch == branch {
        git(
            Some(&repository),
            &["merge", "--ff-only", &format!("{remote}/{branch}")],
        )
        .await?;
    } else {
        let ancestor = git_ok(
            Some(&repository),
            &["merge-base", "--is-ancestor", &before, target],
        )
        .await;
        if !ancestor {
            return Err(NodError::conflict(format!(
                "refusing non-fast-forward update from {before} to {target}"
            )));
        }
        git(Some(&repository), &["checkout", "--detach", target]).await?;
    }
    let head = git(Some(&repository), &["rev-parse", "HEAD"]).await?;
    let tree = verify_commit_and_tree(&repository, &head).await?;
    Ok(json!({
        "path": repository.display().to_string(),
        "commit": head,
        "tree": tree,
        "source": "repository",
        "synced": true,
        "verified": true,
    }))
}
