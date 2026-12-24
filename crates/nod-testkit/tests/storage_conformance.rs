//! Shared storage conformance suite execution against local FS and the
//! deterministic S3-compatible test server, plus S3 fault-injection cases.

use std::path::Path;
use std::sync::Arc;

use nod_domain::cache::model::*;
use nod_domain::cache::storage::{CacheS3Config, CacheStorageBackend};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::{CacheDataPort, CacheStoragePort};
use nod_infrastructure::cache::{
    object_backend::CacheObjectBackend, LocalCacheStorage, S3ObjectBackend,
};
use nod_testkit::s3_server::{S3TestServer, S3TestServerOptions};
use nod_testkit::storage_conformance::run_storage_conformance;

const FIVE_MIB: u64 = 5 * 1024 * 1024;

fn write_secret(path: &Path, value: &str) {
    std::fs::write(path, value).expect("write credential file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("credential mode 0600");
    }
}

fn s3_config(
    server: &S3TestServer,
    temp: &Path,
    mutate: impl FnOnce(&mut CacheS3Config),
) -> CacheS3Config {
    let access = temp.join("s3-access-key");
    let secret = temp.join("s3-secret-key");
    if !access.exists() {
        write_secret(&access, &server.access_key_id);
        write_secret(&secret, &server.secret_access_key);
    }
    let mut config = CacheS3Config {
        endpoint: Some(server.endpoint.clone()),
        bucket: Some(server.bucket.clone()),
        prefix: "conf".into(),
        region: "us-east-1".into(),
        path_style: true,
        access_key_id_file: Some(access),
        secret_access_key_file: Some(secret),
        timeout_secs: 5,
        connect_timeout_secs: 2,
        max_retries: 1,
        retry_backoff_ms: 1,
        multipart_threshold_bytes: FIVE_MIB,
        multipart_part_size_bytes: FIVE_MIB,
        read_your_writes: true,
        ..Default::default()
    };
    mutate(&mut config);
    config.validate().expect("S3 test config validates");
    config
}

fn conformance_limits() -> CacheLimits {
    CacheLimits {
        max_nar_bytes: 16 * 1024 * 1024,
        max_chunk_bytes: 1024 * 1024,
        max_chunks: 8192,
        max_manifest_bytes: 1024 * 1024,
        max_narinfo_bytes: 1024 * 1024,
        max_closure_paths: 128,
    }
}

fn conformance_chunking() -> ChunkingSpec {
    ChunkingSpec {
        min: 64,
        avg: 128,
        max: 512,
    }
}

#[tokio::test]
async fn local_storage_passes_shared_conformance_suite() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("cache");
    let storage = Arc::new(LocalCacheStorage::open(&root).unwrap());
    let storage_port: Arc<dyn CacheStoragePort> = storage.clone();
    let data_port: Arc<dyn CacheDataPort> = storage;
    run_storage_conformance(
        storage_port,
        data_port,
        temp.path(),
        CacheNamespace::default(),
        ChunkPoolMode::Isolated,
        conformance_chunking(),
        conformance_limits(),
    )
    .await;
}

#[tokio::test]
async fn s3_compatible_storage_passes_shared_conformance_suite_and_uses_objects() {
    let temp = tempfile::tempdir().unwrap();
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |_| {});
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    let debug = format!("{backend:?}");
    assert!(!debug.contains(&server.secret_access_key));
    assert!(!debug.contains(&server.access_key_id));
    let root = temp.path().join("cache");
    let storage = Arc::new(LocalCacheStorage::open_with_backend(&root, backend).unwrap());
    let storage_port: Arc<dyn CacheStoragePort> = storage.clone();
    let data_port: Arc<dyn CacheDataPort> = storage;
    run_storage_conformance(
        storage_port,
        data_port,
        temp.path(),
        CacheNamespace::default(),
        ChunkPoolMode::Isolated,
        conformance_chunking(),
        conformance_limits(),
    )
    .await;
    let keys = server.object_keys();
    assert!(
        keys.iter().any(|key| key.starts_with("conf/chunks/")),
        "S3 backend must store chunks as objects: {keys:?}"
    );
    assert!(
        keys.iter().any(|key| key.starts_with("conf/manifests/")),
        "S3 backend must store manifests as objects: {keys:?}"
    );
    let requests = server.requests();
    assert!(
        requests
            .iter()
            .any(|request| request.path.contains("/conf/variants/")),
        "S3 backend must store variants as objects: {requests:?}"
    );
    assert!(
        !root.join("chunks").exists(),
        "remote backend must not create local chunk object storage"
    );
    assert!(
        !root.join("manifests").exists(),
        "remote backend must not create local manifest object storage"
    );
    let requests = server.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|request| request.had_authorization));
    assert!(!server.saw_secret_in_header());
    assert!(
        requests.iter().any(
            |request| request.query.contains("uploads") || request.query.contains("partNumber")
        ),
        "large variant should use multipart upload: {:?}",
        requests
            .iter()
            .filter(|request| request.method == "POST" || request.method == "PUT")
            .map(|request| (request.method.clone(), request.query.clone()))
            .collect::<Vec<_>>()
    );
    server.shutdown().await;
}

#[tokio::test]
async fn s3_backend_handles_conditional_writes_retries_and_pagination() {
    let temp = tempfile::tempdir().unwrap();
    let server = S3TestServer::start(S3TestServerOptions {
        bucket: "nod-faults".into(),
        access_key_id: "fault-access".into(),
        secret_access_key: "fault-secret".into(),
        page_size: 2,
    })
    .await
    .unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "faults".into();
        config.max_retries = 2;
        config.retry_backoff_ms = 1;
        config.read_your_writes = false;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    backend.put_bytes("obj/a", b"first").await.unwrap();
    let duplicate = backend.put_bytes("obj/a", b"first").await.unwrap();
    assert!(
        !duplicate.created,
        "conditional write must detect existing key"
    );
    assert_eq!(server.object_bytes("faults/obj/a").unwrap(), b"first");

    server.fail_next(503, 1);
    let before = server.requests().len();
    backend.put_bytes("obj/b", b"retried").await.unwrap();
    assert!(
        server.requests().len() >= before + 2,
        "503 must be retried with backoff"
    );
    assert!(server.object_keys().contains(&"faults/obj/b".to_string()));

    for index in 0..5u8 {
        backend
            .put_bytes(&format!("list/{index}"), &[b'k', index])
            .await
            .unwrap();
    }
    let listed = backend.list("list/").await.unwrap();
    assert_eq!(
        listed,
        (0..5u8)
            .map(|index| format!("list/{index}"))
            .collect::<Vec<_>>()
    );

    server.fail_next(500, 20);
    let error = backend.put_bytes("obj/blocked", b"x").await.unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "cache.s3.unavailable"),
        "persistent 5xx must map to cache.s3.unavailable: {error:?}"
    );
    server.clear_faults();
    server.shutdown().await;
}

#[tokio::test]
async fn s3_backend_maps_auth_not_found_timeout_etag_and_truncation_errors() {
    let temp = tempfile::tempdir().unwrap();

    // 403 -> Auth
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "auth".into();
        config.max_retries = 0;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    server.fail_next(403, 1);
    let error = backend.put_bytes("obj/a", b"x").await.unwrap_err();
    assert!(matches!(error, NodError::Auth { .. }), "{error:?}");
    server.clear_faults();
    assert!(backend
        .get_bytes("obj/missing", 1024)
        .await
        .unwrap()
        .is_none());
    assert!(backend.head("obj/missing").await.unwrap().is_none());
    let range_error = backend.get_range("obj/missing", 0, 1).await.unwrap_err();
    assert!(
        matches!(range_error, NodError::Artifact { ref code, .. } if code == "cache.s3.not_found"),
        "{range_error:?}"
    );
    server.shutdown().await;

    // ETag mismatch
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "etag".into();
        config.max_retries = 0;
        config.read_your_writes = true;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    server.set_etag_mismatch(true);
    let error = backend.put_bytes("obj/a", b"x").await.unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "cache.s3.etag_mismatch"),
        "{error:?}"
    );
    server.set_etag_mismatch(false);
    server.truncate_next_put();
    let error = backend
        .put_bytes("obj/truncated", b"abcdefgh")
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            NodError::Artifact { ref code, .. }
                if code == "cache.s3.read_your_writes" || code == "cache.s3.etag_mismatch"
        ),
        "{error:?}"
    );
    server.shutdown().await;

    // Truncated GET body mapping
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "trunc".into();
        config.max_retries = 0;
        config.read_your_writes = false;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    backend.put_bytes("obj/a", &vec![b'x'; 4096]).await.unwrap();
    server.truncate_next_get();
    let error = backend.get_bytes("obj/a", 8192).await.unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { .. }),
        "truncated GET must map to a typed artifact error: {error:?}"
    );
    server.shutdown().await;

    // Slow response -> Timeout
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "timeout".into();
        config.timeout_secs = 1;
        config.connect_timeout_secs = 1;
        config.max_retries = 0;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    server.set_delay_ms(1300);
    let started = std::time::Instant::now();
    let error = backend.put_bytes("obj/slow", b"x").await.unwrap_err();
    assert!(matches!(error, NodError::Timeout { .. }), "{error:?}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(900));
    server.shutdown().await;
}

#[tokio::test]
async fn s3_backend_multipart_retries_parts_and_aborts_on_failure() {
    let temp = tempfile::tempdir().unwrap();
    let payload: Vec<u8> = (0..(6 * 1024 * 1024u64))
        .map(|index| ((index * 131 + 7) & 0xff) as u8)
        .collect();
    let source = temp.path().join("large.bin");
    std::fs::write(&source, &payload).unwrap();

    // One part fails once -> retried and upload succeeds.
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "mp".into();
        config.max_retries = 1;
        config.retry_backoff_ms = 1;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    server.fail_next_part(1);
    let outcome = backend
        .put_file("large/object", &source, payload.len() as u64)
        .await
        .unwrap();
    assert!(outcome.created);
    assert_eq!(
        server.object_bytes("mp/large/object").unwrap().len(),
        payload.len()
    );
    assert!(server
        .requests()
        .iter()
        .any(|request| request.query.contains("partNumber")));
    assert_eq!(server.upload_count(), 0);
    server.shutdown().await;

    // Part failure with no retries aborts the multipart upload.
    let server = S3TestServer::start_default().await.unwrap();
    let config = s3_config(&server, temp.path(), |config| {
        config.prefix = "abort".into();
        config.max_retries = 0;
    });
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    server.fail_next_part(1);
    let error = backend
        .put_file("large/aborted", &source, payload.len() as u64)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "cache.s3.unavailable"
        ),
        "{error:?}"
    );
    assert_eq!(server.upload_count(), 0, "failed multipart must be aborted");
    assert!(!server
        .object_keys()
        .contains(&"abort/large/aborted".to_string()));
    server.shutdown().await;
}

#[test]
fn storage_config_rejects_insecure_credentials_and_inline_secrets() {
    let temp = tempfile::tempdir().unwrap();
    let access = temp.path().join("access");
    let secret = temp.path().join("secret");
    std::fs::write(&access, "id").unwrap();
    std::fs::write(&secret, "secret").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&access, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let config = CacheS3Config {
        endpoint: Some("http://127.0.0.1:9000".into()),
        bucket: Some("nod-cache".into()),
        path_style: true,
        access_key_id_file: Some(access.clone()),
        secret_access_key_file: Some(secret.clone()),
        ..Default::default()
    };
    assert!(S3ObjectBackend::from_config(&config).is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = S3ObjectBackend::from_config(&config).unwrap_err();
        assert!(error.to_string().contains("0600"), "{error}");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let inline = serde_json::from_str::<CacheS3Config>(
        r#"{"endpoint":"http://127.0.0.1:9000","bucket":"nod-cache","secret_access_key":"inline"}"#,
    );
    assert!(inline.is_err());
    // Environment mode is validated as a distinct reference mode.
    let env_config = CacheS3Config {
        access_key_id_file: None,
        secret_access_key_file: None,
        access_key_id_env: Some("NOD_S3_KEY_ID".into()),
        secret_access_key_env: Some("NOD_S3_SECRET".into()),
        ..config.clone()
    };
    env_config.validate().unwrap();
    let mut both = env_config;
    both.access_key_id_file = Some(access);
    both.secret_access_key_file = Some(secret);
    assert!(both.validate().is_err());
    let local = nod_domain::cache::storage::CacheStorageConfig {
        backend: CacheStorageBackend::Local,
        s3: config,
    };
    assert!(local.validate().is_err());
}
