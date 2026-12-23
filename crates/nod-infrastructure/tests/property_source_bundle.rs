//! Deterministic property-style tests for Git bundle/source verification.

use std::path::Path;
use std::process::Command;

use serde_json::json;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "nod-test")
        .env("GIT_AUTHOR_EMAIL", "nod-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "nod-test")
        .env("GIT_COMMITTER_EMAIL", "nod-test@example.invalid")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[tokio::test]
async fn git_bundles_verify_commit_and_reject_wrong_or_dirty_state() {
    for seed in 1..=6u64 {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        std::fs::write(
            repo.join("payload.txt"),
            format!("seed-{seed}-{}", seed * 17),
        )
        .unwrap();
        git(&repo, &["add", "payload.txt"]);
        git(&repo, &["commit", "-q", "-m", &format!("seed {seed}")]);
        let commit = git(&repo, &["rev-parse", "HEAD"]);
        let bundle = temp.path().join(format!("source-{seed}.bundle"));
        git(
            &repo,
            &["bundle", "create", bundle.to_str().unwrap(), "HEAD"],
        );

        let destination = temp.path().join(format!("dest-{seed}"));
        let result = nod_infrastructure::source::import_source(&json!({
            "bundle_path": bundle.display().to_string(),
            "destination": destination.display().to_string(),
            "expected_commit": commit,
        }))
        .await
        .expect("verified bundle imports");
        assert_eq!(result["verified"], true);
        assert_eq!(result["commit"], commit);
        assert_eq!(
            std::fs::read_to_string(destination.join("payload.txt")).unwrap(),
            format!("seed-{seed}-{}", seed * 17)
        );

        // A mismatched expected commit is refused before checkout completes.
        let wrong_destination = temp.path().join(format!("wrong-{seed}"));
        let wrong = nod_infrastructure::source::import_source(&json!({
            "bundle_path": bundle.display().to_string(),
            "destination": wrong_destination.display().to_string(),
            "expected_commit": "0000000000000000000000000000000000000000",
        }))
        .await;
        assert!(wrong.is_err(), "wrong commit must be rejected");

        // A dirty destination is refused rather than overwritten.
        std::fs::write(destination.join("payload.txt"), "dirty").unwrap();
        let dirty = nod_infrastructure::source::import_source(&json!({
            "bundle_path": bundle.display().to_string(),
            "destination": destination.display().to_string(),
            "expected_commit": commit,
        }))
        .await;
        assert!(dirty.is_err(), "dirty destination must be rejected");
    }
}
