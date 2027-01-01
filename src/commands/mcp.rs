//! `nod mcp`: catalog-driven MCP stdio server (ADR-049).

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, ProtocolVersion, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, ServerInitializeError};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::Value;

use crate::application::catalog::{
    enabled_descriptors, enabled_specs, spec, CapabilityId, CapabilitySpec, Effect,
};
use crate::application::config_layer::{FeatureSet, CONFIG_LAYER_FEATURE};
use crate::application::contract::{ApiError, Envelope};
use crate::application::operations::dispatch::execute_capability;
use crate::application::operations::OperationsContext;
use crate::commands::wiring;
use crate::commands::wiring::default_state_dir;
use crate::commands::wiring::{CliArtifactRuntime, CliStorePathRuntime};
use crate::domain::actor::Actor;
use crate::domain::control::ResolvedDaemonTarget;
use crate::domain::errors::NodError;
use crate::domain::event::Event;
use crate::domain::ports::daemon_control::DaemonControlPort;
use crate::domain::ports::events::EventSink;
use crate::infrastructure::control::{agent_token_from_env, local_daemon_socket, DaemonClient};

/// Embedded agent guide exposed as `nod://guide`.
const AGENT_GUIDE: &str = include_str!("../../docs/agent-guide.md");

/// Short server instructions pointing agents at the embedded resources.
const SERVER_INSTRUCTIONS: &str = "nod is a NixOS fleet orchestration and GitOps daemon engine. \
Tools are derived from the nod capability catalog: observe first with read-only tools, plan or \
preview before applying, and use explicit scopes for fleet operations. Read the nod://guide \
resource for the full operating contract and nod://capabilities for the catalog JSON. Mutating \
tools may require daemon peer authorization. Long-running tools run synchronously and return \
the final machine envelope; the asynchronous daemon path is daemon_trigger plus daemon_events.";

/// The nod MCP server handler.
#[derive(Clone)]
pub struct NodMcpServer {
    flake_path: PathBuf,
    read_only: bool,
    governance: Option<wiring::Governance>,
    features: FeatureSet,
}

enum McpRuntime {
    Artifacts(CliArtifactRuntime),
    Store(CliStorePathRuntime),
}

impl McpRuntime {
    async fn shutdown(self) {
        match self {
            McpRuntime::Artifacts(runtime) => runtime.shutdown().await,
            McpRuntime::Store(runtime) => runtime.shutdown().await,
        }
    }
}

impl NodMcpServer {
    /// Builds a server over one flake root.
    pub fn new(flake_path: impl Into<PathBuf>, read_only: bool) -> Self {
        Self {
            flake_path: flake_path.into(),
            read_only,
            governance: None,
            features: FeatureSet::none(),
        }
    }

    /// Binds the enabled feature set used to filter tools and calls.
    pub fn with_features(mut self, features: FeatureSet) -> Self {
        self.features = features;
        self
    }

    /// Binds process governance (actor, policy, approvals, state dir).
    pub fn with_governance(mut self, governance: wiring::Governance) -> Self {
        self.governance = Some(governance);
        self
    }

    async fn build_context(
        &self,
        id: CapabilityId,
        args: &Value,
        event_sink: Option<Arc<dyn EventSink>>,
    ) -> Result<OperationsContext, ApiError> {
        self.build_context_inner(id, args, event_sink, false)
            .await
            .map(|(ctx, runtime)| {
                drop(runtime);
                ctx
            })
    }

    async fn build_context_inner(
        &self,
        id: CapabilityId,
        _args: &Value,
        event_sink: Option<Arc<dyn EventSink>>,
        with_artifacts: bool,
    ) -> Result<(OperationsContext, Option<McpRuntime>), ApiError> {
        // MCP always uses the resolved governance/global state directory.
        // Sync input cannot choose the state dir or lock location.
        let mut governance = self.governance.clone();
        if let Some(governance) = &mut governance {
            *governance = governance.reload_policy().map_err(ApiError::from)?;
            // Each MCP invocation owns its context and closes it before
            // returning; keep its lazy endpoint handles out of the process
            // scope so long-lived servers do not accumulate them.
            *governance = governance.with_fresh_shutdown_scope();
        }
        let mut resolved_actor: Option<Actor> = None;
        if agent_token_from_env().is_some() {
            let client = DaemonClient::from_env();
            let target = ResolvedDaemonTarget::Local {
                socket: local_daemon_socket(),
            };
            let actor = client
                .auth_resolve(&target)
                .await
                .map_err(wiring::map_agent_resolve_error)?;
            if let Some(governance) = &mut governance {
                governance.actor = actor;
            } else {
                resolved_actor = Some(actor);
            }
        }
        let state_dir = governance
            .as_ref()
            .map(|governance| governance.state_dir.clone())
            .unwrap_or_else(default_state_dir);
        let (mut app, artifact_runtime) =
            if matches!(id, CapabilityId::StorePull | CapabilityId::StoreServe) {
                let node_config = wiring::load_node_config(None).map_err(ApiError::from)?;
                let require_iroh = id == CapabilityId::StorePull;
                let store_runtime = wiring::start_store_path_runtime(&node_config, require_iroh)
                    .await
                    .map_err(ApiError::from)?;
                let app = match &governance {
                    Some(governance) => governance
                        .production_with_node_config(&self.flake_path, None)
                        .map_err(ApiError::from)?,
                    None => wiring::production(&self.flake_path).map_err(ApiError::from)?,
                }
                .with_store_path_service(store_runtime.service());
                (app, Some(McpRuntime::Store(store_runtime)))
            } else {
                match &governance {
                    Some(governance) if with_artifacts => {
                        let (app, runtime) = governance
                            .production_with_node_config_and_artifacts(&self.flake_path, None)
                            .await
                            .map_err(ApiError::from)?;
                        (app, runtime.map(McpRuntime::Artifacts))
                    }
                    Some(governance) => (
                        governance
                            .production(&self.flake_path)
                            .map_err(ApiError::from)?,
                        None,
                    ),
                    None => (
                        wiring::production(&self.flake_path).map_err(ApiError::from)?,
                        None,
                    ),
                }
            };
        if let Some(actor) = resolved_actor {
            app = app.with_actor(actor);
        }
        let app = wiring::with_sync(app, &state_dir).map_err(ApiError::from)?;
        let app = match event_sink {
            Some(sink) => app.with_event_sink(sink),
            None => app,
        };
        Ok((
            OperationsContext::new(Arc::new(app), &self.flake_path)
                .with_daemon(Arc::new(DaemonClient::from_env()) as Arc<dyn DaemonControlPort>),
            artifact_runtime,
        ))
    }

    async fn invoke(&self, id: CapabilityId, args: Value) -> CallToolResult {
        self.invoke_with_sink(id, args, None).await
    }

    async fn invoke_with_sink(
        &self,
        id: CapabilityId,
        args: Value,
        event_sink: Option<Arc<dyn EventSink>>,
    ) -> CallToolResult {
        let envelope: Envelope<Value> = if spec(id).feature.is_some_and(|feature| {
            feature == CONFIG_LAYER_FEATURE && !self.features.enabled(feature)
        }) {
            Envelope::error(
                id.as_str(),
                ApiError::from(NodError::config_layer(
                    "config.feature_disabled",
                    "the configuration layer is disabled; set [config_layer] enabled = true in .nod.toml",
                )),
            )
        } else if self.read_only && spec(id).effect != Effect::ReadOnly {
            Envelope::error(
                id.as_str(),
                ApiError::read_only(format!(
                    "tool '{}' is disabled because nod mcp is running in read-only mode",
                    id.as_str()
                )),
            )
        } else {
            let daemon_target = ResolvedDaemonTarget::Local {
                socket: local_daemon_socket(),
            };
            let daemon = DaemonClient::from_env();
            if id == CapabilityId::StoreServe && daemon.ping(&daemon_target).await.is_ok() {
                match daemon
                    .execute_capability(&daemon_target, "store.serve", args)
                    .await
                {
                    Ok(data) => Envelope::success(id.as_str(), data),
                    Err(error) => Envelope::error(id.as_str(), ApiError::from(error)),
                }
            } else {
                match self.build_context_inner(id, &args, event_sink, true).await {
                    Ok((ctx, runtime)) => {
                        let result = execute_capability(id, &ctx, args).await;
                        if let Some(app) = ctx.app_opt() {
                            app.shutdown().await;
                        }
                        if let Some(runtime) = runtime {
                            runtime.shutdown().await;
                        }
                        match result {
                            Ok(data) => Envelope::success(id.as_str(), data),
                            Err(error) => Envelope::error(id.as_str(), error),
                        }
                    }
                    Err(error) => Envelope::error(id.as_str(), error),
                }
            }
        };
        let is_error = !envelope.is_ok();
        let value = serde_json::to_value(&envelope).unwrap_or_else(|error| {
            serde_json::json!({
                "schema_version": 1,
                "ok": false,
                "operation": id.as_str(),
                "error": ApiError::internal(format!("cannot serialize envelope: {error}")).body,
            })
        });
        tool_result(value, is_error)
    }
}

struct ProgressSink {
    sender: tokio::sync::mpsc::UnboundedSender<Event>,
}

impl EventSink for ProgressSink {
    fn emit(&self, event: Event) {
        let _ = self.sender.send(event);
    }
}

fn start_progress_forwarder(
    context: &RequestContext<RoleServer>,
    token: ProgressToken,
) -> (Arc<ProgressSink>, tokio::task::JoinHandle<()>) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let sink = Arc::new(ProgressSink { sender });
    let peer = context.peer.clone();
    let worker = tokio::spawn(async move {
        let mut count: u64 = 0;
        while let Some(event) = receiver.recv().await {
            count = count.saturating_add(1);
            let param = ProgressNotificationParam::new(token.clone(), count as f64)
                .with_message(progress_message(&event));
            if let Err(error) = peer.notify_progress(param).await {
                tracing::debug!(%error, "MCP progress notification failed");
            }
        }
    });
    (sink, worker)
}

fn progress_message(event: &Event) -> String {
    match event {
        Event::OperationStarted {
            operation, hosts, ..
        } => {
            if hosts.is_empty() {
                format!("operation_started {operation}")
            } else {
                format!("operation_started {operation} [{}]", hosts.join(", "))
            }
        }
        Event::OperationProgress {
            operation,
            host,
            step,
            message,
            ..
        } => {
            let mut text = format!("operation_progress {operation} step={step}");
            if let Some(host) = host {
                text.push_str(&format!(" host={host}"));
            }
            if let Some(message) = message {
                text.push_str(&format!(": {message}"));
            }
            text
        }
        Event::OperationFinished {
            operation,
            ok,
            error,
            ..
        } => {
            let mut text = format!("operation_finished {operation} ok={ok}");
            if let Some(error) = error {
                text.push_str(&format!(": {error}"));
            }
            text
        }
        other => other.kind().to_string(),
    }
}

fn tool_result(envelope: Value, is_error: bool) -> CallToolResult {
    let pretty = serde_json::to_string_pretty(&envelope).unwrap_or_else(|_| envelope.to_string());
    let mut result = if is_error {
        CallToolResult::structured_error(envelope)
    } else {
        CallToolResult::structured(envelope)
    };
    result.content = vec![ContentBlock::text(pretty)];
    result
}

fn schema_object(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    }
}

fn tool_for(entry: &CapabilitySpec) -> Tool {
    let descriptor = entry.descriptor();
    let annotations = entry.annotations();
    let tool_annotations = ToolAnnotations::with_title(entry.title)
        .read_only(annotations.read_only_hint)
        .destructive(annotations.destructive_hint)
        .idempotent(annotations.idempotent_hint)
        .open_world(annotations.open_world_hint);
    Tool::new(
        entry.id.as_str(),
        entry.description,
        schema_object(descriptor.input_schema),
    )
    .with_title(entry.title)
    .with_raw_output_schema(schema_object(descriptor.output_schema))
    .with_annotations(tool_annotations)
}

fn resource_list() -> Vec<Resource> {
    vec![
        Resource::new("nod://guide", "agent-guide")
            .with_title("nod agent guide")
            .with_description("Operating contract for AI agents using nod's CLI or MCP server.")
            .with_mime_type("text/markdown"),
        Resource::new("nod://capabilities", "capabilities")
            .with_title("nod capability catalog")
            .with_description("The v1 machine-facing capability catalog as JSON.")
            .with_mime_type("application/json"),
    ]
}

impl ServerHandler for NodMcpServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("nod", env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2026_07_28,
        ])
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = enabled_specs(&self.features)
            .into_iter()
            .filter(|entry| entry.mcp_exposed)
            .filter(|entry| !self.read_only || entry.effect == Effect::ReadOnly)
            .map(tool_for)
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.as_ref();
        let id = name
            .parse::<CapabilityId>()
            .map_err(|_| McpError::invalid_params(format!("unknown tool '{name}'"), None))?;
        if !spec(id).mcp_exposed {
            return Err(McpError::invalid_params(
                format!("unknown tool '{name}'"),
                None,
            ));
        }
        let progress_token = context.meta.get_progress_token().or_else(|| {
            request
                .meta
                .as_ref()
                .and_then(|meta| meta.get_progress_token())
        });
        let args = match request.arguments {
            Some(map) => Value::Object(map),
            None => Value::Object(JsonObject::new()),
        };
        let result = match progress_token {
            Some(token) => {
                let (sink, worker) = start_progress_forwarder(&context, token);
                let result = self.invoke_with_sink(id, args, Some(sink)).await;
                let _ = tokio::time::timeout(Duration::from_secs(2), worker).await;
                result
            }
            None => self.invoke(id, args).await,
        };
        Ok(result.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(resource_list()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let (text, mime) = match request.uri.as_str() {
            "nod://guide" => (AGENT_GUIDE.to_string(), "text/markdown"),
            "nod://capabilities" => {
                let text = serde_json::to_string_pretty(&enabled_descriptors(&self.features))
                    .map_err(|error| {
                        McpError::internal_error(
                            format!("cannot serialize capability catalog: {error}"),
                            None,
                        )
                    })?;
                (text, "application/json")
            }
            other => {
                return Err(McpError::resource_not_found(
                    format!("resource not found: {other}"),
                    None,
                ))
            }
        };
        let contents = ResourceContents::text(text, request.uri).with_mime_type(mime);
        Ok(ReadResourceResult::new(vec![contents]).into())
    }
}

/// Runs the MCP stdio server until the client closes stdin.
pub async fn execute(flake_path: &Path, read_only: bool) -> Result<(), ApiError> {
    execute_with_governance(flake_path, read_only, None).await
}

/// Runs the MCP server with process governance bound to every tool context.
pub async fn execute_with_governance(
    flake_path: &Path,
    read_only: bool,
    governance: Option<wiring::Governance>,
) -> Result<(), ApiError> {
    let features = wiring::load_feature_set(flake_path).map_err(ApiError::from)?;
    let mut server = NodMcpServer::new(flake_path, read_only).with_features(features);
    if let Some(governance) = governance {
        server = server.with_governance(governance);
    }
    let running = match server.serve(rmcp::transport::stdio()).await {
        Ok(running) => running,
        Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(error) => {
            return Err(ApiError::internal(format!(
                "MCP server failed to initialize: {error}"
            )))
        }
    };
    match running.waiting().await {
        Ok(rmcp::service::QuitReason::JoinError(error)) => Err(ApiError::internal(format!(
            "MCP server task failed: {error}"
        ))),
        Ok(_) => Ok(()),
        Err(error) => Err(ApiError::internal(format!(
            "MCP server task failed: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::catalog::CapabilityId;
    use serde_json::json;

    #[test]
    fn tool_list_is_deterministic_and_read_only_filters() {
        let server = NodMcpServer::new("/tmp/flake", false);
        let tools: Vec<Tool> = enabled_specs(&server.features)
            .into_iter()
            .filter(|entry| entry.mcp_exposed)
            .map(tool_for)
            .collect();
        assert_eq!(tools.len(), 67);
        assert!(!tools.iter().any(|tool| tool.name == "capabilities_list"));
        let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        let expected: Vec<String> = enabled_specs(&server.features)
            .into_iter()
            .filter(|entry| entry.mcp_exposed)
            .map(|entry| entry.id.as_str().to_string())
            .collect();
        assert_eq!(names, expected);
        assert_eq!(names, names.clone());

        let enabled_server = NodMcpServer::new("/tmp/flake", false)
            .with_features(crate::application::config_layer::FeatureSet::with_config_layer());
        let enabled_tools: Vec<Tool> = enabled_specs(&enabled_server.features)
            .into_iter()
            .filter(|entry| entry.mcp_exposed)
            .map(tool_for)
            .collect();
        assert_eq!(enabled_tools.len(), 69);
        assert!(enabled_tools.iter().any(|tool| tool.name == "config_check"));
        assert!(enabled_tools
            .iter()
            .any(|tool| tool.name == "config_explain"));
        let enabled_read_only: Vec<Tool> = enabled_specs(&enabled_server.features)
            .into_iter()
            .filter(|entry| entry.mcp_exposed && entry.effect == Effect::ReadOnly)
            .map(tool_for)
            .collect();
        assert_eq!(enabled_read_only.len(), 37);

        let read_only = NodMcpServer::new("/tmp/flake", true);
        let read_only_tools: Vec<Tool> = enabled_specs(&read_only.features)
            .into_iter()
            .filter(|entry| entry.mcp_exposed && entry.effect == Effect::ReadOnly)
            .map(tool_for)
            .collect();
        assert_eq!(read_only_tools.len(), 35);
        assert!(!read_only_tools
            .iter()
            .any(|tool| tool.name == "daemon_trigger"));
        assert!(read_only_tools
            .iter()
            .any(|tool| tool.name == "daemon_status"));
        assert!(read_only_tools
            .iter()
            .any(|tool| tool.name == "daemon_ownership"));
        assert!(read_only_tools
            .iter()
            .any(|tool| tool.name == "daemon_metrics"));
        let _ = (server, read_only);
    }

    #[test]
    fn tool_annotations_and_schemas_match_the_catalog() {
        let tool = tool_for(spec(CapabilityId::DeployApply));
        assert_eq!(tool.name, "deploy_apply");
        assert_eq!(tool.title.as_deref(), Some("Deploy fleet"));
        let annotations = tool.annotations.as_ref().unwrap();
        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.destructive_hint, Some(true));
        assert_eq!(annotations.idempotent_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
        assert_eq!(annotations.title.as_deref(), Some("Deploy fleet"));
        let input = Value::Object((*tool.input_schema).clone());
        let output = Value::Object((**tool.output_schema.as_ref().unwrap()).clone());
        assert_eq!(
            input["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(
            output["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(
            input,
            spec(CapabilityId::DeployApply).descriptor().input_schema
        );
        assert_eq!(
            output,
            spec(CapabilityId::DeployApply).descriptor().output_schema
        );

        let ownership = tool_for(spec(CapabilityId::DaemonOwnership));
        assert_eq!(ownership.name, "daemon_ownership");
        let annotations = ownership.annotations.as_ref().unwrap();
        assert_eq!(annotations.read_only_hint, Some(true));
        assert_eq!(annotations.destructive_hint, Some(false));
        assert_eq!(annotations.idempotent_hint, Some(true));
        assert_eq!(annotations.open_world_hint, Some(true));
    }

    #[test]
    fn tool_result_carries_structured_and_pretty_text_envelope() {
        let envelope =
            serde_json::to_value(Envelope::success("audit_list", json!({ "entries": [] })))
                .unwrap();
        let result = tool_result(envelope.clone(), false);
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content, Some(envelope.clone()));
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(text.contains('\n'));
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, envelope);

        let error_envelope = serde_json::to_value(Envelope::<Value>::error(
            "daemon_trigger",
            ApiError::read_only("read only"),
        ))
        .unwrap();
        let result = tool_result(error_envelope.clone(), true);
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.structured_content, Some(error_envelope));
        assert_eq!(
            result.structured_content.unwrap()["error"]["code"],
            "mcp.read_only"
        );
    }

    #[tokio::test]
    async fn read_only_call_is_rejected_before_any_operation() {
        let server = NodMcpServer::new("/nonexistent/flake", true);
        let result = server.invoke(CapabilityId::DaemonTrigger, json!({})).await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["ok"], false);
        assert_eq!(structured["operation"], "daemon_trigger");
        assert_eq!(structured["error"]["kind"], "refused");
        assert_eq!(structured["error"]["code"], "mcp.read_only");
        assert_eq!(structured["error"]["retryable"], false);
    }

    #[test]
    fn resources_include_guide_and_capabilities() {
        let resources = resource_list();
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].uri, "nod://guide");
        assert_eq!(resources[0].mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(resources[1].uri, "nod://capabilities");
        assert_eq!(resources[1].mime_type.as_deref(), Some("application/json"));
        assert!(AGENT_GUIDE.contains("## Discovery"));
        assert!(AGENT_GUIDE.contains("## MCP server"));
    }

    #[test]
    fn server_info_advertises_tools_resources_and_instructions() {
        let server = NodMcpServer::new("/tmp/flake", false);
        let info = server.get_info();
        assert!(info.capabilities.tools.is_some());
        assert!(info.capabilities.resources.is_some());
        assert!(info
            .capabilities
            .resources
            .as_ref()
            .unwrap()
            .subscribe
            .is_none());
        assert!(info.capabilities.prompts.is_none());
        assert_eq!(info.server_info.name, "nod");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        assert!(info
            .instructions
            .as_deref()
            .is_some_and(|text| text.contains("nod://guide")));
    }

    #[tokio::test]
    async fn mcp_context_reloads_policy_per_tool_call_and_fails_closed() {
        use crate::application::governance::evaluate_policy;
        use crate::domain::governance::PolicySet;
        use crate::infrastructure::config::policy::FilePolicyLoader;

        let dir = tempfile::tempdir().unwrap();
        let flake = dir.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let state_dir = dir.path().join("state");
        let system_path = dir.path().join("system-policy.toml");
        std::fs::write(
            &system_path,
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"allow\"\nactors = [\"*\"]\ncapabilities = [\"sync_apply\"]\neffect = \"allow\"\n",
        )
        .unwrap();
        let loader = FilePolicyLoader::with_system_path(None, &flake, &system_path);
        let governance = wiring::Governance {
            actor: crate::domain::actor::Actor::default(),
            policy: None,
            approvals: None,
            audit_store: None,
            state_dir: state_dir.clone(),
            policy_loader: Some(Arc::new(loader)),
            shutdown_handles: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let server = NodMcpServer::new(&flake, false).with_governance(governance);
        let actor = crate::domain::actor::Actor::default();

        let ctx = server
            .build_context(CapabilityId::SyncApply, &json!({}), None)
            .await
            .unwrap();
        let policy: Arc<PolicySet> = ctx.policy().expect("reloaded policy");
        assert!(evaluate_policy(
            &actor,
            Some(policy.as_ref()),
            "sync_apply",
            &[],
            crate::domain::time::now()
        )
        .is_ok());

        // Invalid policy fails closed before the operation runs.
        std::fs::write(&system_path, "version = 99\n").unwrap();
        let error = match server
            .build_context(CapabilityId::SyncApply, &json!({}), None)
            .await
        {
            Ok(_) => panic!("invalid policy must fail closed"),
            Err(error) => error,
        };
        assert!(error.body.message.contains("policy"), "{:?}", error.body);

        // A valid change applies on the next tool call without restart.
        std::fs::write(
            &system_path,
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"deny\"\nactors = [\"*\"]\ncapabilities = [\"sync_apply\"]\neffect = \"deny\"\n",
        )
        .unwrap();
        let ctx = server
            .build_context(CapabilityId::SyncApply, &json!({}), None)
            .await
            .unwrap();
        let policy: Arc<PolicySet> = ctx.policy().expect("reloaded policy");
        assert!(evaluate_policy(
            &actor,
            Some(policy.as_ref()),
            "sync_apply",
            &[],
            crate::domain::time::now()
        )
        .is_err());
    }

    #[tokio::test]
    async fn mcp_context_uses_governance_state_dir_and_ignores_args() {
        let dir = tempfile::tempdir().unwrap();
        let flake = dir.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let shared = dir.path().join("shared-state");
        let governance = wiring::Governance {
            actor: crate::domain::actor::Actor::default(),
            policy: None,
            approvals: None,
            audit_store: None,
            state_dir: shared.clone(),
            policy_loader: None,
            shutdown_handles: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let server = NodMcpServer::new(&flake, false).with_governance(governance);
        let ctx = server
            .build_context(
                CapabilityId::SyncApply,
                &json!({ "scope": { "all": true }, "state_dir": "/tmp/evil" }),
                None,
            )
            .await
            .unwrap();
        assert_eq!(ctx.state_dir(), shared.as_path());
        assert_eq!(ctx.integration_state_dir(), shared.as_path());
        assert_eq!(ctx.sync_defaults().state_dir, shared);
    }
}
