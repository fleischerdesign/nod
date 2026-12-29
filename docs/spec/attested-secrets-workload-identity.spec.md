# nod — Attested Secrets and Workload Identity Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-018](../adr/018-pluggable-secrets-management.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md),
> [ADR-060](../adr/060-daemon-mediated-approvals-and-state-layout.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [pluggable secrets](pluggable-secrets-management.spec.md),
> [capability model](capability-model-and-open-taxonomies.spec.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [approvals and state layout](approvals-and-state-layout.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [integrations/provider v2](integrations-and-provider-protocol.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [generation checkpoints/DR](generation-checkpoints-disaster-recovery.spec.md).

## Context and motivation

`nod` currently treats secrets as **operator pre-flight and rekeying**
concerns: open `SecretBackendDescriptor` records (built-in `sops`/`agenix`
data descriptors, overrides from config/provider manifests) discover/check/
rekey files; integrations receive allowlisted credentials via `env_files`/
`env` with strict child-environment isolation. NixOS generations may still
materialize decrypted secret files in the Nix store or activation paths
depending on the backend, and services receive static credentials for their
whole lifetime.

What is missing is **runtime secret release as a capability bound to identity,
attestation and policy**:

- a workload on a node cannot request short-lived credentials bound to its
  node/workload identity, the attested closure/generation it is running and a
  policy decision;
- there are no leases, rotation/renewal/revocation semantics, expiry/
  offline behaviour or delivery-channel abstraction that keeps secret values
  out of argv, logs, state, audit and events;
- workloads have no portable identity beyond host-level node identity; a
  SPIFFE-like workload identity model can be built on existing `NodeId`/
  tenant/trust-domain and signed assertions without a vendor dependency;
- approval/MFA paths for high-risk secrets have no runtime request flow.

This direction proposes an **attested secret release and workload identity
layer** that extends the existing secret descriptors and node trust model. It
does not implement a vault, an identity provider or MFA logic in core; it
defines ports/descriptors and orchestration, with external backends and
attestation/identity systems integrated as adapters.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Secret backend descriptors/check/rekey**
  ([pluggable-secrets-management.spec.md](pluggable-secrets-management.spec.md),
  ADR-018, ADR-063) remain the open descriptor model for discovery, check and
  rekey (`sops`/`agenix` as data). New runtime release capability is an
  optional descriptor extension/adapter surface on the same backend ids; no
  closed vendor enum, no second backend registry, and existing check/rekey
  commands keep semantics.
- **Integration credential isolation** (ADR-088 §6, `env_files` allowlist,
  child env clearing, file preflight) remains the integration/provider path.
  Runtime secret delivery for application workloads can use similar
  descriptor/allowlist concepts but does not replace integration `env_files`
  or provider protocol.
- **Node identity/trust** (ADR-064/068, node protocol spec) provides NodeId,
  tenant/trust-domain, trust anchors, enrollment/rotation/revocation, signed
  requests and policy/approval assertions. Workload identity derives from
  these; no separate CA/IdP in core.
- **Policy, approvals and audit** (ADR-051/059/060/061, governance/approvals/
  audit specs) remain the authorization, single-use approval/assertion and
  signed audit path. Secret lease issuance adds policy/attestation checks and
  approval-assertion binding, not a parallel policy engine.
- **Store-path distribution/closures and generations/rollout** provide the
  verified closure digest, active generation/rollout revision and provenance
  binding for workload attestation; no duplicate generation tracking.
- **Provenance** ([supply-chain-provenance.spec.md](supply-chain-provenance.spec.md))
  can optionally strengthen what must be attested for a release (builder
  provenance/policy); secret release can work without provenance initially.
- **Recovery** ([generation-checkpoints-disaster-recovery.spec.md](generation-checkpoints-disaster-recovery.spec.md))
  stores secret *references* and restores through this runtime path; secret
  values are never part of checkpoints.
- **Roadmap boundary**: the roadmap lists a secret vault and hosted
  multi-tenant services as separate future control-plane services. Core here
  is a release/lease/attestation orchestrator with adapter ports, not a vault
  or identity/billing/OIDC/SSO product.

Existing limits preserved: no SaaS/tenant/billing/OIDC/SSO logic in core, no
public discovery/DHT, no SSH, no secrets in argv/logs/state/audit/events, one
current schema with typed versioning, and no claims about untested external
systems.

## Goals and non-goals

### Goals

1. Define **workload identity** bound to node identity/trust domain, workload
   descriptor (service/unit/launcher/closure/generation) and attested state,
   with signed, short-lived assertions and optional external identity
   interoperability adapters (no vendor dependency).
2. Provide a **secret release capability** that issues short-lived secret
   leases/credentials to an attested workload only after policy (and optional
   approval) authorization, with rotation, renewal, revocation and expiry
   semantics.
3. Keep secret **values** out of argv, config reports, logs, events, audit,
   metrics, state files (outside private lease metadata), plans, descriptors
   and MCP/CLI outputs; deliver them only through controlled delivery-channel
   adapters.
4. Extend the existing secret backend descriptor model with an optional
   runtime release adapter contract; external vault/KMS/secrets managers plug
   in through open adapters, never hardcoded in domain/application.
5. Support **approval/MFA paths** via existing single-use approvals and
   signed external approval assertions; no OIDC/MFA/IdP implementation in
   core.
6. Define honest **offline, expiry, revocation, restart and rotation**
   semantics, including fail-closed behaviour when the node/authority/backend
   or attestation is unavailable, and invalidation when a workload's
   closure/generation changes.
7. Provide observable lease/audit/events/metrics metadata and typed errors
   without any secret material or high-cardinality leaks.

### Non-goals and limits

- Not a secret vault/database or secret storage backend in core; values are
  held/fetched by backend/delivery adapters and the consuming workload.
- Not an OIDC/SSO/SCIM/MFA server, policy-signing service, hardware
  attestation implementation or TPM/TEE vendor SDK in core.
- Not a replacement for existing NixOS secret backends (`sops`/`agenix`) or
  their check/rekey commands; runtime release is optional and adapter-driven.
- Not a guarantee against a compromised node root/daemon, kernel, hypervisor
  or malicious workload with equal privileges; baseline attestation is only
  as strong as the local TCB and any optional external attestation adapter
  required by policy.
- Not an offline issuance system: if no authorized local release path/
  backend/approval is available, new leases fail closed; already-delivered
  values remain in process memory until expiry/revocation/rotation takes
  effect (which cannot be guaranteed for non-cooperating consumers).
- No secrets in MCP outputs or shell/exec exposure; no secret values over the
  node protocol by default (node-local release is the baseline).

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G7 (secret handling) is central to this specification.

### Domain model and ports

Pure domain types (working names):

- **`WorkloadId` / `WorkloadIdentityDescriptor`** — open/exact identity
  formed from tenant/trust-domain, node id, workload kind/name (for example
  systemd unit/service/process identity label), optional launcher/binary
  digest, declared closure digest and active generation/rollout revision,
  plus open descriptor metadata (bounded, secret-free). Workload identity is
  a signed assertion issued by the node/authority with short TTL, key id,
  audience/scope and subject attributes; no private key material in the
  descriptor.
- **`WorkloadAttestation`** — signed evidence from an open
  `WorkloadAttestorPort` (adapter descriptors for local launcher/unit/
  cgroup/process metadata, running closure/generation, optional external
  TEE/TPM/remote attestation adapters) binding the observed workload to the
  expected descriptor/closure/generation/config hash. Missing, stale or
  mismatched attestation fails closed under requiring policy.
- **`SecretRef` / `SecretReleaseRequest`** — validated backend id + secret
  path/name/key references (never values), consumer workload identity,
  requested purpose/audience, requested lease TTL bounded by policy maximum,
  optional delivery channel descriptor, optional approval assertion/request
  reference and idempotency key. Descriptor/schema validation rejects fields
  that look like inline secret values.
- **`SecretLease`** — granted access metadata: lease id, secret refs (not
  values), workload id, closure/generation binding, issued/expiry times,
  maximum TTL, renewal/rotation generation, status
  (`active|expiring|revoked|expired`), policy/approval ids and delivery
  receipt; no secret values. Lease content is signed/hashed so it can be
  verified offline for status/audit and replay-protected for renewal.
- **`SecretBackendDescriptor` extension** — optional runtime adapter
  descriptor fields/capability (open settings, delivery support, rotation/
  revocation hooks), resolved through existing descriptor registry and
  provider manifests; existing check/rekey descriptors remain valid.
- **`SecretDeliveryDescriptor`** — open delivery channel descriptor (for
  example inherited pipe/fd, private runtime file, privileged runtime
  credential mechanism adapter, explicitly-risky env adapter) with
  requirements/limits; delivery adapters report success/failure and never
  echo values into errors.
- **Policy/approval models** — reference existing policy/approval types; a
  release decision binds policy rules, optional approval assertion (existing
  platform-signed assertion or daemon approval), MFA/step-up result as an
  external signed assertion descriptor without core MFA protocol.

Ports: `WorkloadIdentityPort` (issue/verify assertions), `WorkloadAttestorPort`
(open attestor adapters), `SecretReleasePort` (backend fetch/release/rotate/
revoke; implementations wrap existing secret backends or external vaults),
`SecretLeaseStorePort` (private metadata-only persistence), `SecretDeliveryPort`
(controlled delivery channel), `SecretPolicyPort`/`ApprovalPort`/`AuditPort`
(existing governance), `SecretRotationPort` (backend rotation/rekey events).
Adapters: node-local daemon service, local identity/trust, file/process/
launcher attestor, fd/pipe/private-file delivery, backend adapter for
sops/agenix/other (non-core), external vault adapter (non-core), optional
external workload-identity/SPIFFE-style adapter and external approval/MFA
assertion verifier (non-core). Core orchestration never owns secret storage
or crypto identity provider logic beyond existing Ed25519 node primitives.

### Open descriptors and protocol contracts

- **Descriptors are data**: backend runtime descriptors, delivery channels,
  attestor kinds, workload kinds and external interop adapters are open
  validated ids/descriptors resolved by adapters; domain carries no vendor
  enum. Unknown kinds/backends/channels fail typed; secret-like metadata keys
  rejected; values never appear in descriptor parsing errors.
- **Workload identity format**: internal assertion is signed with node/
  authority keys via existing Ed25519 trust model, short-lived, audience/
  scope-bound, nonce/replay-protected on issue/renewal. A SPIFFE-like
  descriptor maps trust domain/workload path semantics onto existing
  tenant/trust-domain/node/workload fields; X.509/JWT-SVID-style external
  formats are optional conversion adapters with conformance tests—no SPIFFE
  compliance claim until tested.
- **Local release flow**: workload calls node-local daemon/control or a
  declared runtime hook; daemon verifies peer credentials (UDS peer-uid/
  systemd unit/cgroup/launcher identity via attestor), workload assertion,
  closure/generation digest and attestation freshness, evaluates policy/
  approval, invokes backend adapter to obtain/release the secret and delivers
  via the selected channel; returns only lease metadata/receipt. No secret
  value crosses the node protocol by default; if a future central-broker
  adapter is added it is a separate non-core adapter with end-to-end
  encryption/recipient binding and its own threat review.
- **Protocol**: reuse `nod-node/1`/local UDS control protocol with signed
  requests for lease status/renewal/revocation/approval assertions; add an
  optional feature (working name `secret-lease-v1`) only for metadata/control
  messages between authorized nodes/authorities (never plaintext secret
  payloads in core). Mixed peers fail typed. Every message canonical JSON,
  bounded, tenant/trust-bound, replay-protected where mutating.
- **External backend/identity adapters**: open descriptors name adapter
  package/executable/port configuration; adapter protocol versions negotiated;
  unsupported versions fail typed. No cloud/KMS SDK in core.

### State, consistency and idempotency

- **Private metadata only**: lease metadata, revocation list, delivery
  receipts and request idempotency records live in private state (`private/`,
  0700/0600) with bounded retention; secret values are never persisted by
  core in state, journals, audit, events or logs. Runtime delivery may
  briefly hold values in daemon/process memory with zeroization best effort
  and no debug/serialization exposure; crash/restart does not recover values
  from disk.
- **Idempotency**: release/renew/revoke requests have deterministic request
  hashes/idempotency keys; duplicate valid request replays lease metadata or
  rejects conflict typed; lease ids unique/bounded; concurrent requests for
  same workload/secret are serialized or policy-bounded. Revocation is
  monotonic and cannot be undone by replay/older epoch; renewal creates a new
  lease generation bound to current attestation/closure.
- **Restart semantics**: daemon restart drops active delivery channels/
  in-memory values; consumers must re-request and re-attest (no silent lease
  resurrection from metadata); lease metadata marks leases orphaned/expired
  accordingly; existing service processes may still hold values in memory
  until rotation/revocation is applied—documented honestly.
- **Expiry/offline**: leases hard-expire at TTL (no automatic offline grace
  by default); renewal requires successful policy/attestation/backend check.
  If the node is offline from an external authority/backend, renewal fails
  closed at expiry; local backends can renew while policy remains locally
  evaluable. Cached secrets beyond expiry are not provided by nod. Revocation
  must be enforceable locally (local revocation list/lease store) and
  propagated with existing signed policy/trust updates; offline nodes may not
  see a remote revocation until sync—state this limitation explicitly and
  recommend short TTLs.
- **Rotation/rekey**: backend rotation/rekey events invalidate/rotate leases
  according to descriptor; consumers get a new lease generation via renewal
  or re-request and must reload through a declared hook/restart; nod cannot
  guarantee consumption if the workload ignores rotation. Rekey commands from
  existing descriptors remain; runtime rotation adapters may trigger them
  explicitly/approval-gated.
- **Closure/generation invalidation**: attestation binds active closure
  digest/generation/rollout revision; activation of a new generation or
  closure change invalidates/expires leases for old binding on next check/
  renewal and emits events; existing in-flight process handling is documented.

### Trust, security, policy, approvals and audit

- **Policy**: release requires policy authorization for capability (working
  id `secrets.release`), workload/node/target/secret refs, purpose/audience,
  TTL maximum, delivery channel and optional approval rule. Policies compose
  under existing system/local/platform conjunction with fail-closed reload.
  Roles/labels are selectors, not grants. Backend access is least-privilege:
  release adapter only resolves declared refs, not arbitrary backend paths.
- **Approvals/MFA**: policy may require a daemon-mediated single-use approval
  or platform-signed approval assertion bound to workload id, request hash,
  secret refs and max TTL; self-approval refused; assertions are consumed/
  expiring. Step-up MFA/IdP is an external signed assertion verified through
  an adapter boundary (no OIDC/SSO/MFA logic or IdP client in core); MFA
  claims are only as trustworthy as the configured assertion signer.
- **Attestation/TCB honesty**: baseline workload attestation uses node-local
  kernel/launcher/unit/closure observation by the node daemon/root trust;
  a compromised root/daemon can forge it. Policy can require stronger
  external attestation adapter evidence (TPM/TEE/remote attester) where
  supported; unsupported requirements fail typed. Never claim hardware
  attestation or SPIFFE compliance without live tests.
- **Secret handling**: values delivered only via `SecretDeliveryPort` to the
  authorized consumer; never in argv, config reports, errors, logs, audit,
  events, metrics, descriptors, plans, MCP/CLI outputs, state or crash
  reports. Backend/delivery adapters must redact errors; daemon uses bounded
  in-memory handling, avoids formatting/debug of secret bytes and zeroizes
  where practical; no dump endpoints. Audit records lease id, workload id,
  secret ref names/ids (bounded), closure/generation digest, policy/approval
  ids, outcome and reason—never values. MCP/CLI expose only metadata/status;
  no tool returns secret values.
- **Revocation threat model**: node/workload identity revocation, node
  rotation/expiry, lease revocation, closure/generation supersession,
  policy revocation, backend disable, replay/duplicate requests, stolen
  lease metadata (metadata alone grants nothing), malicious workload
  impersonation (peer credential/attestation), compromised delivery channel
  permissions (runtime-only, mode 0600/0700 or fd), audit tampering (signed
  chain). Mitigations: signatures/peer creds/attestation, short TTLs, local
  revocation checks, bounded leases, signed audit and events. Limits:
  revocation cannot recall values already read; offline duration extends
  exposure—recommend short TTL and explicit policy.
- **Delivery channels**: default recommendation is inherited pipe/fd or
  private runtime file in a runtime-only tmpfs/dir available to the consumer
  and removed after read; privileged credential mechanism adapter optional;
  environment-variable delivery is an explicit opt-in descriptor with
  documented visibility risk (same-user/root `/proc`, crash dumps) and never
  used by default. No secret values written to Nix store or generation
  closure.

### CLI, catalog, MCP and schemas

- Existing `nod secrets check|rekey` CLI leaves stay; new read-only operator
  surfaces (`nod secrets leases|status` working names) list lease/attestation
  metadata without values; local runtime issuance is invoked through the
  daemon/service/workload hook, not by handing secret values to CLI output.
  Catalog operations for read-only metadata/inspection can be MCP-exposed;
  no catalog/MCP operation returns a secret value, no shell/exec/SSH/repl.
- Policy classification covers every new CLI leaf exhaustively
  (`cli_policy.rs`); methods that issue/revoke leases are policy/approval/
  audit classified even if invoked by a local service. Envelope/exit-code
  contract applies; schemas explicitly forbid/omit secret value fields with
  redaction tests; schema snapshots regenerated/committed on DTO changes.
- Protocol schema versions for lease/assertion metadata and optional feature
  negotiation committed under protocol schemas; mixed peers fail typed.

### NixOS module and configuration

- Strict off-by-default node config sections (working names
  `[secrets.runtime]`/`[workloads]` and module options
  `nod.node.secrets`/`nod.node.workloads`) declare backend runtime
  descriptors, attestor/delivery adapters, policy references, lease limits
  and workload declarations (unit/service name, expected closure binding,
  allowed secret refs, delivery channel, TTL cap) without secret values.
  Existing `[secrets.backends.<id>]` descriptors remain; runtime fields extend
  them compatibly/versioned.
- NixOS module can render workload descriptors/unit metadata (for example
  systemd unit/name/closure identity) and wire daemon peer credentials/
  runtime directories; it must not embed secret values in the Nix store or
  unit environment. Optional unit hooks adapters are descriptor-driven; no
  vendor/IdP options.
- Unknown fields, relative durable paths, unbounded TTL/limits, invalid
  channel/descriptor combinations and attempts to inline secret values in
  config fail evaluation typed. Module-eval fixtures cover options.

### Observability and errors

- Stable typed errors (`secret.*`/`workload.*` working codes):
  `secret.backend_unavailable`, `secret.denied`, `secret.approval_required`,
  `secret.attestation_failed`, `secret.lease_expired`,
  `secret.lease_revoked`, `secret.delivery_unavailable`,
  `secret.unsupported`, `secret.limit`, `workload.identity_invalid`; details
  bounded, secret-free, never echo backend raw output.
- Events for release requested/granted/denied/expired/revoked/rotated,
  attestation failed, delivery failed, renewal denied and closure/generation
  invalidation; metrics counters/gauges for active/expiring/revoked leases,
  issuance/denial/renewal outcomes, attestation failures, backend latency
  with bounded labels (backend id/kind, never secret refs as unbounded
  labels beyond hashes/policy ids where acceptable). Audit signed entries for
  issuance/revocation/approval outcomes. No secret values or tokens; logs
  redact concerns.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof; no
implementation claim before checks pass and docs/schemas are synchronized.

### Slice 1 — Domain identity/lease/attestation/policy contracts and fakes

- Pure domain types/descriptors/lease state machine/policy checks/request
  hashing; port traits; fake backend, attestor and delivery adapters; strict
  descriptor schema validation. No values in domain serialization (test with
  sentinel secret strings).
- Proof: unit tests for workload id binding/closure/generation/trust-domain,
  lease state transitions/expiry/revocation/renewal/idempotency/replay,
  policy/approval/TTL/limits, descriptor validation and secret-like key
  rejection; property tests for lease state machine and monotonic revocation;
  serialize/format all public types with sentinel values asserting absence;
  fuzz harness for descriptor/request decode bounds.
- Acceptance: no public/domain type/serialization can carry a secret value;
  invalid/unknown descriptors/backends fail typed; expired/revoked/mismatched
  workload ids never produce active leases.

### Slice 2 — Node-local release, delivery and policy/approval/audit

- Local daemon release flow with workload identity assertion from existing
  node keys/trust, local attestor (unit/process/closure digest baseline),
  policy/approval enforcement, backend adapter for a test backend and
  existing sops/agenix descriptor check integration as applicable, fd/private
  file delivery, private lease metadata store, signed audit and events,
  read-only CLI/catalog metadata status. Add config/module options.
- Proof: integration tests for release allow/deny/approval/self-approval,
  expiry, revocation, idempotency/duplicate, restart drops leases, closure/
  generation change invalidation, peer credential/attestation failure; VM test
  with a NixOS service requesting a secret at runtime, proving no secret in
  store/closure/argv/env/logs/state/audit/metrics/CLI output and audit
  verification; failure injection for backend/delivery failure, disk full,
  corrupt private state, daemon restart.
- Acceptance: service receives value only over authorized delivery channel;
  all public surfaces/metadata contain no value; restart requires re-request;
  policy/approval/audit enforced and typed; no regression to existing
  check/rekey or `env_files`.

### Slice 3 — Rotation, renewal, revocation propagation and offline semantics

- Backend rotation/rekey events, lease renewal with revalidation, local
  revocation list/policy updates, closure/generation invalidation hooks,
  concurrent lease/request bounds, optional external approval assertion
  verification (offline fixture signer), read-only lease status surfaces and
  metrics.
- Proof: integration/VM tests for rotation/rekey triggering new generation,
  revocation before/after expiry, offline authority/backend renewal failure,
  node key rotation/revocation, concurrent renew/revoke races, replay/old
  epoch rejection, policy reload mid-lease; failure-injection for store
  corrupt/recovery; tests confirming in-use limitation documented (no recall
  claim).
- Acceptance: hard expiry and renewal fail-closed verified; revocation
  monotonic and locally enforced; rotation observable; offline behavior
  documented and tested; audit/events account without secret data.

### Slice 4 — External adapter boundaries (vault, workload identity, MFA, attestation)

- Optional non-core adapters/descriptors: external secret backend/vault,
  external workload identity format (SPIFFE-like/X.509/JWT-style adapter),
  external approval/MFA assertion verifier, hardware/remote attestation
  adapter; conformance fixtures/tests; docs for integration and trust
  boundary; explicit unsupported/untested limits.
- Proof: adapter conformance tests with in-repo fake servers/fixtures
  (offline; no real cloud); failure injection for adapter timeout/
  unavailable/malformed responses; security tests ensuring values not logged/
  serialized by adapters and typed errors; live conformance for any specific
  external format only after tests exist, recorded in verification matrix.
- Acceptance: core has no vendor dependency/enums; external adapter failure
  fails closed; interop/conformance claims match test evidence; docs state
  TCB and offline limits.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Secret release architecture: node-local vs central broker | Node-local release after local attestation/policy/approval; external backends are adapters called by the node. No plaintext secret transport over node protocol by default; a broker would be separate/non-core with end-to-end encryption. |
| Delivery channel default | Prefer inherited fd/pipe or private runtime-only file with restricted permissions and cleanup; privileged runtime credential adapter optional; env-var delivery explicit opt-in with documented visibility risk. |
| Workload identity format and SPIFFE-like interop | Internal Ed25519 signed assertion via NodeId/tenant/trust-domain + workload descriptor; optional external SVID-format adapter only with conformance tests; no SPIFFE compliance claim until tested. |
| Attestation baseline vs hardware/TEE | Baseline local launcher/unit/closure/generation attestation with explicit TCB limit; hardware/remote attestation through optional adapter required only by explicit policy; fail closed when unavailable. |
| Approval/MFA path | Reuse existing single-use approvals and platform-signed assertions; MFA/IdP performed externally and delivered as signed assertion through an adapter; no OIDC/MFA logic in core. |
| Offline/expiry grace | Hard expiry with no default grace; renewal revalidates policy/attestation/backend; short TTLs recommended; local revocation cache/list; document that offline nodes may miss remote revocation and in-use values cannot be recalled. |
| Lease persistence/restart | Persist metadata only; no plaintext values in state; restart invalidates active delivery/leases and forces re-attest/re-request; zeroize best effort, no crash-dump guarantees. |
| Rotation consumer behavior | Nod issues new lease generation and emits events; service reload/restart hook is adapter/service-owned; no claim of forcibly reloading consumers; orchestration/approval for rekey remains explicit. |
| Relation to F5→F9 secrets/backup track | Confirm in roadmap/ADR whether runtime secret release is part of that track or parallel; existing check/rekey/backends remain unchanged regardless. |
