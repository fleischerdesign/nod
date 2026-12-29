//! Contract tests for the generic HTTP provider (`providers/http/`).
//!
//! A local Python stdlib HTTP server lives in a temporary directory; no
//! external network is used. The provider is exercised through the same
//! supervisor and reconcile use case as production.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nod::application::use_cases::reconcile::{execute, rollback, Desired, ReconcileOptions};
use nod::domain::errors::NodError;
use nod::domain::ownership::{NoopSink, Ownership};
use nod::domain::policy::Policy;
use nod::domain::ports::integration_runtime::ProviderFactoryPort;
use nod::domain::provider::{Change, ChangeKind, DesiredResource, ObservedResource, RollbackPlan};
use nod::infrastructure::provider::process::ProcessProviderFactory;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::io::AsyncBufReadExt;

/// Tests write executable copies and spawn processes; serialise the harness.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SERVER: &str = r#"
import json
import sys
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODE_FILE = sys.argv[1]
ITEMS = {}


def load_mode():
    try:
        with open(MODE_FILE, encoding="utf-8") as handle:
            value = json.load(handle)
            return value if isinstance(value, dict) else {}
    except Exception:
        return {}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, status, payload=None, headers=None):
        body = b"" if payload is None else json.dumps(payload).encode("utf-8")
        self.send_response(status)
        if payload is not None:
            self.send_header("Content-Type", "application/json")
        if headers:
            for key, value in headers.items():
                self.send_header(key, str(value))
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def read_json(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        raw = self.rfile.read(length) if length else b""
        if not raw:
            return {}
        return json.loads(raw.decode("utf-8"))

    def handle_one(self):
        mode = load_mode()
        if "auth" in mode and self.headers.get("Authorization") != mode["auth"]:
            return self.send_json(401, {"message": "unauthorized"})
        required = mode.get("required_header")
        if isinstance(required, dict):
            if self.headers.get(required.get("name", "")) != required.get("value"):
                return self.send_json(403, {"message": "missing header"})
        failures = mode.get("fail", {})
        if isinstance(failures, dict) and self.command in failures:
            status = int(failures[self.command])
            headers = {}
            if status == 429 and "retry_after" in mode:
                headers["Retry-After"] = str(mode["retry_after"])
            return self.send_json(status, {"message": f"forced {status}"}, headers)

        path = urllib.parse.urlparse(self.path).path
        id_field = mode.get("idField", "id")
        if path == "/items" and self.command == "GET":
            items = list(ITEMS.values())
            if mode.get("list_shape") == "array":
                return self.send_json(200, items)
            return self.send_json(200, {"data": {"items": items}})
        if path == "/items" and self.command == "POST":
            body = self.read_json()
            item_id = body.get(id_field)
            if not isinstance(item_id, str) or not item_id:
                return self.send_json(400, {"message": "missing id"})
            ITEMS[item_id] = body
            return self.send_json(201, body)
        if path.startswith("/items/"):
            item_id = urllib.parse.unquote(path[len("/items/"):])
            if self.command == "POST":
                body = self.read_json()
                if mode.get("forbid_body_id") and id_field in body:
                    return self.send_json(400, {"message": "id must not be in body"})
                if id_field not in body:
                    body[id_field] = item_id
                ITEMS[item_id] = body
                return self.send_json(201, body)
            if self.command in ("PUT", "PATCH"):
                body = self.read_json()
                if mode.get("forbid_body_id") and id_field in body:
                    return self.send_json(400, {"message": "id must not be in body"})
                if id_field not in body:
                    body[id_field] = item_id
                ITEMS[item_id] = body
                return self.send_json(200, body)
            if self.command == "DELETE":
                ITEMS.pop(item_id, None)
                return self.send_json(204, None)
        return self.send_json(404, {"message": "not found"})

    def do_GET(self):
        self.handle_one()

    def do_POST(self):
        self.handle_one()

    def do_PUT(self):
        self.handle_one()

    def do_PATCH(self):
        self.handle_one()

    def do_DELETE(self):
        self.handle_one()


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(server.server_address[1], flush=True)
server.serve_forever()
"#;

struct TestServer {
    child: tokio::process::Child,
    port: u16,
    mode_path: PathBuf,
    _dir: tempfile::TempDir,
}

impl TestServer {
    async fn start() -> Self {
        let dir = tempdir().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, SERVER).unwrap();
        let mode_path = dir.path().join("mode.json");
        std::fs::write(&mode_path, b"{}").unwrap();
        let mut child = tokio::process::Command::new("python3")
            .arg(&script)
            .arg(&mode_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("python3 starts the test server");
        let stdout = child.stdout.take().unwrap();
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("server prints its port")
            .unwrap()
            .expect("server printed a line");
        let port: u16 = line.trim().parse().expect("server printed a port number");
        Self {
            child,
            port,
            mode_path,
            _dir: dir,
        }
    }

    fn set_mode(&self, value: Value) {
        let temporary = self.mode_path.with_extension("tmp");
        std::fs::write(&temporary, serde_json::to_vec(&value).unwrap()).unwrap();
        std::fs::rename(&temporary, &self.mode_path).unwrap();
    }

    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }
}

fn copy_provider(dir: &Path) -> PathBuf {
    let source_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("providers/http");
    let script = dir.join("nod-provider-http.py");
    std::fs::copy(source_dir.join("nod-provider-http.py"), &script).unwrap();
    // Use a /bin/sh wrapper: /usr/bin/env is not present in hermetic Nix
    // environments, while python3 is on PATH in the dev/test environment.
    let command = dir.join("nod-provider-http");
    std::fs::write(
        &command,
        format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", script.display()),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&command).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&command, permissions).unwrap();
    std::fs::copy(source_dir.join("provider.json"), dir.join("provider.json")).unwrap();
    command
}

fn settings(port: u16) -> Value {
    json!({
        "baseUrl": format!("http://127.0.0.1:{port}"),
        "resources": {
            "http.item": {
                "list": {"method": "GET", "path": "/items"},
                "create": {"method": "POST", "path": "/items"},
                "update": {"method": "PATCH", "path": "/items/{id}"},
                "delete": {"method": "DELETE", "path": "/items/{id}"},
                "idField": "id",
                "listField": "data.items",
                "ownedField": "meta.owner",
                "ownedValue": "nod",
                "includeIdInBody": true
            }
        }
    })
}

fn desired(id: &str, value: &str) -> Desired {
    Desired {
        resources: vec![DesiredResource {
            kind: "http.item".to_string(),
            id: id.to_string(),
            attributes: json!({ "value": value }),
        }],
        absent: Vec::new(),
        derive: Vec::new(),
    }
}

fn empty_desired() -> Desired {
    Desired {
        resources: Vec::new(),
        absent: Vec::new(),
        derive: Vec::new(),
    }
}

#[tokio::test]
async fn http_provider_crud_round_trip_with_ownership_and_rollback() {
    let _guard = SERIAL.lock().await;
    let server = TestServer::start().await;
    let work = tempdir().unwrap();
    let provider = copy_provider(work.path());
    let settings = settings(server.port);
    let policy = Policy {
        protect: Vec::new(),
        max_deletions: 1,
    };

    // Empty observe -> create plan, no write.
    let preview = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(preview.observed, 0);
    assert_eq!(preview.planned, 1);
    assert_eq!(
        preview.planned_changes[0].kind,
        nod::domain::provider::ChangeKind::Create
    );
    assert!(preview.planned_changes[0].owned);
    assert!(!preview.planned_changes[0].destructive);
    assert_eq!(preview.applied, 0);

    // Apply create, then observe it as owned without any ownership record.
    let created = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(created.applied, 1);
    assert_eq!(created.verified, 1);
    assert!(created.failed.is_empty(), "{:?}", created.failed);
    assert_eq!(created.inverse.len(), 1);
    assert_eq!(
        created.inverse[0].change.kind,
        nod::domain::provider::ChangeKind::Delete
    );

    let observed = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(observed.observed, 1);
    assert_eq!(observed.unowned, 0, "the marker makes it owned");
    assert_eq!(observed.planned, 0, "attributes round-trip stably");
    assert_eq!(observed.verified, 1);

    // Update, then roll the update back with the recorded inverse.
    let updated = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v2"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(updated.planned, 1);
    assert_eq!(updated.applied, 1);
    assert_eq!(updated.verified, 1);
    assert_eq!(updated.inverse.len(), 1);
    assert_eq!(
        updated.inverse[0].change.kind,
        nod::domain::provider::ChangeKind::Update
    );

    let rollback_plan = RollbackPlan {
        integration: "http".to_string(),
        applied_at: 1,
        changes: updated.inverse.clone(),
        revision: None,
    };
    let restored = rollback(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &rollback_plan,
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(restored.restored, 1);
    assert!(restored.refused.is_empty(), "{:?}", restored.refused);
    assert!(restored.failed.is_empty(), "{:?}", restored.failed);

    let back_to_v1 = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(
        back_to_v1.planned, 0,
        "rollback restored the old attributes"
    );
    assert_eq!(back_to_v1.verified, 1);

    // Delete through reconcile, then roll the delete back to recreate it.
    let deleted = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &empty_desired(),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(deleted.planned, 1);
    assert_eq!(
        deleted.planned_changes[0].kind,
        nod::domain::provider::ChangeKind::Delete
    );
    assert!(deleted.planned_changes[0].owned);
    assert!(deleted.planned_changes[0].destructive);
    assert_eq!(deleted.applied, 1);
    assert_eq!(deleted.inverse.len(), 1);

    let delete_rollback = RollbackPlan {
        integration: "http".to_string(),
        applied_at: 2,
        changes: deleted.inverse.clone(),
        revision: None,
    };
    let recreated = rollback(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &delete_rollback,
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(recreated.restored, 1);

    let after_delete_rollback = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(after_delete_rollback.observed, 1);
    assert_eq!(after_delete_rollback.planned, 0);

    server.shutdown().await;
}

#[tokio::test]
async fn http_provider_supports_array_lists_custom_ids_and_optional_id_in_body() {
    let _guard = SERIAL.lock().await;
    let server = TestServer::start().await;
    let work = tempdir().unwrap();
    let provider = copy_provider(work.path());
    server.set_mode(json!({
        "list_shape": "array",
        "idField": "uid",
        "forbid_body_id": true
    }));
    let mut settings = settings(server.port);
    let resource = &mut settings["resources"]["http.item"];
    resource["idField"] = json!("uid");
    resource.as_object_mut().unwrap().remove("listField");
    resource["ownedField"] = json!("owner");
    resource["ownedValue"] = json!("fleet");
    resource["includeIdInBody"] = json!(false);
    resource["create"]["path"] = json!("/items/{id}");
    resource["update"]["path"] = json!("/items/{id}");

    let desired = desired("custom", "v1");
    let report = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired,
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &Policy {
            protect: Vec::new(),
            max_deletions: 1,
        },
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    // The server rejects any body containing the custom id field; success
    // proves includeIdInBody=false omitted it while the marker was still set.
    assert_eq!(report.applied, 1, "{:?}", report.failed);
    let observed = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired,
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &Policy {
            protect: Vec::new(),
            max_deletions: 1,
        },
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(observed.observed, 1);
    assert_eq!(observed.unowned, 0);
    assert_eq!(observed.planned, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn http_provider_maps_auth_headers_and_rate_limits() {
    let _guard = SERIAL.lock().await;
    let server = TestServer::start().await;
    let work = tempdir().unwrap();
    let provider = copy_provider(work.path());
    let token_env = format!("NOD_HTTP_PROVIDER_TOKEN_{}", std::process::id());
    std::env::set_var(&token_env, "secret-token");

    // Auth header + literal headers + tokenEnv.
    server.set_mode(json!({
        "auth": "Bearer secret-token",
        "required_header": {"name": "X-Fleet", "value": "prod"}
    }));
    let mut settings = settings(server.port);
    settings["tokenEnv"] = json!(token_env);
    settings["headers"] = json!({"X-Fleet": "prod"});
    let report = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &Policy::default(),
        std::slice::from_ref(&token_env),
        Duration::from_secs(5),
    )
    .await
    .expect("auth and literal headers reach the server");
    assert_eq!(report.observed, 0);

    // 401/403 during observe is an auth error.
    server.set_mode(json!({"fail": {"GET": 401}}));
    let error = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &Policy::default(),
        std::slice::from_ref(&token_env),
        Duration::from_secs(5),
    )
    .await
    .expect_err("401 is an auth error");
    assert!(matches!(error, NodError::Auth { .. }), "{error:?}");

    // 429 during observe is a rate limit carrying Retry-After.
    server.set_mode(json!({"fail": {"GET": 429}, "retry_after": 7}));
    let error = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &Policy::default(),
        std::slice::from_ref(&token_env),
        Duration::from_secs(5),
    )
    .await
    .expect_err("429 is a rate limit");
    match error {
        NodError::RateLimited {
            retry_after_secs, ..
        } => assert_eq!(retry_after_secs, Some(7)),
        other => panic!("unexpected error: {other:?}"),
    }

    // 429 during apply is a per-change rate-limited error and condition.
    server.set_mode(json!({"fail": {"POST": 429}, "retry_after": 3}));
    let report = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &Policy::default(),
        std::slice::from_ref(&token_env),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(report.applied, 0);
    assert!(report.inverse.is_empty());
    assert!(
        report
            .failed
            .iter()
            .any(|failure| failure.contains("rate-limited")),
        "{:?}",
        report.failed
    );
    assert!(
        report
            .conditions
            .iter()
            .any(|condition| condition.kind == "rate-limited"),
        "{:?}",
        report.conditions
    );

    // 401 during apply is a per-change auth error and condition.
    server.set_mode(json!({"fail": {"POST": 401}}));
    let report = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &Policy::default(),
        std::slice::from_ref(&token_env),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(report.applied, 0);
    assert!(
        report.failed.iter().any(|failure| failure.contains("auth")),
        "{:?}",
        report.failed
    );
    assert!(
        report
            .conditions
            .iter()
            .any(|condition| condition.kind == "auth"),
        "{:?}",
        report.conditions
    );

    std::env::remove_var(&token_env);
    server.shutdown().await;
}

#[tokio::test]
async fn provider_test_command_runs_write_conformance_for_the_http_provider() {
    let _guard = SERIAL.lock().await;
    let server = TestServer::start().await;
    let work = tempdir().unwrap();
    let provider = copy_provider(work.path());
    let settings_path = work.path().join("settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_vec(&settings(server.port)).unwrap(),
    )
    .unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "provider",
            "test",
            provider.to_str().unwrap(),
            "--settings",
            settings_path.to_str().unwrap(),
            "--write",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("settings    ok"), "stdout: {stdout}");
    assert!(stdout.contains("write       ok"), "stdout: {stdout}");

    let invalid_path = work.path().join("invalid.json");
    std::fs::write(
        &invalid_path,
        serde_json::to_vec(&json!({"baseUrl": 123, "resources": {}})).unwrap(),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "provider",
            "test",
            provider.to_str().unwrap(),
            "--settings",
            invalid_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("settings/baseUrl"), "stderr: {stderr}");

    server.shutdown().await;
}

#[tokio::test]
async fn http_provider_reports_conflict_when_the_remote_item_changed() {
    let _guard = SERIAL.lock().await;
    let server = TestServer::start().await;
    let work = tempdir().unwrap();
    let provider = copy_provider(work.path());
    let settings = settings(server.port);
    let policy = Policy {
        protect: Vec::new(),
        max_deletions: 1,
    };

    // Create the resource first.
    let created = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: true },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(created.applied, 1);

    let mut session = ProcessProviderFactory::new()
        .open(&provider, Duration::from_secs(5), &[], &[])
        .await
        .unwrap();
    let stale = Change {
        kind: ChangeKind::Update,
        owned: true,
        destructive: false,
        resource: DesiredResource {
            kind: "http.item".to_string(),
            id: "one".to_string(),
            attributes: json!({ "value": "v2" }),
        },
        expected: Some(ObservedResource {
            kind: "http.item".to_string(),
            id: "one".to_string(),
            attributes: json!({ "value": "v0" }),
            owned: true,
        }),
    };
    let response = session.apply(&settings, &[stale]).await.unwrap();
    assert_eq!(response.applied.len(), 1);
    assert!(!response.applied[0].ok);
    assert_eq!(response.applied[0].kind, "http.item");
    assert_eq!(
        response.applied[0]
            .error
            .as_ref()
            .map(|error| error.kind.as_str()),
        Some("conflict")
    );

    // The remote item was not overwritten.
    let still_v1 = execute(
        &ProcessProviderFactory::new(),
        &provider,
        &settings,
        &desired("one", "v1"),
        &Ownership::default(),
        &NoopSink,
        ReconcileOptions { apply: false },
        &policy,
        &[],
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(still_v1.planned, 0);

    server.shutdown().await;
}
