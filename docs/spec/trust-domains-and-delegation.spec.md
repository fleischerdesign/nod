# nod — Trust Domains and Delegation Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md),
> [ADR-058](../adr/058-per-agent-credentials-and-actor-binding.md),
> [ADR-059](../adr/059-system-policy-composition-and-reload.md),
> [ADR-060](../adr/060-daemon-mediated-approvals-and-state-layout.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-062](../adr/062-cli-policy-coverage-and-mcp-surface.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-072–074](../adr/072-cache-engine-chunks-index-and-nix-http.md),
> [ADR-075–079](../adr/075-unified-runtime-optional-gitops-workers.md),
> [ADR-083](../adr/083-builder-federation-and-shared-builders.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [policy composition and reload](policy-composition-and-reload.spec.md),
> [governance policy](governance-policy.spec.md),
> [agent credentials and auth](agent-credentials-and-auth.spec.md),
> [approvals and state layout](approvals-and-state-layout.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [coordinator authority and harness](coordinator-authority-and-harness.spec.md),
> [build federation/shared builders](build-federation-and-shared-builders.spec.md),
> [cache peer serving/tiers](cache-peer-serving-and-tiers.spec.md),
> [cache trust/keys](cache-trust-build-through-and-keys.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [attested secrets and workload identity](attested-secrets-workload-identity.spec.md),
> [elastic federated builders](elastic-federated-builders.spec.md),
> [capability zero-trust access](capability-zero-trust-access.spec.md),
> [hardware/node attestation](hardware-node-attestation.spec.md),
> [offline/air-gap operations](offline-airgap-operations.spec.md).

## Context and motivation

`nod` already carries `tenant`/`trust_domain` identifiers through node
protocol binding, policy composition, coordinator authority/leases, GitOps
pull permits, build federation grants and cache peer restrictions. That is
enough to keep a single deployment's nodes scoped, but it is not a complete
**multi-organisation trust-domain and delegation model** for federations and
MSPs:

- there is no explicit trust-domain descriptor with its own authority, trust
  anchors, policy/lease/evidence scope, epoch and limits—these are largely
  implicit in config/string matching;
- cross-domain sharing (caches, builders, coordinator/desired-state services,
  peers, provenance issuers, registry/mirror access) is ad-hoc per feature
  rather than one revocable, scoped **delegation grant** primitive;
- scoped agents/credentials can be bound to an owner/plan, but there is no
  domain-scoped delegation/sub-delegation without privilege escalation;
- state/key/evidence/audit isolation between domains on shared infrastructure
  (or across MSP-managed domains) is not specified as a boundary, and there is
  no per-domain audit export or fail-closed cross-domain policy default;
- the roadmap explicitly keeps hosted multi-tenant API/UI/OIDC/SSO/SCIM/RBAC,
  billing/quotas, tenant provisioning and hosted services out of core, so this
  must be a **primitives-only** direction, not a SaaS control plane.

The proposed direction is **trust domains and delegation primitives** for
federations/MSPs: scoped trust domains with identity/authority/leases/policies/
audit/state/key/evidence isolation, explicit revocable and expiring cross-domain
delegation grants for caches/builders/coordinator/peers/other resources, scoped
agents, per-domain audit export and fail-closed cross-domain policy—extending
existing trust anchors/grants/remote security/coordinator library without
adding consensus, multi-writer state, billing, OIDC or UI to this repository.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Existing tenant/trust-domain fields and node identity/trust** (ADR-064/068,
  [node-protocol-identity-and-trust.spec.md](node-protocol-identity-and-trust.spec.md)):
  node identity/enrollment/rotation/revocation and handshake tenant/trust-domain
  binding remain authoritative. Trust domains formalize the scope/authority
  descriptor and validate binding everywhere; no second node identity/CA.
- **Policy composition/reload and governance** (ADR-051/059,
  [policy-composition-and-reload.spec.md](policy-composition-and-reload.spec.md),
  [governance-policy.spec.md](governance-policy.spec.md)): existing policy
  conjunction/platform-tenant subject matching/approvals remain enforcement.
  Domain scoping extends policy resolution/binding (platform/domain scopes),
  not a parallel policy engine.
- **Agent credentials and actor binding** (ADR-058,
  [agent-credentials-and-auth.spec.md](agent-credentials-and-auth.spec.md)):
  agent credential store/actor (`agent:`) binding/revocation remains. This
  direction adds domain/delegation scoping and bounded delegated sub-identity
  without privilege escalation/secret exposure; no credential store duplicate.
- **Approvals, state layout and signed audit** (ADR-060/061,
  [approvals-and-state-layout.spec.md](approvals-and-state-layout.spec.md),
  [signed-audit-chain.spec.md](signed-audit-chain.spec.md)): private/shared
  state layout, single-use approvals and signed audit/forwarding remain. Domain
  isolation binds existing state roots/keys and exports per-domain audit through
  existing audit/forwarding ports, not a second audit log engine.
- **Coordinator authority/leases/worker library** (ADR-068/069,
  [coordinator-authority-and-harness.spec.md](coordinator-authority-and-harness.spec.md)):
  authority state/leases/desired-state queue/worker are already tenant/trust-
  domain bound; one authority per host/scope and epoch/sequence fencing remain.
  This direction scopes domains and delegation for cross-domain coordinators/
  clients; no multi-writer/consensus/hosted control plane.
- **Build federation/shared builders and cache peers** (ADR-072–074/083,
  [build-federation-and-shared-builders.spec.md](build-federation-and-shared-builders.spec.md),
  [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md),
  [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)):
  existing per-coordinator grants/quotas/admission/fairness and cache peer
  tenant checks remain. Cross-domain sharing uses explicit delegation grants
  extending the same keyed-grant model; no second quota/admission subsystem.
- **Supply-chain provenance, attested secrets, hardware attestation, zero-trust
  access, input mirror, offline operations and elastic builders** (proposed):
  these consume domain scope/delegation for issuer trust, lease policy/trust
  anchors, access grants, registry/mirror allowlists, offline authority/trust
  updates and builder federation. This direction defines the shared domain/
  delegation primitive; consumers keep their own statement/lease/access/
  registry/bundle logic.
- **Roadmap self-hosted boundary** (ADR-069, [roadmap.md](../architecture/roadmap.md)):
  multi-tenant API/UI/OIDC/SSO/SCIM/RBAC/billing/quotas/tenant provisioning/
  hosted gateway/relay/vault/signing/compliance services remain a separate
  future service consuming generic ports/protocol/coordinator library. Core
  provides descriptors/primitives and isolation, not a hosted control plane.

Existing limits preserved: no multi-writer/consensus/leader election, no public
discovery/DHT/SSH, no new inbound listener, no secrets in metadata/logs/state/
audit, no vendor/IdP/billing SaaS logic in core, strict schemas/typed refusal,
and out-of-band enrollment/domain bootstrap boundaries.

## Goals and non-goals

### Goals

1. Define an explicit **trust-domain descriptor** (validated id, authority/trust
   anchors, policy/lease/audit/state scope, domain epoch/revision, allowed
   capabilities/services, limits) that formalizes existing tenant/trust-domain
   binding without changing identity semantics.
2. Enforce **domain isolation** for identity/credentials, keys, policy,
   authority/leases, private/shared state, evidence/audit and cache/build/
   coordinator resources: default fail-closed cross-domain access, explicit
   domain binding on every sensitive operation, no implicit shared trust.
3. Define **delegation grants** as signed, scoped, expiring, revocable primitives
   for cross-domain sharing (cache serve/pull, builder use/quotas, coordinator/
   desired-state submission/status, peer access, provenance issuer trust,
   registry/mirror serve, and other open-descriptor resources) with explicit
   constraints and local policy intersection.
4. Support **scoped delegated agents/credentials** whose effective abilities are
   a subset of their owner's/domain's authority, bound to plan/scope/expiry/
   delegation chain, revocable, audited, and incapable of privilege escalation
   or transitive delegation by default.
5. Provide **domain-scoped audit/evidence export** and authority/lease
   revocation/expiry semantics across domains: revocation wins, expiry fails
   closed, stale epoch/sequence refused, offline behavior explicit, no leakage
   across domains without delegation.
6. Integrate with existing policy/approvals/audit/coordinator/build/cache/
   provenance/secrets/access/offline primitives through shared ports and
   descriptors—no second grant/quota/policy/audit engine.
7. Keep the **self-hosted/no-SaaS boundary**: descriptors/primitives work without
   hosted tenancy services, billing, OIDC/IdP or UI; external IdP/MFA/billing/
   tenant provisioning are separate consumers/adapters if ever built.

### Non-goals and limits

- Not a multi-tenant SaaS control plane/API/UI, OIDC/SSO/SCIM/RBAC provider,
  IdP, tenant provisioning/billing/quota service, hosted gateway/relay,
  compliance dashboard or customer database; those remain separate future
  services consuming generic ports/protocol/`nod-coordinator` library.
- No consensus, leader election, multi-writer authority or cross-domain shared
  mutable state; one authority per host/scope and existing epoch/sequence
  fencing remain; domains coordinate through explicit delegations/imports, not
  merged authority.
- Not a general cross-domain secret-sharing/vault system; secret values stay
  within domain/backend policies and attested release paths; delegation grants
  do not carry secret values or bypass secret backend policy.
- No implicit transitive trust/inheritance between domains; no automatic domain
  discovery/public registry; domains/anchors are explicitly configured/
  imported via trusted channels/offline bundles.
- No claim that shared infrastructure (host/kernel/hypervisor/coordinator
  process) provides hardware-grade isolation between domains; per-domain
  state/key separation and process/identity boundaries are as strong as the
  deployment/runtime/OS. Compromised host/root/operator can bypass local
  isolation; document the TCB boundary.
- No automatic trust of domain IDs from untrusted input; unknown/expired/
  revoked domains/delegations fail closed typed. No guaranteed revocation
  propagation to disconnected offline sites beyond their configured policy/
  freshness; in-flight operations/data already transferred cannot be recalled.
- No unbounded delegation chains/grants/state/audit export; no vendor-specific
  federation protocols in core.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G5 (fail closed), G6 (least authority/policy/audit), G11 (state layout)
and G10 (no SaaS/vendor logic in core) are central.

### Domain model and ports

Pure domain types (working names):

- **`TrustDomainId`** — validated bounded domain identifier (format/validation
  finalized in ADR; compatible with existing tenant/trust_domain binding
  fields, not a new parallel field if ADR chooses reuse). No display-name
  trust; IDs/config anchored.
- **`TrustDomainDescriptor`** — canonical signed/versioned descriptor: domain
  id, display/description metadata (bounded), trust anchors/ACL of accepted
  node/domain/agent/issuer keys or anchor descriptors (via existing trust
  store format), domain epoch/revision, allowed capabilities/service/resource
  kinds, policy refs/roots, audit/evidence export policy, state/domain limits,
  optional parent/relationship metadata (explicit only, no implicit
  inheritance), validity/expiry metadata, signature/authority. Descriptor
  revisions monotonic by epoch; no secret/credential material.
- **`DomainMembership`** — binding of node/agent/service/workload/coordinator
  identity to a domain with role/label metadata (selectors only), enrollment/
  trust refs, status/epoch, optional validity. Baseline recommendation: one
  domain per node/identity; membership changes/re-enrollment require explicit
  revocation/new binding (see open decisions).
- **`DelegationGrant`** — signed/versioned cross-domain grant: grant id/version,
  issuer domain/authority identity/key, delegate domain and optional specific
  identity selector (node/agent/service/workload/coordinator), resource
  descriptor (`resource_kind` open validated id, e.g. cache serve/pull,
  builder slots/quota, coordinator desired-state submit/status, peer access,
  provenance issuer trust, registry/mirror serve; resource selectors/scopes
  validated), allowed capabilities/actions, constraints (max bytes/slots/
  concurrency/operations, allowed closure/source/class descriptors, required
  attestation/trust class, required approvals, purpose), issued_at/expires_at
  (hard), epoch/sequence/nonce, `delegable=false` default, revocation ref/status,
  signature. Grants carry no secret values/credentials.
- **`DelegationChain/Decision`** — effective authority computed from verified
  grants + local/issuer policy intersection + identity membership/attestation +
  expiry/revocation/epoch state; typed decision allow/deny with reason codes,
  matched grants/constraints/digests. No wildcard/implicit trust; chain depth
  bounded/explicit (default no transitive delegation).
- **`ScopedAgent/DelegatedCredential`** — extends existing agent credential/
  actor binding with domain id, owner/agent identity, delegated grant refs/
  scope, allowed capability/operation descriptors, plan/resource binding,
  expiry, revocation, parent chain id; effective abilities subset of creator's
  and domain policy (intersection); no secret values in descriptors; credential
  private material remains in existing private state.
- **`DomainAuthorityState/Lease`** — existing coordinator/authority lease/desired-
  state/pull-permit docs scoped/bound to domain id + epoch/sequence; cross-domain
  submission/use requires verified delegation grant matching operation/resource;
  no shared authority across domains.
- **`DomainAuditExport/Receipt`** — bounded signed export request/descriptor
  (domain id, audit/evidence range/root/heads, selection/filters, recipient
  domain/identity, purpose, expiry/nonce) and signed export bundle/receipt;
  built from existing signed audit entries/evidence refs; no rewriting/merging
  chains, no secret data; access requires domain policy/delegation.
- **`DomainPolicyScope`** — explicit domain/tenant scoping for policy rules,
  subjects, resources, leases and approvals; policy composition validates domain
  match; unknown/mismatched domains fail closed.
- Open descriptors for resource kinds/capabilities, trust anchor types,
  export formats, external identity/IdP/MFA assertion adapters (non-core).

Ports:

- `TrustDomainStorePort` — load/validate configured/imported domain descriptors/
  anchors/memberships/epochs per state layout; signed updates monotonic by
  epoch; no public discovery/registry.
- `DomainMembershipPort` — resolve/bind identity (node/agent/service/workload)
  to domain/membership/status via existing identity/trust ports.
- `DelegationGrantPort` — issue/revoke/fetch/verify grants, manage revocation/
  expiry/epoch state and bounded caches; grants transported via explicit config/
  trusted offline bundles/protocol messages (no public directory).
- `DelegationEvaluatorPort` — pure policy/constraint evaluation for cross-domain
  requests, intersecting domain policy/local policy/grant/identity/attestation/
  approval and returning typed decision/constraints.
- `DomainIsolationPort` — resolve domain-scoped state roots/keys/audit/evidence/
  cache/build/coordinator namespaces and enforce isolation boundaries; adapters
  use existing state layout/private/shared dirs and existing store/cache/build/
  coordinator services, not a new storage engine.
- `ScopedAgentPort` — extend existing agent credential management with domain/
  delegation scope/intersections/revocation; reuses credential store/crypto.
- `DomainAuditExportPort` — select/sign/verify/export/import domain audit/
  evidence via existing audit/evidence ports with access policy/delegation.
- Existing policy/approval/audit/identity/trust/transport/coordinator/build/
  cache/provenance/secrets/access/offline ports.

### Open descriptors and protocol contracts

- **Domains/delegations/resources are open validated descriptors**, explicit
  config/signed data; unknown resource kinds/capabilities/anchors fail typed
  unless a configured adapter handles them. Core never contains vendor federation/
  cloud/IdP formats; external identity/federation adapters are non-core and map
  into these primitives with conformance fixtures.
- **No implicit discovery/inheritance**: domain descriptors/anchors/grants are
  configured/imported over trusted channels or explicit node-protocol feature
  messages from authenticated peers. No public DHT/registry/mDNS; unknown
  domains/grant issuers fail typed. Parent/child or trust relationships are
  explicit metadata/policy only, never automatic transitive trust.
- **Node protocol**: existing handshake tenant/trust-domain binding stays;
  optional feature (working name `trust-domain-v1` or `delegation-v1`)
  negotiates bounded canonical JSON messages for delegation grant presentation/
  fetch/revocation notices/domain descriptor/epoch updates, signed/replay-
  protected/expiry-bound, tenant/domain checked. Existing feature negotiation
  and protocol error semantics apply; mixed peers refuse cross-domain operations
  typed. No new listener/SSH.
- **Grant semantics**: grants are explicit, least-privilege, revocable, expiring;
  default `delegable=false`, no transitive delegation unless a grant explicitly
  allows bounded depth with scope subset validation; resource selectors are
  validated descriptors not arbitrary paths/patterns. Local/issuer policy
  always intersects; delegation never widens local policy/attestation/quota
  limits. Auth/approval binds grant/domain/resource.
- **Domain isolation contract**: node/identity belongs to one domain baseline;
  state/keys/evidence/audit/cache/build/coordinator namespaces are domain-bound.
  Shared physical host/process multi-domain hosting is not offered by default;
  where deployments run multiple domains, separate state roots/processes/keys
  and explicit config are required. Domain membership/enrollment changes are
  explicit and revoke old bindings/grants; out-of-band enrollment remains
  external (ADR-064/068).
- **Export contract**: domain audit/evidence exports are signed canonical
  bundles rooted in existing audit chain/evidence digests with selection/range
  metadata/epoch; recipient verifies trust/delegation/epoch and cannot write
  back/merge chains. No secrets/credentials in exports by default.

### State, consistency and idempotency

- **Domain descriptor/membership/trust state**: persisted versioned bounded state
  with epoch monotonicity, atomic writes, signed updates and rollback refusal
  (newer epoch wins; stale/conflicting epoch rejected typed). Unknown/expired
  domain/anchor/membership fails closed; revocation list wins over allowlists.
- **Delegation lifecycle**: grants have unique ids/revisions/epoch/sequence;
  issuance/revocation idempotent by id/digest; repeated identical grant no-op;
  conflicting revision with same id fails typed; revocation tombstones retained
  bounded vs expiry/retention (a revoked grant with higher/later sequence never
  resurrects; expired grants cannot be renewed without new issue). Local
  caches of grants/revocations bounded TTL; verifier checks fresh/revocation
  state per policy; offline freshness per offline rules.
- **Scoped agents**: credentials created/rotated/revoked through existing agent
  store; delegated credentials carry grant/scope/expiry and are validated on
  every use; subset check prevents escalation even across reloads/policy
  changes (re-evaluate or fail closed when owner's authority shrinks). Old
  credentials rejected after expiry/revocation/domain change; no silent
  reissue.
- **Authority/lease isolation**: existing coordinator/build/cache/rollout
  authority epoch/sequence state scoped by domain; cross-domain operations
  require verified grant and remain subject to local domain authority/quota.
  No merged authority/CRDT; conflicting desired state/lease across domains
  refused typed. Single-writer locks per host/scope remain.
- **State/key/evidence isolation**: per-domain state root/subtree and key
  purpose separation; no cross-domain key reuse by default; evidence stores/
  export paths domain-scoped; cross-domain reads/writes denied absent grant/
  policy. Indexes rebuildable/bounded; backups/exports protect private keys
  (never included) and sensitive state. One process/host multi-domain deployments
  require explicit isolated paths/processes and are not magically isolated by
  core (honest TCB limit).
- **Audit export/import**: export produces immutable signed bundle/range from
  existing audit/evidence; importing/verifying is read-only for receiving domain
  (does not merge into its own chain), dedupe by digest/id; export receipts
  idempotent; retention/bounds; no audit rewrite.
- **Limits**: bounded domains/resources/grants/chains/depth/state/export sizes/
  cache entries/rate; preflight disk bounds; failures leave prior verified state
  intact.

### Trust, security, policy, approvals and audit

- **Threat model**: spoofed/wrong domain id or membership; compromised domain
  authority/key; stolen delegation grant/signature; replay/expired/revoked grant
  or stale epoch; privilege escalation via wildcard/transitive delegation or
  scoped agent; confused deputy cross-domain resource use; cross-domain
  state/key/evidence leakage; cache/build/coordinator resource abuse across
  domains; poisoned domain descriptor/trust anchor import; audit export tampering
  or leakage; compromised shared host/process; revoked access continuing
  offline/in-flight; external IdP assertion forgery. Mitigations: signed
  descriptors/bindings, explicit trust anchors/epochs/revocation-first, strict
  scope/constraint intersection, default non-transitive/least privilege,
  domain-scoped state/keys/evidence, delegation verified per boundary,
  expiry/nonce/replay guards, bounded/rate/audit, fail-closed unknown domains,
  offline freshness policy, and honest shared-host TCB limits.
- **Verification before effect**: every cross-domain and sensitive in-domain
  operation verifies domain membership/descriptor epoch, identity/attestation
  where required, grant signature/scope/constraints/expiry/revocation and local
  policy/approvals before effect; failures deny typed and audit. Revocation
  wins. No implicit trust from domain id string alone or shared peer transport.
- **Policy/approvals**: domain-scoped policy rules compose with existing
  platform/local policy; cross-domain grants/resource sharing, trust-anchor/
  descriptor updates and domain membership changes are policy-controlled;
  sensitive grants/overrides require single-use approvals bound to domain/
  resource/grant/expiry and are audited. Roles/labels/domain names selectors not
  grants. No implicit break-glass; fail closed on missing domain/approval.
- **Audit isolation/export**: each domain/node audit chain records domain id in
  bounded detail/actor chain; cross-domain access attempts/denials, grant
  issue/revoke/use, domain/membership/trust updates and exports emit signed
  audit entries. Exports go through `DomainAuditExportPort` with recipient
  delegation/policy and no secrets; per-domain queries never return other
  domains' entries/evidence; shared audit storage access boundary enforced.
- **Secrets**: delegation grants/descriptors never carry secret values/private
  keys/credentials; agent private material stays in private store; cross-domain
  secret release is not granted by this primitive alone (consumers/backends
  decide with their own domain policy; default no cross-domain release). Logs/
  errors/metrics/audit bounded and redacted.
- **Bootstrap/out-of-band**: initial domain authority/trust anchors/enrollment,
  key ceremonies, domain merging/splitting, external federation agreements and
  physical/MSP trust are out-of-band operator/organisation workflows; core
  assumes configured descriptors/anchors/grants. Compromise recovery/root
  rotation requires explicit out-of-band authority action; no silent root
  reset.
- **Self-hosted boundary**: all of this works self-hosted with configured
  descriptors/anchors/files/peers; no hosted IdP/control plane required.
  OIDC/SCIM/RBAC/API/UI/billing/tenant provisioning remain external services
  consuming these primitives (if built).

### CLI, catalog, MCP and schemas

- Working read-only operations: `domain_status`/`domain_show`,
  `domain_members_list`, `delegation_list`/`delegation_show`,
  `domain_audit_export_verify`; mutating `domain_register/update`,
  `domain_member_enroll/revoke`, `delegation_create/revoke`,
  `domain_audit_export`, scoped-agent create/revoke extensions to existing
  `nod agent` commands, policy/trust-store import policy/approval/audit
  classified in `application/catalog.rs` (single source). CLI local
  descriptors/export verify works offline where possible; remote operations
  follow daemon/protocol conventions.
- Standard envelope/exit-code contract; JSON schemas committed/regenerated via
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`. MCP exposes read-only
  status/list/show/verify and catalog-derived gated lifecycle operations where
  policy allows; no shell/exec/SSH/repl tools and no raw trust-store file tools.
- Existing `nod agent` semantics preserved; final CLI namespace/ID reuse
  decisions in ADR. Plan hashes/approvals bind domain/grant/resource scope where
  relevant through versioned schema changes.

### NixOS module and configuration

- Strict, off-by-default `[trust_domain]` (working name; must avoid collision/
  duplication with existing `[store.trust]`/authority tenant settings) config and
  matching module options configure domain id/descriptors, trust anchors/
  membership, delegated grant files/adapters, policy/audit export settings,
  resource isolation paths/limits and optional peer/domain adapter descriptors.
  Reuses existing authority/tenant/trust/state/transport config rather than
  duplicating keys or creating a second identity config.
- Unknown fields, invalid/duplicate domain/grant/resource ids, mismatched
  tenant/domain fields, escaping paths, contradictory limits/acceptance modes
  and secret-like keys fail config/module evaluation typed. Module options
  generic; no IdP/cloud/vendor-specific options.
- Rollout compatibility: single-domain self-hosted deployments continue
  unchanged with defaults; enabling explicit domain descriptors/delegation
  requires matching schema/feature negotiated peers and monotonic state; old/
  incompatible descriptors/grants/state rejected typed, no silent migration or
  implicit trust.

### Observability and errors

- Stable typed `domain.*`/`delegation.*` errors (for example
  `domain.unknown`, `domain.mismatch`, `domain.policy_denied`,
  `domain.epoch_stale`, `domain.member_revoked`, `domain.state_invalid`,
  `delegation.invalid`, `delegation.untrusted_issuer`,
  `delegation.scope_denied`, `delegation.expired`, `delegation.revoked`,
  `delegation.chain_denied`, `delegation.conflict`,
  `delegation.approval_required`, `agent.scope_denied`,
  `domain.audit_export_denied`, `domain.limit`,
  `domain.version_mismatch`) mapped into existing `NodError`/protocol contract
  with bounded, secret-free details.
- Events for domain/membership/grant create/revoke/expire/deny, cross-domain
  access decisions, agent scope denials and audit exports; metrics for active
  domains/grants/members (bounded), denials by return code/resource kind,
  expired/revoked counts and export outcomes with bounded labels (no domain
  member IDs/secret paths as high-cardinality labels; domain ids only where
  configured/low cardinality or hashed per policy).
- Progress/cancellation for exports/imports; failures leave verified state
  consistent.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Domain/delegation/scope model, evaluator and isolation contracts

- Implement pure domain types/descriptors for trust domains, memberships,
  grants, delegation chains/scoped agents, policy scopes, audit export
  descriptors/decisions, canonical encoding/signing/verification and
  deterministic effective-authority evaluation with fake ports/adapters.
- Proof: unit tests for descriptor/grant validation, scope/constraint
  intersection (no escalation/wildcards), default non-transitivity/depth,
  expiry/epoch/revocation precedence, domain mismatch/unknown/independence,
  secret-like field rejection, canonical grant/export digests; property tests
  for subset/monotonicity/no-escalation; fuzz harness for descriptor/grant
  decoding bounds.
- Acceptance: same inputs yield deterministic decisions/digests; no effective
  ability exceeds issuer/domain/local policy intersection; revoked/expired/
  unknown domains/grants deny typed; no multi-writer/consensus model; no secrets.

### Slice 2 — Domain-scoped state/keys/membership/policy/audit isolation

- Implement domain descriptor/membership/trust/epoch persistence and validation
  on existing state layout; bind node/owner/coordinator identity to domain;
  scope policy subjects/rules/leases/approvals/audit/evidence/state roots/keys
  by domain (default one domain per node/state root); reuse existing audit chain/
  forwarding and identity/agent stores; config/module/schema validation.
- Proof: integration/config tests for domain mismatch refusal across policy/
  authority/lease/audit/state APIs, state root/key path isolation (no cross-
  domain read/write), epoch monotonicity/rollback refusal, revocation wins,
  single-domain compatibility with existing configs, unknown/duplicate/invalid
  descriptors failing typed; state permission/layout tests.
- Acceptance: sensitive operations verify domain binding and fail closed
  cross-domain; default single-domain behavior unchanged when disabled; keys/
  state/audit isolated per domain; no secret exposure.

### Slice 3 — Delegation grants and cross-domain sharing integration (cache, build,
coordinator, peer)

- Implement grant issuance/revocation/fetch/verify and protocol messages;
  integrate cross-domain delegation checks into cache serve/pull, builder
  admission/grants/quotas, coordinator desired-state/status/leases and peer
  access paths through shared evaluator/ports; extend existing keyed grant
  models rather than duplicating; policy/approvals/audit and revocation/expiry.
- Proof: integration tests/fixtures for allowed/denied cross-domain cache/build/
  coordinator/peer use, non-transitive/default-deny, constraint/quota/attestation
  enforcement, expired/revoked/stale-epoch grant denial, replay/mismatched
  delegate/target denial, approval gating, audit entries; existing federation/
  cache/build tests remain green when disabled; failure injection for grant
  store/peer offline.
- Acceptance: no cross-domain sharing without explicit valid scoped grant +
  local policy; revocation/expiry fail closed; existing in-domain grants/quota
  semantics unchanged; shared primitives not duplicated.

### Slice 4 — Scoped agents, audit export, provenance/secrets/access/offline
integration, VM proof and docs

- Extend agent credentials with domain/delegated scope/subset validation/
  revocation/audit chain; implement domain audit/evidence export/verify with
  recipient policy/delegation and no secrets; integrate domain/grant policy into
  provenance issuer trust, attested secret release policy (default no cross-
  domain release), capability zero-trust access grants, hardware attestation
  anchors, input mirror allowlists and offline authority/trust/revocation
  bundles; add VM/failure-injection proof, docs/verification-matrix limits.
- Proof: integration/VM test with two simulated domains/nodes exercising
  isolated state/keys/audit, explicit delegation for cache/build/coordinator
  resource allowed then revoked, scoped agent subset/expiry/revocation, audit
  export permit/deny/verify, provenance/access/secret gate domain policy,
  offline bundle epoch/revocation refusal; failure-injection matrix (wrong
  domain, revoked trust anchor, grant replay/expired, state path escape, audit
  export leak); leak scan; docs of shared-host TCB limits.
- Acceptance: all documented isolation/revocation/scope/TCB limits tested and
  recorded; default single-domain/self-hosted works without hosted services;
  schema/CLI/MCP/NixOS docs updated; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Domain scope/isolation model | Explicit trust-domain descriptors bound to node/identity via existing tenant/trust_domain + anchors/epoch; one domain per node/state root by default; shared-host multi-domain hosting is separate/non-default with explicit isolated state roots/processes/keys and documented TCB limits. |
| Domain hierarchy/inheritance | Flat explicit domains with explicit grants; no implicit parent/child/transitive trust or wildcard delegation; optional relationship metadata only if explicitly configured and still requires explicit grant. |
| Delegation interval/transitivity | Signed, scoped, least-privilege grants with hard expiry, epoch/sequence, revocation-first; default non-delegable/no transitive delegation; chain depth bounded if explicitly enabled; local policy always intersects. |
| Cross-domain resources | Start with cache serve/pull, builder admission/quotas, coordinator desired-state/status/leases and peer access through shared keyed-grant extension; provenance issuer trust/registry/mirror/access/offline as later integrations consuming same primitive; no secret-value sharing by grants. |
| Scoped agents/delegation | Extend existing agent credential/actor model with domain/delegated scope; effective abilities subset intersection; plan/resource binding/expiry/revocation/audit chain; no new credential store/IdP; no escalation across policy reloads. |
| Coordinator/authority architecture | Existing per-scope single authority/epoch/sequence and worker library remain; per-domain coordinator state/roots; no shared multi-writer authority or hosted control plane; cross-domain coordination via explicit delegation/grant only. |
| Audit/evidence export | Signed immutable per-domain export bundles rooted in existing audit/evidence; require recipient delegation/policy; verify offline; never rewrite/merge chains/leak secrets; bounded retention/rate. |
| Offline/revocation freshness | Domain/grant revocation/expiry/epoch updates propagate via existing signed protocol/offline bundles; disconnected sites follow configured freshness and fail closed when required; already-transferred data/in-flight actions not recallable—document honestly. |
| SaaS/IdP/billing boundary | Keep primitives self-hosted; OIDC/SSO/SCIM/RBAC/API/UI/billing/tenant provisioning/hosted services remain separate future consumers of ports/protocol/coordinator library; no vendor logic in core. |
