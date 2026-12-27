//! Multi-process safety tests for shared store-path staging state and
//! `published.json` state mutation. Child processes are spawned from the same
//! test binary via an environment-selected helper test.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nod_domain::artifact::ArtifactHash;
use nod_domain::ports::store_path::StorePathStatePort;
use nod_domain::store_path::PublishedRoot;
use nod_infrastructure::store_path::staging::{
    StagingClock, StagingEngine, StagingEngineConfig, StagingMode,
};

const CHUNK_A: &[u8] = b"cross-process chunk a";
const CHUNK_B: &[u8] = b"cross-process chunk b";

fn config() -> StagingEngineConfig {
    StagingEngineConfig {
        max_bytes: 1024 * 1024,
        max_disk_percent: None,
        min_free_bytes: 0,
        ttl_secs: 60,
        temp_ttl_secs: 60,
        max_concurrent_transfers: 4,
        cleanup_interval_secs: 30,
    }
}

fn clock() -> StagingClock {
    Arc::new(nod_domain::time::now)
}

fn spawn_child(action: &str, dir: &Path, tag: &str, extra: &[(&str, String)]) -> Child {
    let exe = std::env::current_exe().expect("test executable path");
    let mut command = Command::new(exe);
    command
        .args([
            "--exact",
            "cross_process_child_worker",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("NOD_XPROC_ACTION", action)
        .env("NOD_XPROC_DIR", dir)
        .env("NOD_XPROC_TAG", tag);
    for (key, value) in extra {
        command.env(key, value);
    }
    command.spawn().expect("spawn helper child")
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for marker {}", path.display());
}

fn wait_child(child: Child) -> String {
    let output = child.wait_with_output().expect("wait helper child");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "child failed: status={}\nstdout:{stdout}\nstderr:{stderr}",
        output.status
    );
    stdout
}

fn marker(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn signal(path: &Path) {
    fs::write(path, b"go").expect("write signal");
}

fn stage_root(dir: &Path) -> PathBuf {
    dir.join("shared/store/staging")
}

fn state_root(dir: &Path) -> PathBuf {
    dir.join("shared/store")
}

fn published(path: &str) -> PublishedRoot {
    PublishedRoot {
        root: path.into(),
        closure_digest: ArtifactHash::of_bytes(path.as_bytes()),
        path_count: 1,
        total_nar_bytes: 16,
        owner: "xproc".into(),
        expires_at: None,
    }
}

#[tokio::test]
async fn cross_process_child_worker() {
    let Ok(action) = std::env::var("NOD_XPROC_ACTION") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("NOD_XPROC_DIR").expect("dir env"));
    let tag = std::env::var("NOD_XPROC_TAG").expect("tag env");
    let ready = marker(&dir, &format!("{tag}_ready"));
    let go = marker(&dir, &format!("{tag}_go"));
    let go2 = marker(&dir, &format!("{tag}_go2"));
    match action.as_str() {
        "hold_a" => {
            let state =
                nod_infrastructure::store_path::state::FileStorePathState::new(state_root(&dir))
                    .unwrap();
            let root_a = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-proc-a";
            // Blocking state write in a child process racing with `concurrent_b`.
            state.put_published_root(&published(root_a)).await.unwrap();
            let staging =
                StagingEngine::open(stage_root(&dir), config(), clock(), StagingMode::Persistent)
                    .unwrap();
            let hash = ArtifactHash::of_bytes(CHUNK_A);
            let lease = staging
                .acquire_operation("core", "proc-a", &[(hash, CHUNK_A.len() as u64)])
                .unwrap();
            staging.put_chunk(&lease, &hash, CHUNK_A, 1024).unwrap();
            let temp = staging.create_temp_path("import").unwrap();
            fs::write(&temp, b"live temp").unwrap();
            fs::write(marker(&dir, "temp_path"), temp.display().to_string()).unwrap();
            signal(&ready);
            wait_for_file(&go);
            // Finish while B still references the chunk: must not delete it.
            staging.finish_success(&lease, &[hash]).unwrap();
            staging.remove_temp_path(&temp).unwrap();
            signal(&marker(&dir, "a_finished"));
            // Keep process alive until B has verified the shared chunk.
            wait_for_file(&go2);
        }
        "concurrent_b" => {
            let state =
                nod_infrastructure::store_path::state::FileStorePathState::new(state_root(&dir))
                    .unwrap();
            let root_b = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-proc-b";
            state.put_published_root(&published(root_b)).await.unwrap();
            let staging =
                StagingEngine::open(stage_root(&dir), config(), clock(), StagingMode::Persistent)
                    .unwrap();
            let temp_path = fs::read_to_string(marker(&dir, "temp_path")).unwrap();
            assert!(
                Path::new(&temp_path).exists(),
                "live process temp was removed by another process startup/cleanup"
            );
            assert_eq!(staging.cleanup_temp().unwrap(), 0);
            assert!(Path::new(&temp_path).exists());
            let hash = ArtifactHash::of_bytes(CHUNK_A);
            let lease = staging
                .acquire_operation("core", "proc-b", &[(hash, CHUNK_A.len() as u64)])
                .unwrap();
            assert!(
                lease.available_chunks.contains(&hash),
                "chunk staged by live process was not reusable"
            );
            staging.put_chunk(&lease, &hash, CHUNK_A, 1024).unwrap();
            signal(&ready);
            wait_for_file(&go);
            let data = staging.get_chunk("core", &hash, 1024).unwrap().unwrap();
            assert_eq!(data, CHUNK_A);
            signal(&marker(&dir, "b_checked"));
            wait_for_file(&go2);
            staging.finish_success(&lease, &[hash]).unwrap();
        }
        "crash_c" => {
            let staging =
                StagingEngine::open(stage_root(&dir), config(), clock(), StagingMode::Persistent)
                    .unwrap();
            let hash = ArtifactHash::of_bytes(CHUNK_B);
            let lease = staging
                .acquire_operation("core", "proc-crash", &[(hash, CHUNK_B.len() as u64)])
                .unwrap();
            staging.put_chunk(&lease, &hash, CHUNK_B, 1024).unwrap();
            let temp = staging.create_temp_path("crash").unwrap();
            fs::write(&temp, b"crash temp").unwrap();
            fs::write(
                marker(&dir, "c_crash_temp_path"),
                temp.display().to_string(),
            )
            .unwrap();
            fs::write(marker(&dir, "c_crash_op_id"), lease.id.clone()).unwrap();
            signal(&marker(&dir, "c_crash_ready"));
            std::process::exit(0);
        }
        other => panic!("unknown child action {other}"),
    }
}

#[tokio::test]
async fn cross_process_staging_state_publication_and_crash_resume_are_safe() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    let child_a = spawn_child("hold_a", dir, "a", &[]);
    wait_for_file(&marker(dir, "a_ready"));

    let child_b = spawn_child("concurrent_b", dir, "b", &[]);
    wait_for_file(&marker(dir, "b_ready"));
    // Both processes published concurrently without losing either entry.
    let state =
        nod_infrastructure::store_path::state::FileStorePathState::new(state_root(dir)).unwrap();
    let roots = state.load_published_roots().await.unwrap();
    assert_eq!(
        roots.len(),
        2,
        "concurrent publication lost an entry: {roots:?}"
    );

    signal(&marker(dir, "a_go"));
    // A finishes with the chunk marked imported while B still references it.
    wait_for_file(&marker(dir, "a_finished"));
    let hash_a = ArtifactHash::of_bytes(CHUNK_A);
    let chunk_path = stage_root(dir)
        .join("chunks/core")
        .join(&hash_a.to_hex()[..2])
        .join(hash_a.to_hex());
    assert!(
        chunk_path.exists(),
        "live cross-process reference was deleted"
    );
    signal(&marker(dir, "b_go"));
    wait_for_file(&marker(dir, "b_checked"));
    signal(&marker(dir, "a_go2"));
    signal(&marker(dir, "b_go2"));
    wait_child(child_a);
    wait_child(child_b);
    // Both published roots survive process exits.
    let roots = state.load_published_roots().await.unwrap();
    assert_eq!(roots.len(), 2);
    // After both references are released, the imported chunk is reclaimed.
    assert!(
        !stage_root(dir)
            .join("chunks/core")
            .join(&hash_a.to_hex()[..2])
            .join(hash_a.to_hex())
            .exists(),
        "unreferenced chunk was not reclaimed"
    );

    // Crash cleanup: a dead process's op/temp are cleaned on the next open,
    // while its verified chunk remains resumable until TTL.
    let child_c = spawn_child("crash_c", dir, "c", &[]);
    wait_for_file(&marker(dir, "c_crash_ready"));
    let crash_temp = PathBuf::from(fs::read_to_string(marker(dir, "c_crash_temp_path")).unwrap());
    let crashed_op_id = fs::read_to_string(marker(dir, "c_crash_op_id")).unwrap();
    assert!(crash_temp.exists());
    wait_child(child_c);
    let staging =
        StagingEngine::open(stage_root(dir), config(), clock(), StagingMode::Persistent).unwrap();
    assert!(!crash_temp.exists(), "dead process temp was not cleaned");
    assert!(
        !stage_root(dir)
            .join("ops")
            .join(format!("{crashed_op_id}.json"))
            .exists(),
        "dead process operation record was not cleaned"
    );
    let hash_b = ArtifactHash::of_bytes(CHUNK_B);
    let lease = staging
        .acquire_operation("core", "resume", &[(hash_b, CHUNK_B.len() as u64)])
        .unwrap();
    assert_eq!(
        lease.available_chunks,
        vec![hash_b],
        "verified chunk from crashed process was not resumable"
    );
    assert_eq!(
        staging.get_chunk("core", &hash_b, 1024).unwrap().unwrap(),
        CHUNK_B
    );
}
