# nod — Capability-Based Zero-Trust Access Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-047](../adr/047-machine-interface-contract.md),
> [ADR-048](../adr/048-daemon-runtime-and-control-protocol.md),
> [ADR-049](../adr/049-mcp-adapter.md),
> [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md),
> [ADR-058](../adr/058-per-agent-credentials-and-actor-binding.md),
> [ADR-059](../adr/059-system-policy-composition-and-reload.md),
> [ADR-060](../adr/060-daemon-mediated-approvals-and-state-layout.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-062](../adr/062-cli-policy-coverage-and-mcp-surface.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-067](../adr/067-ssh-free-execution-capability-routing-and-target-lock.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [exec command](exec-command.spec.md),
> [SSH-free execution and routing](ssh-free-execution-and-routing.spec.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [Iroh transport](iroh-transport-and-network.spec.md),
> [governance policy](governance-policy.spec.md),
> [approvals and state layout](approvals-and-state-layout.spec.md),
> [agent credentials and auth](agent-credentials-and-auth.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [agent operations](agent-operations.spec.md),
> [attested secrets and workload identity](attested-secrets-workload-identity.spec.md),
> [hardware/node attestation](hardware-node-attestation.spec.md),
> [trust domains and delegation](trust-domains-and-delegation.spec.md),
> [fleet static analysis](fleet-static-analysis.spec.md).

## Context and motivation

Operators, agents and services need controlled access to admin/service
protocols on managed nodes (for example a local HTTP admin endpoint, metrics
service, database admin socket or an internal API) over `nod`'s existing
transport. Today `nod` deliberately offers no remote shell/PTY/SSH and no
arbitrary TCP forwarding: `nod exec` is an argv-only, policy/approval-gated
capability that is not MCP-exposed, and all remote behavior uses the node
protocol over Iroh with no new inbound listener. That is the right security
default, but it leaves a gap:

- there is no **capability-based ephemeral access** to declared service
  protocol endpoints, bound to an actor/workload identity, policy, approval/
  MFA assertion and expiry/revocation;
- operators cannot reach a node-local admin/service endpoint without opening
  broad network access, SSH or ad-hoc port forwarding outside audit/policy;
- agents/services have no scoped, revocable, auditable session grant for a
  declared service (and should not get shell/PTY access);
- there is no local forwarding mechanism that stays on loopback without
  creating a new inbound listener on nodes, and no session audit/recording
  rules with secret redaction limits.

The proposed direction is **capability-based zero-trust access**: ephemeral,
policy/approval/lease-gated streams to declared service protocols over the
existing Iroh/node-protocol session, with identity/workload binding, open
service/protocol descriptors, approvals/MFA integration, expiration/revocation,
bounded audit and conservative recording limits. It is explicitly **not** a
shell, PTY, SSH or VPN.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Node protocol, identity and Iroh** (ADR-064/065,
  [node-protocol-identity-and-trust.spec.md](node-protocol-identity-and-trust.spec.md),
  [iroh-transport-and-network.spec.md](iroh-transport-and-network.spec.md))
  remain the only remote transport/identity/handshake/framing. Access streams
  are an optional feature-negotiated server-side handler multiplexed on the
  existing Iroh endpoint; no new inbound listener/port, no SSH, no public
  discovery/DHT.
- **Capability model and catalog** (ADR-063, ADR-047/062,
  [capability-model-and-open-taxonomies.spec.md](capability-model-and-open-taxonomies.spec.md),
  [cli-policy-and-mcp-surface.spec.md](cli-policy-and-mcp-surface.spec.md)):
  access is a capability family with open service/protocol descriptors and
  cataloged lifecycle/status operations; policy/approval/audit classification
  uses existing catalog metadata, not a second tool list or ad-hoc grants.
- **Policy, agent credentials and approvals** (ADR-051/058/059/060/061,
  [governance-policy.spec.md](governance-policy.spec.md),
  [agent-credentials-and-auth.spec.md](agent-credentials-and-auth.spec.md),
  [approvals-and-state-layout.spec.md](approvals-and-state-layout.spec.md)):
  effective abilities remain configured ∩ runtime preconditions ∩ local/
  domain policy; `agent:` actors, single-use approvals, plan binding, platform
  approval assertions and signed audit are the enforcement path. Access adds
  ephemeral session scope/binding, not a parallel policy engine or credential
  store.
- **`nod exec`/execution boundary** (ADR-067,
  [exec-command.spec.md](exec-command.spec.md),
  [ssh-free-execution-and-routing.spec.md](ssh-free-execution-and-routing.spec.md)):
  `nod exec` stays argv-only, no PTY, disabled by default, policy/approval
  gated, audited and not MCP-exposed. This direction adds no shell/PTY/stream
  exec type; any future command execution remains that separate capability,
  never a tunneled shell.
- **Workload identity and attested secrets** (proposed) provide optional
  workload/service principal binding and short-lived credential leases; access
  sessions bind to that identity/domain and never carry secret values in
  metadata/audit.
- **Hardware/node attestation and trust domains** (proposed) can strengthen
  target/worker trust and scope grants/policies/keys per domain; access does
  not reimplement attestation or tenancy.
- **Approval/MFA adapters** (as in attested secrets): step-up MFA/IdP happens
  externally and arrives as a signed approval assertion descriptor verified
  through an adapter; no OIDC/SSO/MFA server in core.
- **Audit/observability/state layout** (ADR-061, ADR-060): sessions emit
  bounded signed audit metadata (and optional encrypted bounded recordings if
  explicitly enabled through an adapter) using existing state conventions and
  events/metrics; no secrets in logs.

Existing limits preserved: no SSH, no remote shell/PTY, no MCP shell/exec/
SSH/repl tools, no new inbound transport listener, no public DHT/discovery, no
OIDC/IdP/billing/SaaS in core, no secrets in argv/logs/state/audit/events, one
current schema with typed versioning, and no claim of protecting a compromised
target/service from authorized actions.

## Goals and non-goals

### Goals

1. Define **declared service descriptors** (open validated `service_protocol_id`
   + target endpoint binding) for node-local admin/service protocols that may
   be accessed—no arbitrary host/port requested by clients and no dynamic
   proxy/VPN behavior.
2. Provide **ephemeral, capability-based session grants** issued only after
   identity/workload authentication, domain/local policy, optional single-use
   approval/MFA assertion, target binding and explicit expiry; grants are
   scoped to one service descriptor with duration/bytes/concurrency limits and
   revocable.
3. Carry streams over the **existing node protocol/Iroh session** with optional
   negotiated feature, mutual identity, replay protection and bounded flow
   control; nodes open **no new inbound listener** and expose no shell/PTY.
4. Offer **local forwarding over loopback only** on the client side for
   user-initiated sessions: an ephemeral loopback listener bound to
   `127.0.0.1`/`::1` that forwards a declared service stream and closes on
   session end/timeout/cancel—never bound to non-loopback interfaces, never
   configured as a persistent proxy or SSH replacement.
5. Bind sessions to **actor crystal identity and optional workload/service
   identity** (agent credential/actor chain, node identity, workload identity/
   attestation/domain) and enforce `effective abilities = config ∩ policy ∩
   grant` with least authority and fail-closed typed denials.
6. Provide **session audit and conservative recording**: mandatory bounded
   signed audit metadata (actor chain, target/service/lease/approval ids,
   bytes/duration/outcome) with no secrets; optional content recording only
   under explicit policy/adapter with strict redaction/bounds/encryption and
   documented impossibility of reliably redacting opaque application secrets.
7. Define **expiration, revocation, disconnect and failure semantics** honestly:
   hard expiry, revocation checked at session start and bounded live checks,
   no offline grace, in-flight data cannot be recalled, bounded cleanup.
8. Integrate **approval/MFA assertions and policy** through existing
   approvals/adapters, with explicit threat model and threat mitigations.

### Non-goals and limits

- Not SSH, a shell, a PTY, remote terminal, interactive login, file transfer
  service, VPN, general TCP/UDP proxy, SOCKS proxy or service mesh. No session
  type for arbitrary command execution; `nod exec` boundaries remain unchanged
  and no shell/exec/PTY is exposed via MCP.
- No arbitrary target forwarding: connectors only connect to configured/
  declared node-local service endpoints; request-supplied target addresses are
  rejected. No proxy chaining/lateral forwarding through a node.
- No new inbound listener/port on nodes; only the existing Iroh endpoint
  accepts connections. Client-side loopback forwarding is strictly local,
  ephemeral and opt-in; no persistent daemon proxy or public bind.
- No OIDC/SSO/MFA server, identity provider, credential vault or policy-signing
  service in core; external IdP/MFA/approval adapters verify signed assertions.
- Not a replacement for service-level authentication/authorization/TLS:
  defense in depth; access control cannot make an insecure service safe, and
  opaque byte streams cannot be semantically redacted/protected by nod beyond
  transport encryption/authentication and policy limits.
- No guarantee to stop authorized data exfiltration, recall bytes already sent,
  detect malicious but authorized content, or prevent a compromised node/daemon
  from bypassing its own local policy; no attestation guarantee without a
  configured adapter/policy.
- No unbounded sessions/recordings/buffers/rate; no global multi-writer access
  state/consensus; no availability guarantee if target service is down.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G7 (secret handling), G12 (verify before effect) and G6 (least
authority/policy/approvals/audit) are central.

### Domain model and ports

Pure domain types (working names):

- **`AccessServiceDescriptor`** — open validated descriptor: `service_id`,
  descriptor schema/version, human label/description key, `protocol_descriptor_
  id`/version (open validated id, e.g. opaque stream/HTTP/other registered
  protocol adapter), exact target binding descriptor (node-local loopback
  host:port or Unix socket/declared service endpoint config identifier—not
  client-supplied), protocol-specific policy parameter schema/optional
  validation hooks, whether content recording is permitted, health/readiness
  precondition ref, limits (max duration/bytes/concurrency), required
  capabilities/approval class, classification/sensitivity label. No vendor
  service names in domain; service adapters/descriptors configured by node
  admin.
- **`AccessLease/Grant`** — signed canonical token issued by target node
  authority/policy: `lease_id`, actor identity (user/agent credential id/
  actor chain), optional workload identity/attestation/domain binding, target
  node id, service descriptor id/digest, protocol constraints/scope (for
  example allowed methods/paths if protocol adapter supports), issued_at/
  expires_at (short hard TTL), nonce/session binding, limits (max duration/
  bytes/concurrency), policy decision ref, optional approval id/MFA assertion
  digest, single-use or bounded-reuse indicator, signer key id/signature,
  revocation status reference. No secret values.
- **`AccessRequest`** — validated client request: service id, requested
  duration/limits within policy cap, optional protocol parameters, actor
  credential proof, optional workload identity proof, nonce/correlation,
  desired local forward mode (`none|loopback`). No arbitrary target address/
  command/shell/PTY.
- **`AccessSessionDescriptor/State`** — session id, lease id/digest, actor/
  workload identity refs, target service, resolved endpoint connector id,
  lifecycle (`requested|authorizing|awaiting_approval|active|draining|
  terminated|failed|revoked`), byte/connection counters, start/expiry/end,
  termination reason, audit/recording refs; bounded.
- **`ProtocolDescriptor`** — open validated protocol id/version, bounded
  parameter schema, optional request validation adapter capability (for
  example HTTP method/path allowlist enforcement); core baseline supports
  opaque bounded stream; protocol-aware adapters can enforce more but must
  declare limits. No vendor protocol SDK in domain.
- **`AccessPolicy`** — enabled services/descriptors, allowed actors/agent
  credentials/workloads/domains, approval/MFA requirements per service/risk,
  recording mode (`none|metadata|content` where content requires adapter/policy),
  lease TTL/limits, live revocation check interval, local forward allowance,
  audit/export settings. Combines with existing policy conjunction.
- **`RecordingDescriptor`** — open validated recording adapter descriptor:
  encrypted/private storage/streaming, bounded size/retention, redaction
  profile key/claims (best-effort declared), no secrets in metadata. Default
  metadata-only (no content recording).

Ports (adapters outside domain):

- `AccessServiceRegistryPort` — load/validate configured service descriptors
  and resolve node-local endpoint binding; duplicate ids/invalid descriptors
  fail typed.
- `TargetConnectorPort` — connect to the configured service endpoint
  (loopback/unix/etc.) with bounded connect/IO/timeouts; adapters refuse
  non-declared/dynamic targets and apply protocol validation if configured.
  Runs on target node under adapter privilege; no shell.
- `AccessAuthorizerPort` — evaluate effective policy/identity/domain/
  workload/lease/approvals/MFA assertions/revocation into a signed lease or
  typed denial; reuses existing policy/approval/audit ports.
- `AccessSessionPort` — manage session lifecycle/limits/byte accounting/
  cancellation/expiry/revocation check on target and client.
- `LocalForwarderPort` — client-side ephemeral loopback-only listener
  lifecycle (bind 127.0.0.1/::1 ephemeral port, accept bounded local
  connections, map to session stream, close on end/cancel/timeout); adapter
  implementation must enforce loopback-only bind and no persistence.
- `AccessRecordingPort` (optional) — bounded encrypted recording sink with
  declared redaction profile; no core file sink with unbounded content.
- Existing identity/trust, workload identity/attestation, policy/approvals/
  MFA assertion verifier, audit, observability, state layout ports; node
  protocol server/client handler ports.

Adapters: node-protocol access session feature over existing Iroh endpoint;
local service connectors (loopback TCP/Unix socket descriptor adapters);
optional protocol-aware validators (HTTP method/path allowlist adapter, etc.)
non-core; client CLI loopback forwarder; optional recording sink; test
adapters (in-memory service/connector/session) for conformance; external
MFA/approval assertion verifier adapters.

### Open descriptors and protocol contracts

- **Service/protocol descriptors are open validated data**: ids, versions,
  target bindings, parameter schemas, limits and required approval/MFA classes
  are declared in config/descriptors, structurally validated with unknown
  fields rejected and secret-like keys refused. Core never hardcodes SSH,
  cloud admin APIs or a specific proxy/service mesh. Services are explicit
  allowlist entries; absent/unknown service fails typed.
- **Node protocol extension**: optional feature (working name `access-v1`)
  negotiated alongside existing features; bounded canonical JSON control
  messages for request/lease/challenge/approval-pending/open/accept/close/
  error and bounded stream frames. Streams ride on the existing Iroh
  connection as independent bounded bidirectional streams (no new listener/
  transport); mutual authenticated identity from handshake, signed lease
  binding, nonce/expiry/replay guards, tenant/trust-domain binding, per-peer/
  session rate/byte/concurrency limits and backpressure. Mixed peers omit the
  feature and requests fail typed; no fallback to shell/exec or implicit
  plaintext listener.
- **No request-supplied destinations**: target connector resolves only the
  configured service descriptor endpoint; client sends service id + optional
  protocol parameters validated by descriptor—never host/port/path outside
  declared constraints. This prevents use as an open proxy/SSRF pivot.
- **Protocol adapters**: baseline stream mode forwards bytes within limits
  (opaque); optional protocol-aware adapters can validate requests (for
  example HTTP method/path/header allowlists) before connecting/forwarding
  and emit typed denials. Adapters declare exact semantic guarantees; without
  one, policy only authorizes the connection to the declared service and does
  not claim request-level filtering.
- **Local forward contract**: user explicitly starts `nod access ...` (CLI
  helper) binding only loopback ephemeral port; no config/daemon persistent
  forward; listener closes on session end/cancel/expiry/CLI exit; logs print
  local address + service id, never secret tokens. The target connection uses
  the established node-protocol session; local listener is not an inbound
  node-protocol transport and never bound broadly.
- **Leases/approvals**: lease signed by target node/authority identity (or
  approved delegation) covering service digest, actor/workload, limits/expiry;
  approval/MFA assertion descriptors verified by adapters (no OIDC/MFA
  protocol in core). Single-use short leases default; renewal requires fresh
  policy check/attestation and is bounded. Expiration/revocation semantics
  encoded and verified before stream open plus periodic/bounded live check;
  unavailable revocation source follows policy (fail closed for new sessions/
  configured checks; in-flight bytes cannot be recalled—honest limit).

### State, consistency and idempotency

- **Ephemeral lease/session state**: pending leases/sessions bounded in private/
  shared state per layout with short TTL, atomic writes, signed lease
  integrity; expired/terminated sessions pruned; no long-term access
  credentials stored. Client credentials/private keys remain in existing
  identity/credential stores (private 0600), never duplicated in access
  state.
- **Idempotency/replay**: request/lease/session ids + nonces + expiry; repeated
  request with same idempotency key returns existing pending/active/denied
  result or conflict typed; replayed lease/nonce rejected; session open is
  single-use per grant unless descriptor allows bounded reuse (then bounded
  nonce window/counters). Close/cancel is idempotent; duplicate close returns
  terminated state.
- **No shared mutable multi-writer access state/consensus**: authorization
  decisions are local/target-authoritative or delegated with signed leases;
  no CRDT/global session table. Multiple coordinators/domains use explicit
  delegation/grants (trust domains direction); conflicts fail closed typed.
- **Recording/audit spooling**: mandatory bounded metadata audit; optional
  recording writes bounded encrypted chunks via adapter with retention/TTL and
  disk preflight; if recording storage fails policy decides fail-closed for
  new sessions vs reject start—never silently drop a required recording.
  Metadata-only default. Audit entries signed through existing audit; offline
  buffering/forwarding follows existing audit outbox semantics.
- **Limits and backpressure**: max streams/session/peer, buffer sizes, bytes/
  duration/concurrency, idle/connect timeouts, per-actor rate limits; exceeding
  limits terminates/denies typed with cleanup, no queue blow-up. Cancellation
  closes stream and connector within bounded time; no half-open leaked sockets
  beyond bounded cleanup.
- **Restart behavior**: sessions are ephemeral across target daemon restart
  (no silent resume of authenticated streams); active streams terminate with
  typed reason, leases can be re-requested per policy. Pending state pruned;
  stale leases rejected.

### Trust, security, policy, approvals and audit

- **Explicit threat model**:
  - stolen/forged operator or agent credential; replay of lease/request/nonce;
    compromised client host; malicious agent driving authorized access;
    confused deputy where a node is tricked into connecting to unintended
    endpoints (SSRF/lateral movement); compromised target service/daemon;
    compromised or weak MFA/IdP adapter asserting false approval; stolen
    recording/audit data; exfiltration through an authorized service; resource
    exhaustion/DoS via many streams; cross-domain/tenant access; policy
    misconfiguration; clock/time manipulation for expiry; target service
    poisoning responses.
  - Mitigations: Ed25519 node identity/mutual session auth from existing
    protocol, short-lived signed leases scoped to one declared service/actor/
    domain, nonce/expiry/replay guards, no request-supplied targets/declared
    endpoint-only connectors (SSRF prevention), policy intersection +
    approvals/MFA assertion verification, least-privilege workload identity/
    attestation where required, loopback-only client bind/no new listener,
    TLS/transport encryption from Iroh, bounded streams/rate limits, metadata
    audit with secret-free logging, optional encrypted bounded recording,
    revocation/expiry, fail-closed on missing/untrusted checks, and tenant/
    domain isolation. Residual risks stated: authorized data exfiltration,
    compromised endpoint, opaque protocol content not semantically filtered,
    revocation latency/in-flight bytes, recording redaction limits, clock trust.
- **Approvals/MFA**: high-risk services or policy rules require a single-use
  daemon approval and/or signed MFA/step-up assertion from an external adapter;
  approval binds actor, service descriptor, target node, limits, expiry and
  is consumed once; MFA assertion digest referenced (never assertion secrets);
  failure/expiry denies typed and is audited. No implicit break-glass; override
  only explicit approval-gated policy + audit.
- **Identity/workload binding**: actor identity and optional workload identity/
  attestation claims are bound into the lease/session; closure/generation
  changes or identity revocation invalidate new sessions (and configured live
  checks); cross-domain requires explicit trusted delegation. No anonymous
  sessions; node identity alone is not operator authorization.
- **Audit/recording**: mandatory signed audit metadata for request/approval/
  lease/start/deny/terminate/revoke/failure with actor chain, correlation,
  service/lease/approval ids, target node, counters, termination reason; never
  secrets/URL credentials/headers/payloads. Content recording default off;
  when policy enables it, use an explicit bounded encrypted recording adapter
  with declared best-effort redaction (for example configured header/field
  patterns)—honestly cannot guarantee redaction of arbitrary opaque protocol
  secrets, so recommend metadata-only or protocol-aware adapters; recordings
  have TTL/bounds/access policy/audit, stored private/encrypted, never in
  shared state/logs.
- **Service auth defense in depth**: target services should still
  authenticate/authorize the connection; policy can require workload
  identity/attestation or service-level auth assertions where adapters
  support. Nod access is not a substitute for service security.

### CLI, catalog, MCP and schemas

- Working catalog/CLI operations: read-only `access_services` (list validated
  descriptors/limits), `access_status`/`access_sessions` (bounded metadata),
  `access_leases` show; mutating `access_request` (lease creation/approval
  workflow) and `access_revoke` policy/approval/audit classified in
  `application/catalog.rs` (single source). The actual streaming forward is a
  CLI-only leaf/helper (`nod access connect <service> --local-forward` working
  name) classified read-only? It creates a session and forwards—must be
  explicitly classified/policy-evaluated as access capability, audited; not
  exposed through MCP (no data streams/tools). Catalog may expose lifecycle/
  status/revoke to MCP as metadata only, never generic connect/tunnel/shell.
- `nod exec` remains separate argv-only capability; no new exec/shell/PTY
  CLI. Local forward prints loopback address/instructions only; no secret
  token/header printed by default; supports cancellation/Ctrl-C closing
  session/listener. JSON schemas committed/regenerated via
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
- Standard envelopes/exit codes for metadata operations; streaming errors map
  to typed codes. CLI policy classification covers the local forward leaf;
  policy cannot be bypassed by invoking CLI directly.

### NixOS module and configuration

- Strict, off-by-default `[access]` (working name) node config and matching
  module options configure enablement, service descriptors (with exact target
  bindings and protocol/limits), allowed actors/domains/agent credentials,
  approval/MFA requirements, lease TTL/limits, revocation check policy,
  recording mode/adapter and audit settings. Reuses existing identity/policy/
  approval/transport/state config; no vendor service options and no inbound
  listener settings (existing Iroh endpoint only).
- Unknown fields, invalid/duplicate service descriptors, non-local/unsafe
  target bindings (if policy restricts), escaping paths, contradictory
  recording/secret settings and unbounded limits fail config/module evaluation
  typed. Service endpoints are configured by node admin; descriptors cannot
  be supplied by untrusted clients.
- Rollout compatibility: access feature requires nodes advertising `access-v1`
  and matching descriptors/schema; enabling/disabling is explicit config.
  Old nodes fail typed on access requests with no fallback to exec/SSH; state/
  lease schema changes reject old leases typed.

### Observability and errors

- Stable typed `access.*` errors (for example `access.disabled`,
  `access.service_unknown`, `access.policy_denied`,
  `access.approval_required`, `access.approval_invalid`,
  `access.mfa_required`, `access.lease_expired`, `access.lease_revoked`,
  `access.identity_mismatch`, `access.target_unavailable`,
  `access.protocol_denied`, `access.limit`, `access.timeout`,
  `access.recording_failed`, `access.version_mismatch`) mapped into existing
  `NodError`/protocol error contract with bounded, secret-free details.
- Events for grant requested/approved/denied/expired/revoked, session started/
  terminated/failed, protocol check deny and recording start/stop/failure;
  metrics for active sessions/bytes by service descriptor (bounded labels, no
  actor/target paths), denials, lease age, limit terminations and recording
  failures; no payloads/secrets/credential strings. Conditions/progress for
  pending approval; cancellation/cleanup bounded.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Service descriptors, leases, policy/approval model and threat tests

- Implement pure domain types/descriptors for services/protocols, requests,
  leases, sessions, policies, recording descriptors and decisions, canonical
  signing/verification, policy intersection/effective abilities, expiry/
  revocation/replay state models with fake ports and in-memory connector.
- Proof: unit tests for descriptor/target validation (no request-supplied
  destinations), unknown/secret-like key refusal, lease signing/tamper/scope/
  expiry/nonce replay, policy conjunction/least authority, approval/MFA
  assertion binding, identity/workload/domain binding, recording policy rules;
  property/fuzz tests for canonical lease/message encoding; explicit negative
  tests that shell/PTY/target fields/unknown protocol kinds are rejected.
- Acceptance: same inputs yield deterministic lease/request semantics; any
  scope/identity/expiry/replay violation fails typed; no shell/PTY/arbitrary
  target model exists; no secret values in model/logs.

### Slice 2 — Node-protocol access streams, target connector and local loopback
forward

- Add optional negotiated `access-v1` feature mounted on the existing node
  protocol/Iroh endpoint (no new listener), implement target-side service
  registry/connector for configured loopback/Unix endpoints with bounds,
  client session lifecycle and CLI-only local loopback forwarder; basic
  policy/approval requirement and metadata audit; no content recording yet.
- Proof: in-process/Iroh transport fixtures proving stream multiplexing,
  mutual auth, lease/challenge binding, resource limits/backpressure/cancel/
  timeout, connector rejects undeclared/dynamic targets, loopback-only bind
  (no 0.0.0.0/::), listener closes on exit/end, no new listener in node
  transport tests, policy denial/approval-required/audit tests; mixed-peer
  typed refusal; no PTY/shell protocol message tests.
- Acceptance: declared local service reachable through explicit ephemeral
  approved loopback forward; undeclared target/denied actor/no lease cannot
  connect; no inbound port open; local forward never binds non-loopback; audit
  metadata recorded without secrets.

### Slice 3 — Approvals/MFA assertions, revocation/expiry, workloads/domains,
recording limits

- Integrate existing single-use approvals and signed MFA/step-up assertion
  verifier adapter; implement revocation/expiry live checks and disconnect
  semantics, workload identity/attestation and trust-domain bindings (reuse
  proposals), protocol-aware validator adapter contract (e.g. HTTP method/
  path allowlist conformance fixture), optional bounded encrypted recording
  adapter with redaction profile/limits, and state/cleanup/idempotency.
- Proof: approval consume-once/expired/wrong-binding tests; MFA adapter
  fixture acceptance/rejection; revocation at start/live/in-flight behavior;
  workload identity/domain mismatch denial; protocol validator allow/deny
  semantics; recording bounds/encryption-at-rest/retention/redaction-profile
  fixture + explicit opaque-secret limitation test; crash/restart terminates
  sessions typed; failure injection for connector/recording/audit failures.
- Acceptance: high-risk service requires approval/MFA as configured and fails
  closed; revoked/expired leases cannot open/new streams and live checks act
  per policy; recording is opt-in bounded/encrypted/redacted best-effort with
  documented limits; no secrets leak in metadata/recording diagnostics.

### Slice 4 — Protocol adapters, auditing proof and end-to-end VM/security tests

- Complete open protocol/service adapter registration/conformance, audit/event/
  metrics/errors, CLI/MCP metadata-only surface and schema snapshots, NixOS
  config rendering tests, VM/integration proof with a real local test service
  (pass/deny/approval/revoke/expiry/limits/loopback-only/no-new-listener),
  threat-model/failure-injection matrix, docs/verification-matrix limits.
- Proof: VM test with target node running declared local test service and
  client using loopback forward; verify approved session works, unapproved/
  revoked/expired/undeclared target denied, no non-loopback binding, no new
  inbound listening socket besides existing endpoint/opt-in cache, audit chain
  verifies, metadata no-secret scan; failure injection (credential replay,
  malformed frames, oversized streams, connector refusal, recording storage
  failure, daemon restart); protocol adapter conformance.
- Acceptance: all documented threat/limit statements verified and recorded;
  default off; no SSH/shell/PTY/VPN/new listener; schema/CLI/MCP/NixOS docs
  updated; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Scope: service access vs shell/proxy | Only declared node-local admin/service protocol streams; no shell/PTY/SSH/VPN/arbitrary TCP proxy; `nod exec` remains separate argv-only/no-PTY/MCP boundary. |
| Client listener behavior | Loopback-only ephemeral local forward started explicitly by CLI, closed on exit/session end; no persistent daemon forward/proxy and no new node inbound listener; nodes only use existing Iroh endpoint. |
| Service descriptors and targets | Explicit admin-configured service allowlist descriptors binding service id/protocol/exact endpoint/limits; clients never supply host/port/command; unknown/undeclared services fail typed; open protocol adapters non-core. |
| Default approval/MFA posture | Off by default; policy-driven approval for access, single-use approvals + optional MFA signed assertion for high-risk services; external IdP/MFA via adapters, no OIDC/MFA server in core. |
| Lease TTL and revocation | Short-lived signed leases (single-use default), hard expiry/no offline grace, revocation checked at start plus bounded live checks; in-flight bytes cannot be recalled and revocation propagation limits documented. |
| Recording and secret redaction | Metadata-only audit by default; content recording only explicit opt-in through bounded encrypted private adapter with declared best-effort redaction; document that opaque protocol secrets cannot be guaranteed redacted; never log secrets/tokens. |
| Identity/workload binding | Actor credentials + node identity always; optional workload identity/attestation and trust-domain scoping via existing proposals; identity/closure change invalidates new sessions per policy. |
| MCP/CLI surface | CLI-only local forward/connect leaf classified/audited; catalog/MCP metadata lifecycle/status/revoke only, never streaming/connect/shell tools; respects exec/MCP boundaries. |
| Residual risk/limits | Authorized exfiltration and compromised endpoint/service are out of scope; service-level auth/TLS still required; no availability guarantee; bounded sessions/rates/timeouts and honest threat-model docs. |
