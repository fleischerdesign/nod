# nod — Elastic Federated Builders Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-077](../adr/077-builder-pool-fanout-source-pinning-and-distribution.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-080](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [ADR-081](../adr/081-distributed-build-leases-fencing-protocol-and-config.md),
> [ADR-082](../adr/082-verification-modes-and-rebuild-verification.md),
> [ADR-083](../adr/083-builder-federation-and-shared-builders.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [distributed build core](distributed-build-core.spec.md),
> [build adapter contract](build-system-adapter-contract.spec.md),
> [RebuildVerify](build-rebuild-verification.spec.md),
> [build federation/shared builders](build-federation-and-shared-builders.spec.md),
> [GitOps builder placement/distribution](gitops-builder-placement-and-distribution.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [observability metrics](observability-metrics.spec.md).

## Context and motivation

Distributed Build D0–D4 already provides a build-system-agnostic `BuildGraph`/
adapter SPI, deterministic plans and `plan_hash`, signed `build-graph-v2`
leases/fencing, campaign state/resume/takeover, runtime-only builder workers,
cache-aware scheduling, `RebuildVerify`, store-closure inputs/outputs over
`store-path-v1`, explicit per-coordinator builder grants/quotas with a
one-slot fairness reservation, usage records, events/audit and VM proofs.
Documented limits include: builder capacity is static configuration; no
splitting one atomic step across machines; no Nix remote-store wire protocol;
no speculative duplicate execution/straggler speculation; no consensus/leader
election/global fair-share scheduler; GC-root release is best-effort; grants/
quotas are static builder config.

The proposed direction is **elastic federated builders** that extend that
foundation without duplicating it:

- **Ephemeral attested builders**: capacity provisioned on demand through open
  runtime/provisioner adapter descriptors (for example microVM/container
  adapters; no hardcoded hypervisor/cloud), bootstrapped over the node
  protocol/Iroh, attested under policy and reclaimed cleanly.
- **Smarter scheduling hints**: closure size, cache/locality, platform/feature
  and trust/attestation requirements—while staying honest about no global
  fair-share/consensus and no speculative straggler duplication.
- **Cross-organisation federation**: explicit grants/quotas/audit across
  trust domains, with tenant-bound signed leases and confidentiality policy.
- **Provenance and metering**: every accepted output emits supply-chain
  provenance; usage/metering events are exported through ports with **no
  billing/pricing logic in core**.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Distributed build congruence** (ADR-080/081/082/084,
  [distributed-build-core.spec.md](distributed-build-core.spec.md),
  [build-system-adapter-contract.spec.md](build-system-adapter-contract.spec.md),
  [build-rebuild-verification.spec.md](build-rebuild-verification.spec.md)):
  graph planning, adapter SPI, deterministic plan hashes, signed leases/fencing,
  campaign/builder state, cache-evidence verification, `RebuildVerify`,
  cancellation, resume and epoch takeover remain authoritative. Ephemeral
  builders are ordinary builder nodes using the same graph/lease/result
  protocol and artifact/store-closure transfer; this specification extends
  capacity provisioning, scheduling hints, attestation, provenance/metering and
  federation policy, not the build core.
- **Federation/shared builders** (ADR-083,
  [build-federation-and-shared-builders.spec.md](build-federation-and-shared-builders.spec.md)):
  existing admission, per-coordinator grants/quotas, one-slot reservation,
  policy hooks, audit/events/usage remain. New cross-org grants/quotas extend
  the same keyed-grant model and fail-closed admission; no second quota system.
- **Store-path distribution** (ADR-084) moves pinned sources/inputs/outputs
  and holds GC-root leases; no new artifact path for Nix closures. Provisioned
  builders declare `store.serve`/`store.pull` and identity/Iroh preconditions
  exactly like static builders.
- **Node protocol/Iroh/identity** (ADR-064/065) carry new optional provisioner/
  lifecycle/attestation messages with feature negotiation and signed identity;
  no SSH, no inbound listener, no public DHT/mDNS. Ephemeral builders use
  outbound pull/claim mode or configured connectivity; bootstrap token
  delivery is part of explicit provisioning over authenticated protocol with
  short-lived scoped credentials/attestation, not public discovery.
- **Provenance** ([supply-chain-provenance.spec.md](supply-chain-provenance.spec.md))
  is emitted from existing `BuildOutputEvidence`/verification records plus
  builder runtime attestation; provenance defines the statement format/policy,
  this spec only emits/binds it.
- **Nix evolution adoption** supplies feature detection/platform gating for
  runtime images/runners and build steps; no duplicate feature matrix.
- **Policy/approvals/audit/usage** (existing governance and build usage
  counters) govern provisioning/quotas and record outcomes. Metering events
  feed existing usage sinks and optional external adapters; no billing in core.

Existing limits preserved: no global fair-share/consensus, no atomic step
splitting, no straggler speculation, no Nix remote-store protocol, no multi-
tenant SaaS/billing logic in core, no public discovery, and cleanup honesty
when provisioner becomes unreachable.

## Goals and non-goals

### Goals

1. Define open **builder runtime/provisioner descriptors** and ports for
   provisioning, attesting, draining, cancelling and reclaiming ephemeral
   builders, with an in-repo non-vendor test adapter proving the boundary and
   optional external adapters (microVM/container/cloud) outside core.
2. Provision ephemeral builders **over the node protocol/Iroh** with generated/
   enrolled identity, short-lived scoped credentials, explicit store/trust
   grants, pull/claim mode and signed lifecycle messages—no SSH/listener/DHT.
3. Extend deterministic scheduling with **bounded advisory hints**: closure/
   input size, cache/locality availability, platform/feature/isolation,
   trust/attestation class and quotas—preserving plan-hash determinism and
   existing fairness limits.
4. Support **attested builders**: runtime/measurement attestation via open
   attestor adapters, policy-required attestation classes, quarantine/fail
   closed on mismatch, and emission of standard provenance for accepted
   outputs.
5. Extend **cross-organisation federation**: explicit grants/quotas keyed by
   trust domain/coordinator/org, tenant-bound leases, confidentiality policy,
   audit and revocation without consensus/multi-writer state.
6. Define **clean lifecycle semantics**: idempotent provision/cancel/drain/
   deprovision, failure/quarantine/reclaim, bounded orphan tracking/retries
   and honest best-effort cleanup when the provisioner is unreachable.
7. Emit **usage/metering events** (slots, allocation/wall time, CPU/bytes,
   cache hits, outputs, outcomes) through existing usage ports for self-hosted
   accounting/external services; no pricing/billing/invoicing logic in core.

### Non-goals and limits

- No hardcoded hypervisor/container/cloud/Kubernetes provider, VM image
  builder or cloud SDK in domain/application/core; real provisioners are
  adapters/non-core packages (one in-repo test/local adapter may exist as
  proof, clearly non-production).
- No global fair-share scheduler, consensus, leader election, CRDT, dynamic
  membership protocol or cross-coordinator shared authority. Existing
  coordinator-owned campaign authority/epochs and per-builder local quotas
  remain; scheduling hints are advisory and local.
- No splitting one atomic step/derivation across builders; no straggler
  speculation/duplicate execution except existing explicit `RebuildVerify`.
- No Nix remote-store wire protocol; no artifact plane reintroduction for Nix
  closures (cross-node graph documents still follow existing generic artifact
  rules/limits).
- No billing/pricing/invoicing, tenant provisioning, customer UI/OIDC/SSO or
  hosted federation service in core; metering events are inputs for external
  systems.
- No guaranteed cleanup if a provisioner/runtime/control plane is permanently
  unreachable or hardware is destroyed; orphan records/retries/operator
  visibility are best effort, documented honestly.
- Attestation claims are only as strong as the configured attestor adapter/
  runtime TCB; no hardware/TEE/confidential-computing guarantee without a
  tested adapter and explicit policy.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names):

- **`BuilderRuntimeDescriptor`** — open validated descriptor for an ephemeral
  builder runtime/provisioner kind: descriptor schema version, required
  features/platforms/architectures/isolation/network labels, supported
  attestation classes, resource limits (CPU/memory/disk/slots/TTL), image/
  runtime reference binding (content-addressed digest, optional provenance
  ref), lifecycle capabilities (provision/renew/cancel/drain/deprovision/
  inspect), limits; no vendor enum. Registered by adapters (in-repo test
  adapter; external microVM/container/cloud adapters separate/non-core).
- **`BuilderProvisionPlan/Request`** — bounded request from coordinator/
  campaign: plan hash/graph digest, required adapter/step requirements,
  trust/attestation policy/class, tenant/trust-domain/org grant identity,
  pinned source closure refs, requested slots/capacity, budgets/TTL,
  idempotency key/epoch/sequence; deterministic hash excludes live capacity/
  timing. Provisioning is a signed protocol request; builder identity generated/
  attested before admission.
- **`EphemeralBuilderRecord`** — persisted lifecycle state (`requested`,
  `provisioning`, `attested`, `ready`, `leased`, `draining`, `cancelled`,
  `quarantined`, `reclaiming`, `reclaimed`, `failed`, `orphaned`), builder
  node id/identity assertion, runtime/provisioner descriptor id/version,
  grant/quota allocation, attestation evidence refs/class, leases/epochs,
  created/expiry timestamps, cleanup receipts, bounded failure detail; no
  credentials/secrets. Lives in shared campaign/coordinator state or private
  builder state per existing layout, versioned.
- **`BuilderAttestation`** — signed evidence from an open attestor descriptor
  (test/local measurement attestor, optional TPM/TEE/remote attestor adapters)
  binding runtime/image/config measurement, builder node id/identity,
  tenant/trust domain, descriptor id/version and nonce/challenge freshness;
  policy maps required classes/measurements to admission/quarantine.
- **`CapacityHint` / `SchedulingHints`** — advisory bounded data: estimated
  closure/input size (or known size), cache/locality availability (existing
  hints/TTL), platform/features/isolation, trust/attestation class, quota/
  slot availability, optional duration estimate/confidence (advisory, stale
  allowed); used by scheduling candidate selection at runtime, excluded from
  deterministic plan/graph hashes. No machine-learning/prediction claims.
- **`UsageEvent`** — metering record for builder/campaign/step/lease/attempt:
  runtime/provisioner id/version, tenant/org/trust domain, builder/coordinator
  ids, slots/CPU/wall seconds/bytes in/out/cache hits/outputs count/size,
  attestation/provenance refs, outcome, idempotency key, timestamp; no
  secrets/tickets/high-cardinality artifacts. Exportable through usage sink
  ports; no price/currency fields.
- **`FederationGrant`** extension — existing coordinator quota/grant keyed by
  node/authority/coordinator; extended for org/trust-domain/tenant identity,
  allowed source data classes/closure scopes, attestation class requirement,
  max slots/concurrency/lease TTL; fail-closed unlisted grants. Cross-org
  lease binding includes both coordinator/tenant and builder/tenant/trust
  domain; no cross-tenant state sharing.

Ports: `BuilderProvisionerPort` (provision/refresh/cancel/drain/deprovision/
inspect runtime; adapter descriptors; returns attested builder node info/
connectivity without secrets), `BuilderAttestorPort` (issue/verify runtime
attestation; open classes), `BuilderRuntimeImagePort` (resolve/verify pinned
content-addressed runtime image/provenance; adapter), `CapacityHintPort`
(closure size/cache locality/availability hints; read-only), `BuildSchedulerPort`
(extend existing pure scheduling with hints/fairness limits),
`BuildProtocolHandlerPort`/`BuildTransportPort` (extended feature messages),
`BuildUsagePort` (extended metering events), `UsageExportPort` (optional
external consumer; no billing), `Quota/GrantPort` (existing extended),
`TrustPolicyPort`/`ApprovalPort`/`AuditPort` (existing), `CleanupReaperPort`
(bounded orphan reclamation). Adapters: in-repo test provisioner/runtime
adapter, local node identity/trust, Iroh pull/claim builder worker, store-path
distribution, provenance emitter, optional non-core microVM/container/cloud
provisioners, optional external metering consumer, test attestor.

### Open descriptors and protocol contracts

- **Provisioner/runtime descriptors are open data** validated structurally
  (unknown kind/feature/platform/attestation class fails typed, bounded
  metadata rejects secret-like keys); core never imports a provisioner
  implementation or pattern-matches a hypervisor/cloud. Adapter registration
  is deterministic and duplicate ids rejected. The in-repo adapter proves the
  SPI boundary like the existing non-Nix build adapter proof; production
  adapters stay separate/non-core.
- **Node protocol extension**: optional feature (working name
  `build-runtime-v1`) negotiated alongside existing build features; messages
  are strict canonical JSON bounded/signed/tenant-trust bound/replay-protected:
  provision request/ack, attestation challenge/evidence, lifecycle state/
  heartbeat, cancel/drain/deprovision/reclaim, capacity/usage report (or usage
  via existing usage path). Mixed peers fail typed; no fallback to static
  builder assumptions for ephemeral operations. Ephemeral builders connect
  outbound (pull/claim mode) over Iroh with scoped enrollment/identity and
  explicit store/trust grants; no SSH/inbound listener/DHT. Provisioner adapter
  control channel is adapter-specific and policy/trust-bound (local daemon or
  outbound); no hidden listener in core.
- **Runtime image/source binding**: descriptor references a content-addressed
  runtime image/configuration digest (and optional provenance attestation);
  adapters must verify pin/digest before boot, unsupported/unverified image
  fails typed before capacity allocation (supply-chain honesty).
- **Scheduling hints contract**: hints are bounded/validated data with
  freshness/confidence; scheduler uses deterministic preferences/ordering
  given hints and existing candidate eligibility (`deterministic` in the
  sense of repeatable with same state/input; live hints not part of plan hash/
  lease equality). Cache/locality hints reuse existing availability-hint
  semantics/TTL; closure size uses store-path closure metadata when available
  or declared estimates marked estimated. No hint may override trust/platform/
  feature/quota/attestation eligibility or skip verification.
- **Cross-org grant descriptor**: extension of existing keyed grants with
  validated org/trust-domain identifiers, closure/source scope descriptors
  (open kind labels/content digests), attestation class, quotas/TTLs;
  unlisted/ambiguous grants fail closed (`build.quota_exceeded`/denied type).
  No policy-signing service/Identity provider in core; trust anchors/assertions
  come from existing identity/policy layers.

### State, consistency and idempotency

- **Provisioning lifecycle**: provisioning is idempotent by request hash/
  idempotency key; duplicate request returns existing record/state; conflicting
  request with same key fails typed. Persist `EphemeralBuilderRecord`
  write-ahead before acknowledging transitions; crash/restart reconciles
  records (resume provisioning/attestation/lease or mark orphan/reclaim)
  without duplicate capacity allocation. Provisioned capacity is bounded by
  campaign quotas/TTLs and expires/reclaims automatically on lease/campaign
  end or TTL; no unbounded credential/identity lifetimes.
- **Build state compatibility**: campaign/builder/lease state keeps existing
  single-writer/shared-lock and private state rules; any schema/version
  changes bump versions and reject old/incompatible state typed (migration
  notes), unless the new path is additive optional fields/descriptors that
  preserve existing static builder behavior. Existing campaign authority/epoch/
  fencing remains; provisioning/attestation metadata is part of campaign/
  builder state and resume validation (changed runtime/attestation policy
  causes typed resume mismatch).
- **Scheduling/fairness**: no global fair-share. Existing per-builder static
  grants/quota caps and one-slot idle-coordinator reservation remain; capacity
  hints influence ordering only among eligible candidates and respect
  per-grant/per-coordinator caps and global slots. Ephemeral capacity
  allocation is admitted through the same local authoritative admission
  (quota/slot/disk checks) plus attestation grant checks; no double booking/
  consensus. Coordinator-local retry/fairness limits are bounded and
  deterministic; any future fairness additions must not claim global fairness.
- **Stragglers/timeouts**: no speculative duplicate execution. Bounded lease/
  step timeouts and retries excluding tried builders/candidates follow
  existing campaign retry logic; an ephemeral builder failure/timeout triggers
  lease expiry/fencing, optional reschedule on another eligible builder and
  cleanup; `RebuildVerify` stays the only intentional duplicate execution.
  Slow-but-successful steps are not killed by heuristics without explicit
  configured timeout; limits documented.
- **Cleanup/quarantine/reclaim**: cancellation/drain propagates signed cancel
  to builder/lease; outputs withheld/quarantined on verification/attestation
  failure. Deprovision/reclaim releases slots, GC-root/store leases,
  publications, runtime resources and identity grants via idempotent adapter
  calls with timeouts/retries; cleanup receipts persisted/audited. If the
  provisioner/runtime is unreachable, record `orphaned`/terminal failure with
  bounded retry policy and operator-visible status; best-effort cleanup is
  stated honestly (no claim of guaranteed deletion of unreachable resources).
  Repeater/reaper is bounded, lock-protected, no unbounded retry storms.
- **Usage/metering**: usage events written to existing bounded usage sink/
  campaign state with deterministic per-(runtime, campaign, step, lease,
  attempt) idempotency keys; at-least-once export semantics with idempotent
  consumer contract; bounded buffers/retention; no secrets/tickets; no
  dependency on external billing service.

### Trust, security, policy, approvals and audit

- **Attestation and admission**: builders remain locally authoritative for
  lease admission (signature/peer/tenant/epoch/fencing/nonce/quotas/disk).
  Ephemeral builders additionally require valid runtime attestation matching
  coordinator policy (attestation class/measurement/image digest/identity
  binding); attestation is checked before ready/lease and revalidated on
  renewal/restart as configured. Missing/mismatch/quarantine fails closed
  (`build.attestation_failed`/`build.builder_untrusted`); no downgrade to
  unattested unless policy explicitly allows with recorded class.
- **Identity/bootstrap**: ephemeral builder identities are short-lived, scoped
  to tenant/trust domain/campaign/grant, obtained through signed provisioning
  over authenticated protocol or out-of-band enrollment material bound to the
  request; identity keys stored in runtime-private state, revoked/expired on
  reclaim; trust anchors/policy updates propagate through existing signed
  channels. No enrollment token values in plans/logs/events/audit.
- **Cross-org federation**: explicit grants/quotas per builder keyed by
  org/tenant/coordinator identity; signed leases bind tenant/trust domain and
  grant id; data/source scope policy controls which pinned closures may be
  provisioned to/served by a builder; no cross-org shared state; audit records
  grant id, tenant ids/descriptors, outcome, attestation class and usage
  metadata without secrets or full closure content. Revocation/removal of
  grant rejects new leases and cancels/drains according to policy; no
  consensus needed (builder local authority).
- **Runtime/provisioner supply chain**: runtime image/config must be pinned by
  digest and verified by adapter; optional provenance policy; provisioner
  adapter is privileged infrastructure, pinned/trusted/audited; no secret
  provisioning into build steps (existing invariant), descriptors carry secret
  references only; provisioning approvals per policy for cost/resource/
  cross-org actions.
- **Threat model**: malicious/compromised ephemeral builder (untrusted outputs
  mitigated by existing verification modes including `RebuildVerify`),
  spoofed attestation (attestor/TCB limits, policy classes, challenge/nonce),
  provisioner compromise/abuse (privileged adapter, quotas/approvals/audit),
  resource exhaustion/cost runaway (budgets/TTL/quota/slot/disk/preflight),
  orphaned resources/data remanence (reclaim/idempotent cleanup, honest
  limitations), cross-tenant data leakage through cache/store serving (explicit
  grants/trust/tenant-bound leases and serving scope), replay/fencing attacks
  (existing nonce/epoch/fencing/replay protections), metering manipulation
  (signed builder reports/audit, idempotency; metering for accounting not
  security-critical billing), supply-chain image tampering (digest pin +
  verification). Secrets never in descriptors/plans/leases/evidence/events/
  audit/logs.

### CLI, catalog, MCP and schemas

- Extend existing `build_*` read-only catalog/MCP operations
  (`build_builders`, `build_queue`, `build_leases`, `build_status`) with
  optional runtime/attestation/capacity/usage summary fields (bounded,
  secret-free) and add read-only runtime/provisioner status operation(s) as
  needed; provisioning/deprovisioning/admin operations are capability-gated
  CLI/daemon operations (policy/approval/audit classified), not shell/exec,
  and exposed via MCP only if catalog annotations/policy permit (read-only
  status definitely; mutating provisioning likely approval-gated/destructive
  with correct annotations or CLI/daemon-only). No new tool list; catalog
  remains single source; schema snapshots regenerated/committed; protocol
  schemas versioned.
- CLI `nod build`/`nod daemon` status includes ephemeral builder lifecycle/
  attestation/quota/usage summaries consistent with JSON snapshot and
  Prometheus metrics; envelope/exit codes follow existing contract; no secrets/
  tickets/capacity tokens printed.

### NixOS module and configuration

- Strict off-by-default extensions: `[build.provisioners.<id>]` descriptors
  (runtime kind/descriptor settings/executable paths, limits, attestation
  requirements, image refs), status/grant/TTL/cleanup-reaper settings under
  `[build]`; NixOS module options `nod.node.build.*` mirror them with open
  descriptors/packages, no hypervisor/cloud-specific options in core. Existing
  static builder config unchanged; module assertions apply identity/Iroh/
  store serving/trust preconditions to ephemeral builders like static ones.
- Unknown fields/relative durable paths/invalid descriptors/unbounded limits
  fail evaluation typed; module-eval fixtures cover options; runtime adapter
  configuration packages append to daemon PATH where appropriate like existing
  provider packages, or run as separate adapters outside core.

### Observability and errors

- Stable typed errors extending `build.*` and provisioning prefix (finalized
  in ADR): `build.runtime_unsupported`, `build.provision_failed`,
  `build.provision_denied`, `build.attestation_failed`,
  `build.capacity_denied`, `build.runtime_limit`, `build.cleanup_pending`,
  `build.orphan_reclaimed`/`build.cleanup_failed`; existing
  `build.quota_exceeded`/`build.slot_exhausted`/`build.verification_failed`
  reused. Details bounded/secret-free.
- Events for provision requested/started/attested/ready/failed/cancelled/
  quarantined/reclaimed/orphaned, attestation accepted/rejected, lease
  accept/cancel, provenance emitted, usage exported; metrics counters/gauges
  for provisioned/ready/leased/quarantined/orphaned builders, provisioning/
  attestation/reclaim latency, slots/quotas, usage counters with bounded
  labels (runtime/provisioner/attestation class ids; no secrets/tickets/
  high-cardinality ids). Audit signed entries for provisioning, attestation
  decisions, grant/quota changes, cross-org lease accept/deny, cancel/reclaim
  and cleanup receipts. Existing JSON daemon snapshot/Prometheus patterns
  extended where applicable.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof; no claims before
tests/docs/matrix updates.

### Slice 1 — Domain models, descriptors, scheduling hints and metering events

- Pure domain runtime/provisioner/attestation/capacity-hint/usage/federation
  grant types and descriptor validation; extension of scheduling candidate
  selection with advisory hints/limits; lifecycle state machine with fake
  provisioner/attestor adapters; deterministic plan/hash invariance tests.
- Proof: unit tests for descriptor validation/unknown kinds/secret-like
  metadata/bounds, hint freshness/eligibility never overriding trust/platform/
  feature/quota, quota/grant fail-closed, lifecycle transitions/idempotency;
  property tests for scheduler fairness bounds/determinism given hints and
  lifecycle state machine; existing build domain property tests remain green
  (plan hashes unchanged for existing static path); fuzz harness for
  descriptors/usage decode.
- Acceptance: existing static distributed build behavior/plan hashes
  unchanged; scheduling hints cannot bypass eligibility/verification or alter
  plan hash; usage events secret-free/idempotency-keyed; no global fairness/
  consensus claims.

### Slice 2 — Provisioner port, in-repo test adapter, protocol lifecycle and ephemeral builder worker

- `BuilderProvisionerPort`/attestor port + open descriptor registry; in-repo
  test provisioner/runtime adapter (non-vendor proof) provisioning a runtime-
  only builder worker with generated/short-lived identity, explicit store/
  trust grants and pull/claim connection over Iroh; optional node-protocol
  feature `build-runtime-v1` messages (provision/attest/lifecycle/cancel/
  deprovision/reclaim) with signed canonical codec/fuzz; persistent ephemeral
  builder records; clean cleanup/quarantine/reclaim logic and reaper.
- Proof: unit/integration tests for provision→attest→lease/build/result→
  deprovision lifecycle using real build graph campaign over in-process/real
  Iroh; duplicate/conflicting provision idempotency; crash/restart recovery
  and orphan tracking; cancellation/drain/timeout; failure injection for
  provisioner/adapter timeout, builder boot failure, lost ack, cleanup
  failure/unreachable provisioner (record orphan, bounded retry); protocol
  codec/fuzz/negotiation tests; VM/integration test with runtime-only builder
  fixture (no cloud) doing a real Nix build if resource-feasible, otherwise
  non-Nix adapter proof + VM protocol test.
- Acceptance: ephemeral builder can be provisioned/attested/used/reclaimed
  end-to-end over Iroh with same lease/fencing/result semantics; no SSH/
  listener/DHT; no leaked capacity on tested paths; unreachable cleanup honest
  and visible; mixed peers fail typed.

### Slice 3 — Attested scheduling, provenance emission and straggler/cancel/failure hardening

- Attestation policy classes/requirements in admission/scheduling; open
  attestor adapter contract + test attestor evidence; provenance emission
  binding output evidence/runtime attestation/descriptor/image digest into
  standard provenance statements (verifiable with provenance slice); scheduling
  with closure-size/cache-locality/trust hints bounded; retry/reschedule/
  cancel semantics without speculation; metrics/audit/usage integration.
- Proof: integration/failure-injection tests for attestation mismatch/missing/
  replay/expired, unattested rejection unless policy allows class, provenance
  verification on target (with provenance tests), cache/locality hint
  preference and no trust override; crash/restart during lease/attestation;
  cancel during provision/build/cleanup; VM test with attested test adapter
  and `RebuildVerify` mismatch quarantine/no activation; property tests for
  scheduling/slot invariants.
- Acceptance: policy-required attestation enforced fail-closed; accepted
  outputs carry verifiable provenance referencing builder runtime/attestation;
  no duplicate execution except `RebuildVerify`; timeouts/retries bounded;
  cleanup/cancel truthful.

### Slice 4 — Cross-org federation grants/quotas/audit, metering export and operations hardening

- Org/trust-domain/tenant-aware grants/quotas with source data-scope policy,
  tenant-bound signed leases, audit events, revocation/cancel/drain; metering
  usage export adapter contract (idempotent external consumer test double, no
  billing logic in core); documentation/limits/benchmark; optional non-core
  runtime/provisioner adapters (microVM/container) as separate packages with
  conformance fixtures if available.
- Proof: integration tests for two orgs/tenants sharing one builder with
  explicit grants/quotas, source-scope denial, cross-tenant lease/state
  isolation, grant revocation, quota fail-closed; failure injection for
  revocation race/attestation failure/cleanup failure; metering idempotency/
  ordering/buffer bounds tests; usage/audit verification; VM/integration
  federation test extension; documentation of static vs ephemeral limits and
  no global fair-share/consensus; benchmark baseline if warranted.
- Acceptance: cross-org grants/quotas/audit fail closed and isolate tenants;
  metering events exported without pricing/billing in core; optional adapters
  stay non-core/generic; limits (no global fair-share, best-effort cleanup,
  no straggler speculation) documented and tested; verification matrix
  updated.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Where ephemeral runtime adapters live | Open descriptor/port in core with one in-repo test adapter proving the boundary; real microVM/container/cloud provisioners as separate non-core packages/adapters. No hypervisor/cloud SDK in core. |
| Scheduling hints and duration prediction | Use deterministic/declared closure size, cache/locality hints, platform/features/trust/quotas only; duration estimates optional/advisory with confidence and excluded from plan hash; no ML/global prediction claims. |
| Fairness and stragglers | Keep per-builder static grants/quotas + one-slot reservation and coordinator-local bounded retry/fairness; explicitly no global fair-share/consensus and no speculative duplicate execution beyond `RebuildVerify`. |
| Cross-org confidentiality | Explicit per-grant org/tenant/source-closure scope and attestation class; signed tenant-bound leases; builders see inputs/outputs they build—no encrypted-computation claim; audit/revocation fail closed. |
| Attestation baseline and stronger classes | Baseline test/local measurement attestor adapter; real TPM/TEE/cloud attestors optional non-core adapters with policy-required classes; fail closed when requirement unsupported; no hardware guarantee claimed without tested adapter. |
| Provisioner trust/supply chain | Provisioner adapter runs privileged and must be pinned/trusted; runtime images/configs pinned by digest and verified before boot, optional provenance policy; no secret provisioning into steps. |
| Cleanup guarantees/orphans | Idempotent reclaim with durable records/receipts, bounded retries/reaper, operator-visible orphaned state; explicitly best-effort when provisioner or runtime is unreachable—no guaranteed deletion claim. |
| Metering semantics/pricing | At-least-once usage events with idempotency keys through existing usage sink/export port; no currency/price/billing/invoicing fields or logic in core; external control plane owns billing. |
| Protocol/state compatibility | New optional protocol feature/versioned ephemeral records; existing static builder protocol/state/plan hashes unchanged where possible; breaking changes require ADR + schema/state version bump + migration notes. |
| Cross-repo packaging/ownership of real provisioners | Defer external provisioner implementations/adapters to separate crates/projects; core defines contract + local proof adapter only; verify with non-vendor test adapter first. |
