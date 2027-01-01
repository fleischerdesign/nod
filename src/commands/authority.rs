//! `nod authority` — customer-held authorization status, verification and
//! local CLI-only signing tools (ADR-091).

use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use colored::Colorize;
use serde::{Deserialize, Serialize};

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::authority::{
    release_authorization_status, release_authorization_verify, ReleaseAuthorizationStatusInput,
    ReleaseAuthorizationStatusOutput, ReleaseAuthorizationVerifyInput,
    ReleaseAuthorizationVerifyOutput,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::errors::NodError;
use crate::domain::identity::{NodeId, NodeKeypair};
use crate::domain::release_authorization::{
    authorization_from_statement, parse_builder_statement_bytes, AuthorizationError,
    BuilderReleaseStatement,
};
use crate::domain::time::{from_unix_secs, now, Timestamp};
use crate::infrastructure::crypto::{generate_node_keypair, random_nonce};

const KEY_FILE_SCHEMA: &str = "nod-authorization-key/v1";

/// Private authorization key file JSON schema (secret never printed).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorizationKeyFile {
    schema: String,
    algorithm: String,
    public_key: String,
    secret_key: String,
    #[serde(default)]
    label: Option<String>,
    created_at: Timestamp,
}

impl std::fmt::Debug for AuthorizationKeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizationKeyFile")
            .field("schema", &self.schema)
            .field("algorithm", &self.algorithm)
            .field("public_key", &self.public_key)
            .field("secret_key", &"<redacted>")
            .field("label", &self.label)
            .field("created_at", &self.created_at)
            .finish()
    }
}

fn invalid_key_file(message: impl Into<String>) -> NodError {
    NodError::config(format!("authorization key file: {}", message.into()))
}

fn load_authorization_key(path: &Path) -> Result<NodeKeypair, NodError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| invalid_key_file(format!("cannot inspect {}: {error}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(invalid_key_file(format!(
            "{} must be a regular file, not a symlink or directory",
            path.display()
        )));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(invalid_key_file(format!(
            "{} has insecure permissions {mode:o}; expected 0600 (group/other must not be readable)",
            path.display()
        )));
    }
    let raw = fs::read(path)
        .map_err(|error| invalid_key_file(format!("cannot read {}: {error}", path.display())))?;
    let file: AuthorizationKeyFile = serde_json::from_slice(&raw)
        .map_err(|_| invalid_key_file(format!("{} is not a valid key file", path.display())))?;
    if file.schema != KEY_FILE_SCHEMA {
        return Err(invalid_key_file(format!(
            "{} schema must be `{KEY_FILE_SCHEMA}`",
            path.display()
        )));
    }
    if file.algorithm != "ed25519" {
        return Err(invalid_key_file(format!(
            "{} algorithm must be `ed25519`",
            path.display()
        )));
    }
    let secret = decode_hex_array::<32>(&file.secret_key)
        .map_err(|error| invalid_key_file(format!("{} secret_key: {error}", path.display())))?;
    let keypair = NodeKeypair::from_secret_bytes(secret);
    if keypair.node_id().to_hex() != file.public_key {
        return Err(invalid_key_file(format!(
            "{} public_key does not match secret_key",
            path.display()
        )));
    }
    Ok(keypair)
}

fn decode_hex_array<const N: usize>(value: &str) -> Result<[u8; N], String> {
    if value.len() != N * 2 {
        return Err(format!("expected {} lowercase hex characters", N * 2));
    }
    let bytes = value.as_bytes();
    let mut out = [0u8; N];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        out[index] = (hex_nibble(pair[0]).ok_or("must be lowercase hex")? << 4)
            | hex_nibble(pair[1]).ok_or("must be lowercase hex")?;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn write_new_private(path: &Path, bytes: &[u8]) -> Result<(), NodError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            NodError::config(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            NodError::config(format!(
                "refusing to overwrite existing authorization key file {}",
                path.display()
            ))
        } else {
            NodError::config(format!("cannot create {}: {error}", path.display()))
        }
    })?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| {
            NodError::config(format!(
                "cannot set permissions on {}: {error}",
                path.display()
            ))
        })?;
    file.write_all(bytes)
        .map_err(|error| NodError::config(format!("cannot write {}: {error}", path.display())))?;
    file.flush()
        .map_err(|error| NodError::config(format!("cannot flush {}: {error}", path.display())))?;
    file.sync_all()
        .map_err(|error| NodError::config(format!("cannot sync {}: {error}", path.display())))?;
    Ok(())
}

fn write_new_public(path: &Path, bytes: &[u8]) -> Result<(), NodError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            NodError::config(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o644);
    let mut file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            NodError::config(format!(
                "refusing to overwrite existing public key file {}",
                path.display()
            ))
        } else {
            NodError::config(format!("cannot create {}: {error}", path.display()))
        }
    })?;
    file.set_permissions(fs::Permissions::from_mode(0o644))
        .map_err(|error| {
            NodError::config(format!(
                "cannot set permissions on {}: {error}",
                path.display()
            ))
        })?;
    file.write_all(bytes)
        .map_err(|error| NodError::config(format!("cannot write {}: {error}", path.display())))?;
    file.flush()
        .map_err(|error| NodError::config(format!("cannot flush {}: {error}", path.display())))?;
    Ok(())
}

/// Executes `nod authority status`.
pub async fn execute_status(ctx: AppContext, output: &OutputOptions) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), Path::new("."));
    let status = release_authorization_status(&op_ctx, ReleaseAuthorizationStatusInput {}).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ReleaseAuthorizationStatus.as_str(), &status)?;
        return Ok(());
    }
    render_status(&status);
    Ok(())
}

/// Executes `nod authority verify --document PATH`.
pub async fn execute_verify(
    ctx: AppContext,
    document_path: &Path,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let bytes = fs::read(document_path).map_err(|error| {
        ApiError::from(NodError::config(format!(
            "cannot read authorization document {}: {error}",
            document_path.display()
        )))
    })?;
    let document: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        ApiError::from(NodError::authorization(AuthorizationError::Invalid(
            error.to_string(),
        )))
    })?;
    let op_ctx = OperationsContext::new(Arc::new(ctx), Path::new("."));
    let result = release_authorization_verify(
        &op_ctx,
        ReleaseAuthorizationVerifyInput {
            document,
            now: None,
        },
    )
    .await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ReleaseAuthorizationVerify.as_str(), &result)?;
        return Ok(());
    }
    render_verify(&result);
    Ok(())
}

/// Executes `nod authority keygen`.
pub fn execute_keygen(
    key_out: &Path,
    public_key_out: &Path,
    label: Option<String>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let keypair = generate_node_keypair().map_err(ApiError::from)?;
    let secret = keypair.secret_bytes_for_store();
    let public_key = keypair.node_id().to_hex();
    let file = AuthorizationKeyFile {
        schema: KEY_FILE_SCHEMA.to_string(),
        algorithm: "ed25519".to_string(),
        public_key: public_key.clone(),
        secret_key: hex_encode(&secret),
        label: label.clone(),
        created_at: now(),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|error| ApiError::from(NodError::internal(error.to_string())))?;
    write_new_private(key_out, &bytes).map_err(ApiError::from)?;
    write_new_public(public_key_out, format!("{public_key}\n").as_bytes())
        .map_err(ApiError::from)?;
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::cli_ops::AUTHORITY_KEYGEN,
            &serde_json::json!({
                "public_key": public_key,
                "key_out": key_out.display().to_string(),
                "public_key_out": public_key_out.display().to_string(),
                "label": label,
            }),
        )?;
    } else {
        println!("{}", "→".cyan());
        println!("  public key  {}", public_key.bold());
        println!("  private key {}", key_out.display());
        println!("  public file {}", public_key_out.display());
        println!(
            "  {}",
            "store the private key offline; it is never printed".dimmed()
        );
    }
    Ok(())
}

fn render_status(status: &ReleaseAuthorizationStatusOutput) {
    println!(
        "{} customer-held authority {}",
        "→".cyan(),
        if status.enabled {
            "enabled".green().to_string()
        } else {
            "disabled".yellow().to_string()
        }
    );
    if let Some(kind) = &status.authority_kind {
        println!("  kind        {kind}");
    }
    if let Some(coordinator) = &status.coordinator_node_id {
        println!("  coordinator {coordinator}");
    }
    println!("  keys        {}", status.authorization_keys.len());
    for key in &status.authorization_keys {
        println!("    {key}");
    }
    println!("  max validity {} day(s)", status.max_validity_days);
    println!(
        "  local rollback {}",
        if status.local_rollback { "on" } else { "off" }
    );
    println!("  highest release {}", status.highest_release);
    if let Some(binding) = &status.highest_release_binding {
        println!(
            "    binding {} {} {:?}",
            binding.target_host, binding.closure, binding.actions
        );
    }
    if let Some(last) = &status.last_authorization {
        println!(
            "  last        {} release={} signer={} expires={}",
            last.authorization_id, last.release, last.signer, last.expires_at
        );
    }
    println!("  state schema v{}", status.state_schema_version);
    if let Some(last) = status.local_rollbacks.last() {
        println!(
            "  last local rollback {} permit={} previous={}",
            last.status.as_str(),
            last.permit_id,
            last.previous_closure.as_deref().unwrap_or("none")
        );
    }
}

fn render_verify(result: &ReleaseAuthorizationVerifyOutput) {
    println!("{} authorization valid", "✓".green().bold());
    if let Some(release) = result.release {
        println!("  release {release}");
    }
    if let Some(digest) = &result.authorization_digest {
        println!("  digest  {digest}");
    }
    for check in &result.checks {
        println!("  {} {}", check.name, check.status);
    }
}

/// Executes `nod authority sign`.
#[allow(clippy::too_many_arguments)]
pub fn execute_sign(
    statement_path: &Path,
    key_path: &Path,
    builder_keys: &[String],
    release: u64,
    valid_days: u32,
    expected_offline_days: Option<u32>,
    authorization_id: Option<String>,
    out: Option<&Path>,
    yes: bool,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    if !(1..=365).contains(&valid_days) {
        return Err(ApiError::from(NodError::config(
            "--valid-days must be 1..=365",
        )));
    }
    if let Some(expected) = expected_offline_days {
        if valid_days < expected {
            return Err(ApiError::from(NodError::refused(format!(
                "validity of {valid_days} day(s) does not cover the expected offline window of {expected} day(s)"
            ))));
        }
    }
    if release == 0 {
        return Err(ApiError::from(NodError::config(
            "--release must be greater than zero",
        )));
    }
    let keypair = load_authorization_key(key_path).map_err(ApiError::from)?;
    let statement_bytes = fs::read(statement_path).map_err(|error| {
        ApiError::from(NodError::config(format!(
            "cannot read builder statement {}: {error}",
            statement_path.display()
        )))
    })?;
    let statement = parse_builder_statement_bytes(&statement_bytes)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let mut pinned = Vec::with_capacity(builder_keys.len());
    for builder_key in builder_keys {
        pinned.push(NodeId::parse_hex(builder_key.trim()).map_err(|error| {
            ApiError::from(NodError::config(format!(
                "invalid --builder-key `{builder_key}`: {error}"
            )))
        })?);
    }
    let issued_at = from_unix_secs(now().timestamp() as u64);
    statement
        .verify(&pinned, now())
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let confirmation_text =
        statement_confirmation(&statement, release, valid_days, expected_offline_days);
    if output.is_machine() {
        eprintln!("{confirmation_text}");
    } else {
        println!("{confirmation_text}");
    }
    let interactive = std::io::stdin().is_terminal();
    if !interactive && !yes {
        return Err(ApiError::from(NodError::refused(
            "refusing to sign in a non-interactive terminal without --yes",
        )));
    }
    if interactive && !yes {
        print!("Sign this release? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).map_err(|error| {
            ApiError::from(NodError::config(format!(
                "cannot read confirmation: {error}"
            )))
        })?;
        if !matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
            return Err(ApiError::from(NodError::refused("signing cancelled")));
        }
    }
    let nonce = random_nonce().map_err(ApiError::from)?;
    let authorization_id =
        authorization_id.unwrap_or_else(|| format!("release-{release}-{}", &nonce.to_hex()[..16]));
    let expires_at = issued_at + chrono::Duration::days(i64::from(valid_days));
    let mut authorization = authorization_from_statement(
        &statement,
        release,
        authorization_id.clone(),
        nonce,
        issued_at,
        expires_at,
    );
    authorization
        .sign(&keypair)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let digest = authorization
        .digest()
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    if let Some(out) = out {
        let bytes = serde_json::to_vec_pretty(&authorization)
            .map_err(|error| ApiError::from(NodError::internal(error.to_string())))?;
        fs::write(out, bytes).map_err(|error| {
            ApiError::from(NodError::config(format!(
                "cannot write authorization {}: {error}",
                out.display()
            )))
        })?;
    }
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::cli_ops::AUTHORITY_SIGN,
            &serde_json::json!({
                "authorization_id": authorization_id,
                "release": release,
                "authorization_digest": digest,
                "expires_at": expires_at,
                "out": out.map(|path| path.display().to_string()),
                "authorization": out.is_none().then_some(&authorization),
            }),
        )?;
    } else if let Some(out) = out {
        println!(
            "{} signed release {} ({})\n  saved {}",
            "✓".green().bold(),
            release,
            digest,
            out.display()
        );
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&authorization).unwrap_or_default()
        );
    }
    Ok(())
}

fn statement_confirmation(
    statement: &BuilderReleaseStatement,
    release: u64,
    valid_days: u32,
    expected_offline_days: Option<u32>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("Release {release}, valid {valid_days} day(s)"));
    if let Some(expected) = expected_offline_days {
        out.push_str(&format!(" (expected offline window {expected} day(s))"));
    }
    out.push('\n');
    out.push_str(&format!("Summary: {}\n", statement.summary));
    out.push_str(&format!(
        "Prepared by: {} (builder {}{})\n",
        statement.prepared_by,
        statement.builder.node_id,
        statement
            .builder
            .label
            .as_deref()
            .map(|label| format!(", {label}"))
            .unwrap_or_default()
    ));
    out.push_str(&format!("Targets ({}):\n", statement.targets.len()));
    for target in &statement.targets {
        out.push_str(&format!(
            "  {} -> {} ({})\n",
            target.target_host, target.closure, target.closure_digest
        ));
    }
    if !statement.checks.is_empty() {
        out.push_str("Checks:\n");
        for check in &statement.checks {
            out.push_str(&format!(
                "  {}: {:?} {}\n",
                check.name, check.status, check.detail
            ));
        }
    }
    out.push_str(&format!(
        "Undo: {} {}\n",
        if statement.undo.available {
            "available"
        } else {
            "not available"
        },
        statement.undo.description
    ));
    out
}

/// Executes `nod authority statement-sign`.
pub fn execute_statement_sign(
    draft_path: &Path,
    key_path: &Path,
    out_path: &Path,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let keypair = load_authorization_key(key_path).map_err(ApiError::from)?;
    let bytes = fs::read(draft_path).map_err(|error| {
        ApiError::from(NodError::config(format!(
            "cannot read builder statement draft {}: {error}",
            draft_path.display()
        )))
    })?;
    let mut statement = parse_builder_statement_bytes(&bytes)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    statement
        .sign(&keypair)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let digest = statement
        .digest()
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let signed = serde_json::to_vec_pretty(&statement)
        .map_err(|error| ApiError::from(NodError::internal(error.to_string())))?;
    fs::write(out_path, signed).map_err(|error| {
        ApiError::from(NodError::config(format!(
            "cannot write signed statement {}: {error}",
            out_path.display()
        )))
    })?;
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::cli_ops::AUTHORITY_STATEMENT_SIGN,
            &serde_json::json!({
                "statement_id": statement.statement_id,
                "builder_node_id": statement.builder.node_id.to_hex(),
                "statement_digest": digest,
                "out": out_path.display().to_string(),
            }),
        )?;
    } else {
        println!(
            "{} signed builder statement {} ({})\n  saved {}",
            "✓".green().bold(),
            statement.statement_id,
            digest,
            out_path.display()
        );
    }
    Ok(())
}
