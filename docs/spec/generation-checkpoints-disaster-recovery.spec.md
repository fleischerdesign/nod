# nod — Generation Checkpoints and Disaster Recovery Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-015](../adr/015-store-and-generations-management.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-032–040](../adr/032-adoption-of-existing-resources.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-075–079](../adr/075-unified-runtime-optional-gitops-workers.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [store and generations](store-and-generations-management.spec.md),
> [DAG dependency rollouts](dag-dependency-rollouts.spec.md),
> [GitOps rollout authority](gitops-rollout-state-and-authority.spec.md),
> [GitOps pull permits](gitops-pull-permits.spec.md),
> [integrations/provider v2](integrations-and-provider-protocol.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [approvals and state layout](approvals-and-state-layout.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [attested secrets](attested-secrets-workload-identity.spec.md),
> [SBOM/impact analysis](nix-sbom-and-impact-analysis.spec.md).

## Context and motivation

`nod` can activate/rollback NixOS generations, resume GitOps rollouts
semantically, recover interrupted activations/store pulls and roll back
integrations. What it cannot do is **restore a complete managed stack** to a
verified revision after loss or corruption:

- NixOS generations and closures are covered by activation/rollback and
  store-path distribution, but there is no checkpoint that binds a generation
  to its closure digest, declared/observed integration state and external
  application data.
- Application state outside NixOS (databases, volumes, files, object stores)
  is not captured/restored; snapshotting is delegated to external tools with
  no generic port, manifest, policy, retention or drill.
- There is no declarative **recovery plan** that converges hosts,
  integrations and state to a verified revision with ordering, verification,
  resumability and honest failure reporting.
- Automated **restore drills** are absent, so recovery paths are unproven.
- The roadmap records backup/recovery in the unstarted "next features (F5→F9)"
  track and explicitly keeps node installation, enrollment-token delivery and
  rescue of unreachable machines out of band.

The proposed direction is **generation checkpoints and disaster recovery**:
full-stack checkpoints over existing generation/closure/rollout/integration
foundations, open snapshot/restore/encryption/storage adapters, declarative
recovery plans, restore drills and an explicit boundary for dead-node rebuild
and out-of-band bootstrap.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **NixOS generations/rollback and GitOps rollout authority**
  ([store-and-generations-management.spec.md](store-and-generations-management.spec.md),
  [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md),
  ADR-015/076–079, ADR-085/087) remain the generation activation/rollback,
  plan hash, authority epoch/sequence, permit and resume machinery. Recovery
  composes generation activation/rollback through existing capabilities; it
  does not implement NixOS boot/generation semantics.
- **Core store-path distribution** (ADR-084) moves/verifies closures during
  restore; **GC-root leases/pins** retain closure paths for a checkpoint.
  Checkpoints reference verified closure digests and let store-path
  distribution materialize missing paths; they do not duplicate transfer.
- **Integrations/provider protocol v2** (ADR-088) provides declared desired/
  observed resources, ownership, conflict checks and `dependsOn` validation.
  ADR-088 §7 states that using `dependsOn` to couple integration runs with
  rollout/revision ordering is Phase B work; recovery ordering must integrate
  with that Phase B capability when available rather than claiming it exists
  today. Recovery captures integration desired-state revision/state references
  and uses existing integration apply/rollback operations.
- **State layout** ([approvals-and-state-layout.spec.md](approvals-and-state-layout.spec.md),
  ADR-060) defines private/shared directories, permissions and locks;
  checkpoint/restore metadata follows the same layout. Private keys/credentials
  are never put into checkpoints by default.
- **Identity/enrollment/trust** (ADR-064/068) governs node identity and
  re-enrollment; recovery respects authority/trust updates and does not
  reimplement enrollment or rescue.
- **Policy/approvals/audit** (ADR-051/060/061) govern checkpoint creation,
  restore, prune and drill operations; signed audit records outcomes.
- **Provenance/SBOM/secrets proposals** are optional inputs: provenance can
  gate restored closures; SBOM/impact can inform blast-radius/preflight;
  secret **values** are restored through
  [attested secrets](attested-secrets-workload-identity.spec.md) or the
  existing backend check/rekey path—never copied into checkpoint payloads.
- **Cache export** currently writes metadata/objects without an automated
  import path (see [cache-positioning.md](../architecture/cache-positioning.md));
  recovery relies on store-path distribution/pins and rebuildable cache
  indexes, not a cache backup/restore command.

Existing limits respected: no cross-node multi-writer state/consensus, no
public DHT/discovery, no SaaS/tenant/billing/IdP logic, no secrets in state/
logs/audit, one current schema with typed versioning, and out-of-band
lifecycle (installation/enrollment-token delivery/rescue) stays external.

## Goals and non-goals

### Goals

1. Define a signed, content-addressed **full-stack checkpoint** binding a
   NixOS generation/closure, node config/revision references, integration
   desired/observed state references and zero or more application-state
   snapshots (through open adapted descriptors) plus integrity/encryption
   metadata.
2. Provide declarative **recovery plans** that converge hosts, integrations
   and state to a verified revision with dependency ordering, preflight
   verification, idempotency, bounded concurrency, locks/authority, rollback
   checkpoints and honest final-state reporting.
3. Keep **snapshot/restore adapters open**: any database/volume/filesystem/
   object storage/application integrates through descriptor-driven ports, no
   hardcoded vendor/DB/cloud, with explicit consistency/quiesce semantics.
4. Provide **encryption and integrity** via open crypto/key-provider adapters,
   with keys external to checkpoints, verification before restore and explicit
   retention/rotation/escrow limits.
5. Support **automated restore drills** in isolated sandboxes/targets with
   verification reports and signed audit, without production side effects.
6. Define an honest **dead-node rebuild/re-enrollment boundary**: what nod can
   restore to a reachable/enrolled fresh node, what requires operator/out-of-
   band action, and how identity/trust continuity works.
7. Integrate with existing generations, store-path distribution, GitOps
   authority, integrations (including Phase B ordering when available),
   policy/approvals/audit and observability.

### Non-goals and limits

- Not a general-purpose backup product, deduplicating snapshot filesystem,
  database backup engine, VM/hypervisor snapshot manager or cloud DR service;
  snapshot content and consistency are adapter responsibilities.
- Not a distributed transaction/consensus system: "atomic convergence" means
  a defined per-component transactional restore plus a recovery-plan state
  machine that either reaches the verified revision or reports explicit
  failure/rollback state—no claim of global two-phase commit across hosts and
  external systems.
- Not bare-metal/out-of-band recovery: installing the node runtime,
  delivering enrollment tokens and rescuing unreachable machines remain
  external operator workflows. Nod can restore to a reachable/enrolled node;
  it cannot power on/reinstall hardware or recover keys/passwords that were
  only on a lost machine.
- No secret values in checkpoints by default; application snapshots may
  contain sensitive data and must be treated/encrypted/classified
  accordingly. No vault/KMS SDK or OIDC/SSO logic in core.
- No guaranteed RPO/RTO; adapters/operators declare consistency points and
  targets, and drills measure actual recovery.
- Not a cache backup/import feature; cache indexes remain rebuildable and
  store closures are restored via store-path distribution/GC pins.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names):

- **`CheckpointManifest`** — versioned canonical signed document: checkpoint
  id/name, created by actor/node/authority, timestamp, scope/selectors and
  source revision; per-node entries binding node id/tenant/trust-domain,
  NixOS generation id/date, closure digest/root/store path refs, node config
  revision hash, optional provenance refs; integration entries (names,
  desired-state revision/hash, observed-state/ownership/rollback refs, Phase B
  dependency ordering data if available); application-state snapshot entries
  (open adapter descriptor id/version, target/service identity, consistency
  mode `quiesced|crash_consistent|application_consistent`, snapshot content
  refs/digests/sizes, encryption descriptor, restore hooks); policy/approval
  references; schema/version and limits. No secret values or private keys;
  secret refs only where required for post-restore release.
- **`CheckpointPayload` / `SnapshotRef`** — content-addressed chunked
  encrypted object references with hashes, sizes and adapter metadata; chunks
  are bounded and verified before restore. Reuse generic content-addressed
  transfer/storage adapters (not Nix closure semantics) for opaque snapshot
  data; Nix closures remain on `store-path-v1`.
- **`RecoveryPlan`** — deterministic declarative DAG of recovery units
  (node generation activation, integration reconcile/apply/rollback,
  application snapshot restore, secret re-release, post-restore health/
  consistency checks) with `depends_on`, target scope, preconditions,
  verification criteria, rollback/compensation checkpoints, budgets/timeouts,
  authority/epoch and canonical `plan_hash` (separate from but compatible with
  GitOps/build plan hashes; binds checkpoint manifest digest, target set,
  ordering and policy).
- **`RecoveryRunState`** — per-unit state machine
  (`pending|preflight|restoring|verifying|converged|failed|rolled_back|
  skipped`), checkpoint/rollback refs, attempt/bounded retries, failure
  reasons, journal seq and final convergence status; never claims atomic
  global success unless all required units converged and verified.
- **`DrillDescriptor`/`DrillResult`** — checkpoint ref, isolated drill target
  descriptor (sandbox/namespace/test node scope; open kind), verification
  checks, time/budget, observed results and evidence; no production mutation.
- **`RestoreBoundary` / `ReenrollmentDescriptor`** — explicit statement of
  what can be restored automatically to a reachable node vs what requires
  operator action; target node identity binding, trust/authority update
  references and re-enrollment handoff metadata (no enrollment token values).
- Open descriptors for snapshot adapters (quiesce/snapshot/restore/verify
  hooks), storage backends, encryption/key-provider adapters, consistency
  modes, drill sandboxes and application state kinds.

Ports: `CheckpointStorePort` (content-addressed metadata/payload storage;
local/shared/external adapters), `SnapshotAdapterPort` (open per-application
snapshot/restore/verify implementation), `EncryptionPort`/`KeyProviderPort`
(authenticated encryption/decryption, key reference resolution, rotation/
rewrap; no key in checkpoint), `CheckpointPolicyPort`/`ApprovalPort`/`AuditPort`
(existing governance), `RecoveryExecutorPort` (reuses generation activation/
rollback, store pull/serve, integration apply/rollback, build/policy
capabilities), `RolloutAuthorityPort`/`LeasePort` (existing authority/lease
for cross-host plan if GitOps/coordinator drives it), `DrillPort` (isolated
target provisioning/verification via open adapter; production hosts excluded
by policy). Adapters: filesystem/local + Iroh remote store/metadata, test
snapshot adapters (filesystem/database fixture), encryption adapter (generic
AEAD via local key file/secret backend; external KMS adapter optional/
non-core), generation/store/integration operation adapters through existing
execution router.

### Open descriptors and protocol contracts

- **Checkpoint descriptor schema** is versioned/open for adapter kinds and
  application state kinds; strict unknown-field rejection, bounded
  collection/string limits, secret-like key rejection in metadata. Snapshot
  adapter descriptors declare capabilities (quiesce, pointer/copy snapshot,
  restore, verify, consistency modes, target service identity) and required
  privileges; unsupported capability/consistency requests fail typed.
- **Snapshot contents are opaque** to domain/core: adapters produce/consume
  payload chunks and metadata; core stores/transfers/encrypts/verifies and
  orchestrates ordering/policy. No database/vendor-specific fields in domain
  or application.
- **Protocol**: checkpoint metadata/snapshot chunk transfer can use existing
  generic opaque artifact/iroh-blobs or store-path distribution for closures;
  new node-protocol feature (working name `checkpoint-v1`) only for bounded
  signed checkpoint/restore/status control messages between node/coordinator/
  authority, negotiated and typed-refused on mixed peers. No SSH/inbound TCP
  listener/DHT. Reuse strict canonical JSON, tenant/trust binding, replay
  protection and expiry.
- **Recovery plan hash**: canonical over checkpoint digest, target scope,
  ordered units/adapters/versions, policy/approval requirements, budget and
  authority; timestamps/live state excluded. Approvals bind plan hash;
  changed plan requires re-plan/re-approval. Existing GitOps plan hashes
  remain for normal rollouts; recovery may invoke GitOps/pull-permit
  operations with their own hashes as units.
- **Encryption descriptor**: versioned algorithm-id/format descriptor (open
  adapter; authenticated encryption required), key reference id, rewrap/rotate
  policy; manifest/checkpoint signatures bind ciphertext digests so swapping
  ciphertext fails verification. No custom crypto in domain; implementations
  in infrastructure/adapters using vetted libraries; key material never in
  descriptors/checkpoints.
- **External adapters** (object storage, KMS, DB snapshot tools) are
  descriptor-configured non-core adapters; live compatibility claims only
  with tests.

### State, consistency and idempotency

- **Checkpoint consistency**: capture starts with preflight (trust/target/
  adapter availability, disk/storage space, closure/pin verification) and an
  explicit per-adapter consistency mode. Quiesce/snapshot/restore hooks are
  adapter calls with timeouts; if quiesce is unsupported the checkpoint
  records crash-consistent/best-effort status, never claiming application
  consistency. Snapshot capture is ordered relative to host/integration
  changes (or requires quiescent/prepared state); capture failure aborts with
  no partial valid checkpoint (incomplete payloads temp/TTL cleaned).
- **Checkpoint immutability/verification**: signed manifest + content-
  addressed encrypted chunks; restore verifies signatures/trust, schema
  version, digests/sizes, decryption/authentication and adapter metadata
  before making changes; any mismatch fails closed/quarantines. No partial
  restore reported as success.
- **Restore ordering/idempotency**: recovery plan executes a DAG with bounded
  parallelism per host/unit and existing locks (`deploy.lock`, sync/locks per
  target/owner) and authority/epoch where used. Each unit has a deterministic
  unit id/operation and idempotency key; resume/re-run revalidates checkpoint
  digest, plan hash, authority/approvals and observed state, reuses existing
  store-path idempotency/deployment/rollout state, and never assumes a unit
  succeeded without its recorded verification. Already-converged components
  are detected/skipped where safe.
- **Convergence and rollback**: before destructive restore units capture a
  pre-restore safety checkpoint (existing generation/closure + adapter
  snapshot where supported) so a failed unit can roll back through existing
  generation/integration rollback or adapter restore. Global failure reports
  which units converged/rolled back/failed; operators can re-plan from the
  failure state (resume where safe). No silent global rollback claim.
- **Atomicity honesty**: NixOS activation/rollback and integration apply each
  have their own transactional/semantic contract; external application state
  restore is adapter-defined. "Atomic convergence" in this specification means
  the recovery plan reaches `converged` only when every required unit has
  been restored and verified to the checkpoint's verified revision; otherwise
  it ends `failed` with explicit rollback/convergence state. No distributed
  two-phase commit/consensus is claimed.
- **State layout**: checkpoint manifests/indexes in shared non-secret state
  (or adapter storage) with strict permissions/locks/atomic writes; temporary
  payloads bounded/TTL-cleaned; restore journals/run state versioned; private
  key references stay in private state/secret backend. Retention/prune
  explicit and approval-gated for destructive deletion; pins/GC roots keep
  referenced Nix closures alive while a checkpoint is retained. No cross-node
  multi-writer shared state—authority/coordinator owns run writes or per-node
  state is separate.
- **Compatibility**: checkpoint/recovery schema versions are explicit;
  restoring into incompatible node config/state/Nix schema or missing adapter
  version fails typed; conversions are explicit adapters/operator actions, no
  silent migration.

### Trust, security, policy, approvals and audit

- **Authorization**: checkpoint create/list/show/verify/drill/restore/prune
  are policy-classified capabilities/operations; restore/prune/destructive
  drill targets require approvals per policy, plan-hash binding and TTL.
  Authority/tenant/trust-domain binding enforced; restore cannot expand
  target scope beyond approved plan; least privilege with existing policy
  conjunction. Roles/labels not grants.
- **Integrity/encryption**: checkpoints signed by creating node/authority
  (existing keys/trust), encrypted via adapter for confidentiality; key
  references resolved from secret backend/private state, never stored in
  checkpoint/manifest/reports/audit. Key rotation/rewrap supported via
  descriptor; lost key means checkpoint unrecoverable—escrow/backup is
  out-of-band and documented. Integrity verification happens before restore
  and before serving checkpoint payloads. Untrusted storage/transport is
  assumed (Iroh/QUIC and payload encryption/signatures).
- **Threat model**: tampered/corrupt checkpoint or snapshot, wrong encryption
  key/rollback to malicious snapshot, compromised storage/adapter, malicious
  snapshot content in application restore (adapter executes restore hooks),
  secret leakage through snapshot or logs, unauthorized restore/prune,
  downgrade to old/insecure schema, replay of old recovery plans/approvals,
  target identity spoofing, adapter supply chain. Mitigations: signed
  manifest/plan hash/approvals/authority epochs, AEAD/integrity checks,
  strict schema/adapters pinned/trusted, policy/audit, output redaction,
  typed errors, bounded adapters, plan/approval expiry, revocation/trust
  rules. Honest limits: snapshots may contain sensitive data—encryption/
  access control/redaction are mandatory defaults; adapter compromises are
  in TCB; nodes with root can access restored data.
- **Secrets**: never store secret values in checkpoint manifests/payloads by
  core; application snapshots may contain secrets—treat all payloads as
  sensitive (encrypt by default) and document classification; after restore,
  secret leases are re-issued through
  [attested secrets](attested-secrets-workload-identity.spec.md) or existing
  backend decrypt/check/rekey, not copied from checkpoint. Audit/events/logs
  carry ids/digests/status only.
- **Identity/trust boundary**: restoring a node does **not** restore its
  private identity key by default; a new/re-enrolled node gets identity via
  existing enrollment/rotation workflows with explicit operator/authority
  trust updates. If a key backup/restore exists it is an explicit operator
  workflow outside checkpoint core, recorded in audit. A dead node's return
  requires bootstrap/install/enrollment-token delivery out of band; nod only
  acts after the node is reachable/enrolled.
- **Policy hooks**: optional provenance requirement for closures restored
  (from [supply-chain provenance](supply-chain-provenance.spec.md)); optional
  SBOM/impact preflight; policy may require drill evidence maturity before
  restore of production scopes (recommended default: warn/require configurable).

### CLI, catalog, MCP and schemas

- Proposed catalog operations (working names; finalized in ADR):
  read-only checkpoint list/status/show/verify and recovery status/plan
  inspection; mutating checkpoint create, recovery plan/apply/restore/cancel,
  drill run, prune (approval-gated where destructive). MCP exposes read-only
  inspection/planning normally; restore/prune/drill as approval-gated catalog
  operations with destructive/open-world annotations or CLI/daemon-only if
  policy prefers—never shell/exec/SSH/repl and never secret values.
  `application/catalog.rs` remains single source; schemas/envelopes/exit
  codes follow existing contract; schema snapshots committed.
- CLI supports offline verification of checkpoint manifests/bundles (signature/
  integrity/encryption-key availability check without restore) and explicit
  `--json` outputs; dry-run recovery plan shows units/ordering/rollback/
  verification without side effects. Destructive operations require
  explicit flags/approval ids following existing patterns.
- Capability descriptors advertise `checkpoint.*`/`recovery.*` capabilities
  with nix/store/network/precondition feature labels as applicable (open
  lists); capability fallback/unsupported errors typed. No parallel tool list.

### NixOS module and configuration

- Strict off-by-default node config sections (working names `[checkpoints]`
  / `[recovery]`) and matching `nod.node.checkpoints`/`nod.node.recovery`
  module options: enabled capability presets, checkpoint store adapter
  descriptor(s), snapshot adapter descriptors, encryption/key-provider
  descriptor references, retention/pin policy, drill target descriptors,
  limits, lease/restore policy references. No vendor/vault/cloud-specific
  options; adapters configured by descriptors/packages like provider adapters.
- Module renders ordinary node config and optional unit/systemd details for
  workloads being snapshotted only via adapter descriptors; no secret values
  in Nix store/config. Unknown fields/relative durable paths/invalid
  combinations (for example restore enabled without policy/encryption) fail
  evaluation typed. Module-eval fixtures cover options.

### Observability and errors

- Stable typed errors (`checkpoint.*`/`recovery.*` working codes):
  `checkpoint.invalid`, `checkpoint.verify_failed`, `checkpoint.unavailable`,
  `snapshot.adapter_unavailable`, `snapshot.unsupported`,
  `encryption.key_unavailable`, `recovery.plan_stale`, `recovery.denied`,
  `recovery.precondition`, `recovery.unit_failed`, `recovery.resume_mismatch`,
  `recovery.limit`, `drill.failed`; bounded secret-free details, no key
  material/snapshot content.
- Events for checkpoint created/verified/pruned, snapshot start/finish,
  recovery unit transitions, verification results, rollback, drill result and
  policy denial; metrics counters/gauges for checkpoint sizes/age/retention,
  restore duration buckets, units converged/failed/rolled back, drill
  success/failure. Bounded labels (adapter id/kind, checkpoint id hash,
  tenant-safe ids); no secret/high-cardinality labels. Audit signed entries
  for create/restore/prune/drill/rollback and approvals; correlation/run ids
  via existing fields.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof; no
implementation claim before checks pass and docs/schemas are synchronized.

### Slice 1 — Checkpoint/recovery domain model, adapters contract and encryption

- Pure domain checkpoint manifest/recovery plan/unit state machine/plan hash,
  open descriptor validation, fake snapshot/storage/encryption/key-provider
  adapters, integrity/encryption verification pipeline (no NixOS mutation).
- Proof: unit tests for manifest canonical/sign/verify, schema/descriptor
  bounds/secret-like rejection, plan DAG/hash determinism and sensitivity,
  state transitions, idempotency/preconditions, encryption roundtrip/tamper
  (with test AEAD), key-unavailable typed failures; property tests for
  manifest/plan invariants and state machine; fuzz harness for checkpoint/
  plan decode; serialization tests with sentinel secrets asserting no secret
  fields in manifests/metadata.
- Acceptance: deterministic plan hash, tamper/decryption failure detected
  before restore, unsupported adapter/consistency fails typed, no secret/key
  material in checkpoints/state/reports.

### Slice 2 — Single-node full-stack checkpoint/restore for generation + closure + one snapshot adapter

- Capture/restore NixOS generation/closure via existing generation/store-path
  distribution/GC pins plus one test snapshot adapter (filesystem/database
  fixture with quiesce/snapshot/restore/verify); signed/encrypted checkpoint
  store local; pre-restore safety checkpoint; single-node recovery run state/
  journal and verification; approval-gated restore and audit/events; NixOS
  options/CLI/catalog read-only status.
- Proof: integration tests for capture/verify/restore/prune, corruption/
  missing chunk/wrong key/unsupported schema, crash/resume between restore
  units, disk/storage full, lock contention; VM test (NixOS) restoring a
  generation + filesystem/DB fixture to a prior verified state after a bad
  change, verifying health/generation/app data checks and audit; existing
  `vm-*` generation/rollback/build tests remain green.
- Acceptance: restore verifies integrity/trust/decryption before mutation;
  failed restore leaves honest unit state and recoverable safety checkpoint;
  no secret values in checkpoint/manifest/audit/logs; single-node recovery
  converges to verified revision or fails explicitly.

### Slice 3 — Declarative cross-host recovery plans, integrations and restore drills

- Recovery plan DAG across hosts/integrations/app adapters using existing
  coordinator/authority/plan-hash/locks/idempotency; integration state/
  desired references and rollback operations; Phase B ordering integration
  point documented/implemented as dependency data if available; isolated
  restore drills (sandbox target descriptor/adapter) with verification
  reports/audit; multi-adapter snapshot fixtures.
- Proof: domain property/model tests for plan ordering/idempotency/authority;
  integration tests with two nodes + coordinator over Iroh and fake snapshot
  adapters; failure injection for node offline during restore, authority
  epoch change/plan mismatch, integration conflict, adapter timeout, partial
  convergence/resume; VM test for cross-host recovery and drill (isolated
  scope); tests proving drill has no production side effects and approval/
  audit linkage; schema/config/module tests.
- Acceptance: cross-host plan binds authority/plan hash/approvals and never
  claims global atomicity beyond verified convergence; drills execute in
  isolation and report honest results; integration ordering behavior matches
  implemented Phase B capability (or is explicitly declared/validated in
  plan until then); rollback/convergence state truthful.

### Slice 4 — External adapters, retention/rotation, dead-node boundary and operations docs

- Optional non-core snapshot storage/encryption/KMS/DB/object adapters with
  conformance fixtures; retention/GC pinning and prune approvals; key
  rotation/rewrap; export/import offline bundles; documented/tested dead-node
  rebuild/re-enrollment workflow boundary (fresh node reachable/enrolled then
  restore; out-of-band bootstrap documented); readiness/drill scheduling
  policy.
- Proof: adapter conformance tests offline (no real cloud required) and
  failure injection for adapter unavailable/malformed; key rotation/rewrap
  and old-key unavailability tests; retention/GC tests confirming pinned
  closures survive and pruned checkpoints reject restore typed; VM/integration
  test of fresh-node restore flow from external checkpoint store including
  re-enrollment/authority update boundary; docs verification matrix updated;
  any external system claim only after live tests recorded.
- Acceptance: core remains vendor-neutral with open adapters; key loss/
  out-of-band limitation documented and tested as typed failure; fresh-node
  recovery works only after enrollment/bootstrap with explicit audit/trust;
  no secrets in checkpoint/state; limits recorded.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Meaning of "atomic convergence" across hosts/apps | Per-component transactional restore (existing generation/integration contracts + adapter restore) coordinated by a DAG state machine that ends `converged` only when all required units verify, otherwise explicit `failed` + rollback state. No distributed 2PC/consensus claim. |
| RPO/RTO and application consistency | Declared per snapshot adapter/consistency mode and measured by drills; no universal guarantee. Quiesce/snapshot hooks required for application-consistent snapshots; otherwise label crash-consistent/best-effort honestly. |
| Encryption/key custody | Encrypt all checkpoint payloads by default through open AEAD/key-provider adapter; keys live in secret backend/private state/external KMS adapter, never in checkpoint; key escrow/backup/rotation is operator/out-of-band policy; lost key = unrecoverable (documented). |
| Secrets in application snapshots | Core excludes secret values but external snapshots may contain them: treat snapshots as sensitive, encrypt by default, allow adapter redaction/classification; post-restore secret release via runtime secrets path, not checkpoint. |
| Dead-node identity continuity | Do not restore node private identity keys from checkpoints by default; fresh node installs/enrolls out of band then is authorized to restore. If key backup exists it is an explicit operator workflow with audit; recommend distinct keys per node and authority-controlled trust update. |
| Out-of-band boundary | Keep node installation, enrollment-token delivery and rescue of unreachable machines external; recovery UI/docs state required steps and what nod cannot do; drills should include a fresh-node path where feasible. |
| Integration ordering dependency on ADR-088 Phase B | Recovery plan carries declared dependency data and integrates with Phase B rollout/revision coupling when implemented; until then plans validate ordering explicitly and do not claim runtime `dependsOn` coupling exists. |
| Snapshot storage model/adapters | Core provides local/shared/daemon+remote adapter contract and opaque chunk handling; external object storage/database/volume tools are non-core adapters; no built-in database/cloud backup implementation. |
| Drill isolation and production safety | Drills must target explicitly configured isolated sandbox/namespace/test-node scopes with no production target selector; policy may require successful drill evidence before production restore warnings/approvals; no automatic production restore as a drill. |
| Compatibility/migration | Versioned checkpoint/plan/schema; incompatible restore fails typed; conversion adapters explicit; no silent migration or fallback to old formats. |
| F5→F9 backup/recovery track scope | Confirm whether checkpoint/DR is the F5–F9 backup/recovery item or extends it; roadmap status stays unchanged until an ADR is accepted. |
