# nod — Offline and Air-Gapped Operations Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [ADR-015](../adr/015-store-and-generations-management.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-075–079](../adr/075-unified-runtime-optional-gitops-workers.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-085](../adr/085-restart-safe-activation-and-stale-rollout-recovery.md),
> [ADR-086](../adr/086-failed-store-path-pull-journal-retry.md),
> [ADR-087](../adr/087-bounded-shutdown-persistent-activation-and-resumed-rollout.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [GitOps pull permits](gitops-pull-permits.spec.md),
> [GitOps rollout state/authority](gitops-rollout-state-and-authority.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [coordinator authority/leases](coordinator-authority-and-harness.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [flake input mirror and registry](flake-input-mirror-and-registry.spec.md),
> [distributed evaluation cache](distributed-eval-cache.spec.md),
> [generation checkpoints and DR](generation-checkpoints-disaster-recovery.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [attested secrets and workload identity](attested-secrets-workload-identity.spec.md),
> [hardware/node attestation](hardware-node-attestation.spec.md),
> [trust domains and delegation](trust-domains-and-delegation.spec.md),
> [pre-rollout verification environments](pre-rollout-verification-environments.spec.md),
> [nix-update automation](nix-update-automation.spec.md).

## Context and motivation

`nod` already has several offline-ish primitives: GitOps pull permits with
authority epoch/sequence and offline target retry/queue (ADR-078/079,
[gitops-pull-permits.spec.md](gitops-pull-permits.spec.md),
[coordinator-authority-and-harness.spec.md](coordinator-authority-and-harness.spec.md)),
store-path distribution with retry/journal tracking (ADR-084/086), signed audit
forwarding with offline buffering (ADR-061), and state persistence across
restarts (ADR-085/087). What is missing is a complete **offline/air-gapped
operating model**:

- operators cannot exchange a signed, verified **update/recovery bundle**
  carrying pinned source/revision, flake inputs, closures, desired state,
  policy, authority/leases metadata and optional evidence over sneakernet or
  explicit peering;
- disconnected sites lack an explicit reconciliation semantic: which actions
  are permitted offline, for how long, with what authority/leases, and how
  conflicts are refused rather than merged;
- audit/evidence generated offline has no unified bounded spool/export/import
  and eventual sync with conflict-free ordering guarantees;
- there is no honest statement that offline operation does not become a
  multi-writer/CRDT sync system or require public DHT/discovery.

The proposed direction is **offline and air-gapped operations**: signed
update/recovery bundles (composing source snapshots, flake inputs, closures,
desired state, policy and leases/authority metadata), explicit
export/import/sneakernet or explicit Iroh peering, offline-first
reconciliation within granted authority/lease windows with typed conflict
refusal, bounded audit/evidence spooling and eventual sync,
verification/revocation/rollback, and bounded retention—respecting no public
discovery, no explicit-grant model changes and existing GitOps authority/pull
permit semantics.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **GitOps pull permits, authority epochs and desired-state queue**
  (ADR-075–079, [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md),
  [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md),
  [coordinator-authority-and-harness.spec.md](coordinator-authority-and-harness.spec.md))
  remain the signed permit verification, single authority per host/scope,
  monotonic epoch/sequence, persisted rollout state and coordinator offline
  queue. Offline bundles carry signed permits/desired state/authority metadata
  and feed those existing verification paths; they do not add a second rollout
  engine, permit format or authority model.
- **Store-path distribution** (ADR-084/086,
  [store-path-distribution.spec.md](store-path-distribution.spec.md)) remains
  the verified closure/manifest/chunk transfer and GC-root pin mechanism.
  Offline bundles either reference closure digests/sources (verified/seedable
  from existing peers/store) or carry store-path manifests/chunks for
  air-gapped import through the same verification code; no new store format/
  import path or Nix store bypass.
- **Flake input mirror and evaluation cache** (proposed) provide pinned source
  bundles and content-addressed evaluation data; offline update/recovery
  bundles include/reference these manifests/digests rather than defining
  another source snapshot format. No duplicate source lock handling.
- **Generation checkpoints and DR** (proposed) own checkpoint/restore of
  generations/integrations/state; recovery bundles carry signed checkpoint
  manifests/references/closures and restore flows invoke that direction, not a
  parallel backup format. Secrets never travel in bundles (references only).
- **Supply-chain provenance, hardware attestation, pre-rollout verification**
  (proposed) produce signed evidence/attestations/verification results; offline
  bundles can transport their content-addressed evidence/trust updates and
  consumers verify via those directions' rules, not a new trust/evidence model.
- **Signed audit chain and forwarding** (ADR-061,
  [signed-audit-chain.spec.md](signed-audit-chain.spec.md)) remain the
  per-node hash-chained signed audit log and bounded forward outbox with offline
  buffering. Offline spooling extends the same outbox/evidence export concept
  with explicit bounded quotas/fail-closed behavior and bundle import/export
  receipts; it does not merge/rewrite audit chains or add a second audit log.
- **Node protocol/Iroh/identity** (ADR-064/065): peering uses explicit tickets/
  grants and the existing node protocol optional feature negotiation; no
  public DHT/mDNS/discovery, no SSH, no new inbound listener, no implicit trust.
- **Trust domains and delegation** (proposed) scope authority/leases/grants/
  trust updates across organisations and define expiry/revocation semantics;
  offline operations consume domain-scoped grants/trust bundles, no new tenancy
  model.
- **Policy/approvals/state** (ADR-051/060): bundle import/export, offline
  actions and overrides are policy/approval/audit controlled; state follows
  private/shared layout.

Existing limits preserved: no public discovery/DHT/mDNS, no consensus/CRDT/
multi-writer reconciliation, no inbound listener/SSH, no hosted service
requirement, no secrets/credentials/private keys in bundles/state/logs/audit,
one current schema with typed refusal, no claimed clock/order perfection, and
honest offline expiry/freshness limits.

## Goals and non-goals

### Goals

1. Define canonical, signed, content-addressed **offline bundles** with open
   validated kinds (at least update and recovery; extensible evidence/trust
   bundles) carrying or referencing source snapshots/flake inputs, store
   closures, desired state/plans/pull permits, policy snapshots, authority/
   lease/grant metadata, trust anchors/revocations and optional evidence.
2. Support **export/import over sneakernet/removable media/directory** and
   explicit **Iroh peering/sync** under explicit tickets/grants; import
   verifies signatures/bindings/digests/trust/revocation/freshness and applies
   atomically through existing paths.
3. Define **offline-first reconciliation** strictly within granted authority/
   lease windows: actions offline are allowed only when existing permits/
   leases/authority epochs are valid and unexpired; no new authority grants
   while disconnected; expired authority/leases fail closed typed.
4. Provide **explicit conflict refusal** on reconnect/import/export: divergent
   plans/desired state/rollout epochs/lease conflicts are detected and refused
   typed for operator resolution—no CRDT/merge/multi-writer consensus ever
   claimed or implemented.
5. Provide bounded **audit/evidence spooling and eventual sync**: local
   signed audit/evidence continue offline in bounded spools, sync when
   connectivity/import allows, with dedupe/receipts/verification and fail-closed
   behavior when spool limits/required audit are exceeded—no silent drops or
   history rewriting.
6. Define **verification, revocation, rollback and retention** limits: signed
   trust updates/revocations monotonic by epoch, stale/failed bundles
   quarantined, rollback via existing generation/rollout/checkpoint paths,
   bounded bundle/spool/storage retention and preflight.
7. Keep all remote behavior explicit/granted over existing transports; no
   public discovery/DHT, no new listener; integrate with GitOps pull permits/
   authority/desired-state queue and trust domains without duplicating them.

### Non-goals and limits

- Not a CRDT, distributed consensus, multi-writer sync engine, merge tool or
  global ordering system; one authority per host/scope and existing epoch/
  sequence rules remain; conflicts are refused, never auto-merged.
- Not a new transport/discovery mechanism: no public DHT/mDNS/relays beyond
  existing configured Iroh/self-hosted relays, no SSH, no new inbound listener;
  sneakernet/removable media is an external port adapter with all its physical/
  supply-chain risks documented.
- Not a secret delivery/storage system: bundles never carry secret values/
  private keys/credentials by default; secrets remain with existing backend/
  attested-secrets/offline-provisioned paths and are referenced by name/id.
- Not a background Internet sync service/SaaS or multi-tenant control plane;
  no hosted broker/queue.
- No guarantee that offline sites cannot diverge operationally or that
  conflicts are always detectable (clock skew, lost bundles, manual edits);
  when detected they are refused typed and need operator action. Expiry relies
  on a reasonably trusted local clock/TTL policy; document clock-trust limits.
- Not a replacement for existing backup/checkpoint/DR, store distribution,
  flake mirror, audit chain or permit formats; bundles compose them.
- No unbounded bundles/spools/retention/retries; no claim that physical media
  or offline laptops are uncompromised; physical/out-of-band trust boundary is
  explicit.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G12 (verify before effect), G6 (least authority/policy/audit), G11
(state layout) and G13 (honest limits) are central.

### Domain model and ports

Pure domain types (working names):

- **`OfflineBundleManifest`** — canonical signed/versioned manifest:
  `bundle_version`, unique bundle id/digest (content-addressed over manifest+
  payload refs), `bundle_kind` open validated descriptor (core kinds update/
  recovery/evidence-trust), target/scope descriptors (fleet/target/domain/
  tenant), authority/issuer identity + signer key id + signatures, created_at/
  expiry metadata (informational vs authoritative epochs), policy/desired-state
  revision/epoch/sequence and `plan_hash` bindings, entry list (bounded count)
  of **bundle entries** with kind/schema descriptors, digests, sizes, optional
  inline bounded metadata and content-addressed object refs (source/input
  bundles, store closure refs/manifests/chunks, policy snapshot, pull permits/
  desired-state documents, trust anchors/revocations, optional provenance/
  attestation/verification evidence/checkpoint manifests), required/optional
  flags, limits and compatibility/version descriptors. No secret values/keys/
  credentials.
- **`OfflineBundleEntry`** — typed reference to an object/manifest owned by
  another component (flake-input-mirror source bundle, store-path manifests/
  chunks, GitOps plan/permit/authority doc, policy snapshot, trust/revocation
  list, evidence envelope, checkpoint manifest); core validates entry schema
  binding/digest; object-specific validation delegated to the owning module.
- **`OfflineImportPlan`** — deterministic verification/apply plan over a
  bundle: verified/ignored/rejected entries, intended effects and conflicts
  against local state (authority epoch/sequence, existing permits/older bundles,
  revision/plan hash, trust-store/revocation epoch, storage limits), required
  approvals, backup/rollback actions; applying is atomic per policy stage (no
  partial authority/desired-state switch).
- **`OfflineReconciliationState`** — bounded local state: applied bundle ids/
  digests/epochs, latest authority/trust/revocation/destre state references,
  pending outbound audit/evidence spool refs, last import result/receipts,
  conflict/quarantine records; versioned, persisted atomic, rebuildable indexes.
- **`OfflinePolicy`** — enablement/transport modes (filesystem/removable/Iroh
  peering), allowed bundle kinds/signers/domains, offline authority/lease
  usage window rules (hard expiry), requirements for trust/revocation epochs,
  export/import approval requirements, spool quotas/retention, limits/rate,
  conflict policy (always refuse; operator workflow), audit requirements.
- **`SpoolRecord/Receipt`** — bounded signed audit/evidence item/export
  receipt: node id, sequence/id, content digest, kind, created_at, export/
  import batch id, acknowledgement/receipt signatures; dedupe by digest/id;
  no secrets.
- **`OfflineConflict`** — typed conflict descriptor: kind (stale/divergent
  authority epoch/sequence, conflicting desired state/plan hash, lease/approval
  conflict, trust/revocation epoch rollback, bundle signer/domain mismatch,
  duplicate/ambiguous bundle id, capacity/retention), subjects/digests/epochs,
  safe details/remediation hint (no auto-merge).

Ports:

- `BundlePorterPort` — export/import bundle directory/archive/removable media
  adapter and optional Iroh peering adapter; bounded read/write, path traversal
  refusal, fsync/atomic staging, progress/cancel; no shell.
- `OfflineBundleStorePort` — content-addressed bounded storage for bundle
  manifests/objects/imports with retention/GC/verification, reusing generic
  artifact/store-path/evidence stores where object types belong to them.
- `BundleEntryValidatorPort` — per-entry-kind validation through owning
  components (input mirror, store-path, GitOps permits/plan/authority, policy,
  trust/revocation, provenance/attestation/verification/checkpoint); core
  orchestrates and binds scope/epoch.
- `OfflineReconcilerPort` — apply verified desired state/authority/leases/
  trust updates/imported evidence through existing application services;
  never bypasses policy/authority verification.
- `AuditEvidenceSpoolPort` — local durable bounded spool for outbound audit/
  evidence exports/imports with receipts, quota/preflight, fail-closed
  semantics and sync adapter; reuses existing audit forwarding/evidence store
  where possible.
- Existing policy/approval/audit/identity/trust/authority/rollout/store/clock
  ports; node protocol optional peering messages; existing pull permits.
- `OfflineClockPolicy`/clock adapter boundary: uses local trusted time for
  expiry/TTL with documented skew/limits; authority epochs/sequences remain
  primary order.

### Open descriptors and protocol contracts

- **Bundle kinds/entries/transports are open validated descriptors.** Core owns
  the canonical manifest/envelope, verification ordering and conflict refusal;
  entry payload schemas/validators are open and delegated to owning specs/
  adapters. Unknown bundle/entry kinds fail typed unless explicitly optional
  and ignored under policy (ignored never silently treated as applied);
  unknown fields rejected; secret-like keys refused. No vendor backup/media/
  transfer format in core.
- **Verification order** (deterministic and fail-closed): envelope/schema/
  limits → signature/trust/domain/signer allowlist → content digests/entry
  bindings → scope/target/plan/revision match → authority/epoch/sequence
  freshness vs local state → trust/revocation epoch monotonicity → policy/
  approvals → entry-specific verification (store-path manifests/closures/input
  bundles/evidence/permit docs) → conflict detection → atomic staging/apply.
  Any required failure quarantines/rejects the bundle typed with no partial
  authority/desired-state/trust update.
- **Peering protocol**: optional node-protocol feature (working name
  `offline-bundle-v1`) negotiated with explicit configured peers/tickets and
  grants; messages announce bundle digests/refs, request/transfer bounded
  chunks through existing artifact/store-path transports, deliver receipts.
  No public DHT/mDNS/discovery, no relay assumptions beyond configured Iroh/
  self-hosted relays, no new inbound listener/SSH. Sneakernet/directory media
  adapter and archive format are explicit adapter descriptors (default simple
  bounded directory/manifest; optional archive/compression adapters, no claim
  of xz/bzip2).
- **Authority/lease semantics contract**: offline actions never mint new
  authority/leases; they may use existing signed pull permits/leases/grants
  only until their hard expiry and within epoch/sequence/subject limits.
  Bundles can carry pre-issued permits/authority/leases/grant metadata for an
  authorized offline window (issued online or by an offline-capable authority
  policy); import/export never extends/rewrites expiry/epoch/scope. Reconnect/
  import applies only monotonic newer authority/trust state and refuses stale/
  conflicting updates.
- **Conflict refusal contract**: no merging of divergent desired state,
  plans, authority epochs or lease holders. On conflict, import/apply refuses
  typed (`offline.conflict`), keeps prior state unchanged, records conflict,
  and requires operator to export/apply a new authoritative update; no
  last-writer-wins, clock-wins or CRDT semantics. Same-digest identical bundle
  is idempotent no-op.

### State, consistency and idempotency

- **Bundle import idempotency/atomicity**: bundle digest/id dedupe; identical
  re-import is a no-op with receipt; same id/different digest fails typed.
  Stage all required objects in quarantine/staging, verify, then apply via
  existing atomic state switches/permits; on failure discard staged data and
  preserve prior state. Indexes/import records are bounded/rebuildable and
  content-addressed.
- **Offline reconciliation**: local state advances only via verified imported
  authority/trust/desired-state documents and existing pull permits. A target
  can activate/rollout only with valid unexpired authority/permit; when
  authority/lease expires offline, new activations/privileged actions fail
  closed typed; already active generation keeps running (no automatic rollback
  on expiry unless policy requires a local safe-state/rollback action). Pending
  outbound requests (desired-state/approval/evidence) queue locally bounded and
  sync later; they grant no authority.
- **Spooling/eventual sync**: signed audit entries are produced locally with
  existing node audit chain/sequence; outbound spool batches entries/evidence
  content-addressed with receipts. Sync uses existing audit forwarding
  protocol/boundary; receivers verify entries/receipts/dedupe by digest/id,
  acknowledge with signed receipts, and preserve per-node chain order. Spool
  bounded by bytes/records/age with preflight; when full or required audit/
  evidence cannot be recorded/spooled, policy fails closed for new audited/
  privileged operations (never silently drop); observe/read-only paths follow
  policy. Imports similarly have bounded spools and quarantine.
- **Revocation/trust update monotonicity**: trust anchors/endorsement/
  revocation lists/domain delegations carry epoch/version and are applied only
  if newer/monotonic per trusted authority; rollback/stale/unknown signer
  updates refused typed; revocation wins over cached/allowlist state. Offline
  sites with stale revocation state apply policy freshness/expiry; requiring
  policy fails closed when trust/revocation data is too old (explicit config).
- **No multi-writer/consensus**: one authority per host/scope, existing epoch/
  sequence fencing; no merged histories, no cross-site synchronization of
  mutable state beyond explicit import of signed documents/evidence. Exporting
  a bundle from one site and importing elsewhere is explicit transfer, not
  replication; conflicting exports are refused on import.
- **Rollback**: rollback uses existing generation/rollout/checkpoint/rollback
  paths and is itself a signed/audited action (online or via a later bundle).
  A failed import/rollback leaves previous verified state usable and staged
  objects quarantined; offline site cannot roll trust state backwards. Honest
  limit: external side effects already applied (traffic/integrations/store
  activations) may not be reversible by bundle rollback alone.
- **Retention/bounds**: bundle/entry/object/spool/import-history retention TTL/
  bytes/pins bounded per policy; cleanup non-destructive/atomic; GC never
  removes pinned closures/store evidence needed by active generations unless
  policy explicitly allows; disk/memory preflight before export/import/sync;
  retries/backoff/rate bounded.

### Trust, security, policy, approvals and audit

- **Threat model**: tampered/forged bundle/manifest/entry or signer key theft;
  replay of old bundle/authority/permit/trust update; bundle from wrong domain/
  tenant; malicious removable media/path traversal/symlinks/zip bombs/
  oversized/unbounded content; compromised offline laptop/site/authority;
  clock manipulation to extend expiry; conflict/merge abuse to overwrite host
  state; exfiltration via bundles/spool; secret/credential leakage into bundle
  or logs; poisoned trust anchors/revocation lists; partial import leaving
  inconsistent state; lost/stolen media; denial via spool exhaustion.
  Mitigations: signed canonical manifests and entry-specific verification via
  owning components, trusted signer/domain policy, freshness/monotonic epoch/
  sequence/expiry checks, no secret values in bundles, strict bounded decoders/
  safe staging/path traversal refusal, atomic apply/quarantine, conflict
  refusal, explicit tickets/grants for peering, bounded spools/rates, audit/
  receipts, and documented physical/clock/trust limits.
- **Verification before effect**: nothing from a bundle is trusted/applied
  before full verification and policy/approval; imported closures still verify
  via `store-path-v1` trust/manifests, source inputs via mirror/source
  verification, permits via card/authority rules, evidence via provenance/
  attestation rules, trust updates via trust-store policy. Missing/invalid
  required entry fails bundle typed; mismatch quarantines and never activates.
- **Policy/approvals**: export/import/peering, trust/revocation updates,
  offline window configuration and overrides are policy-controlled; destructive/
  trust-sensitive imports or recovery/restore may require single-use approvals
  bound to bundle digest/scope/plan and expiry, audited; default import of
  required policy/trust updates fail closed if approval missing. Roles/labels
  selectors not grants; no implicit break-glass.
- **Secrets/privacy**: bundles carry references/names/digests, never secret
  values/private keys/credentials/tokens by default; source/closure/evidence
  metadata classified/redacted per policy; audit/spool/export logs never
  contain secrets; removable media is explicitly untrusted storage until
  verified; access to bundle/evidence stores follows tenant/domain policy.
- **Audit**: bundle export/import/verify/quarantine/conflict, offline action
  attempts/denials, trust/revocation updates, spool sync/receipts/failures,
  approval overrides and policy changes emit signed audit entries through
  existing audit with actor chain/correlation/bundle digest/epochs and bounded
  detail; no history rewrite. Offline audit spooling preserves local signed
  chain; sync receipts prove delivery/acceptance; duplicate receipts idempotent.
- **Out-of-band boundaries**: physical media handling, offline credential/trust
  distribution, initial node enrollment, hardware attestation provisioning,
  NTP/time trust and rescue of unreachable machines remain operator/external
  workflows; document explicitly. Confidentiality of removable media requires
  operator encryption outside core (optional adapter only); no claim core
  encrypts bundles by default beyond signatures/integrity unless an adapter
  descriptor is configured (honest limit).

### CLI, catalog, MCP and schemas

- Working operations: read-only `offline_bundle_inspect`/`verify`/`plan_import`,
  `offline_status`/spool status; mutating `offline_export`, `offline_import`,
  `offline_spool_sync`, optional peering operations and recovery/restore hooks
  policy/approval/audit classified in `application/catalog.rs` (single source).
  CLI export/import/verify works offline locally without daemon; daemon-bound
  sync/peering follows protocol conventions.
- Standard envelope/exit-code contract; `--json` schema snapshots committed/
  regenerated via `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
  MCP exposes read-only status/inspect/plan-import and approval-gated catalog
  operations where appropriate; no shell/exec/SSH/repl tools and no arbitrary
  file/media manipulation tool.
- Existing GitOps `sync`/pull permit/status JSON outputs can show offline
  bundle/authority/spool status via versioned schema fields; plan hash binding
  includes offline policy/authority inputs where approvals depend on them,
  never timestamps/live availability.

### NixOS module and configuration

- Strict, off-by-default `[offline]` (working name) node/coordinator config and
  module options configure enablement, allowed bundle kinds/signers/domains,
  media/directory/peering adapter descriptors (paths/packages), limits/quotas/
  retention/TTLs, offline authority/lease window policy, spool paths/limits/
  fail-closed settings, required trust/revocation freshness, approval
  requirements and report paths. References existing GitOps authority/pull
  permits, identity/trust/domain config, store/input-mirror/evidence stores and
  state layout rather than duplicating them.
- Unknown fields, duplicate/invalid descriptors, escaping paths, contradictory
  expiry/approval/limit settings, relative durable paths and secret-like keys
  fail config/module evaluation typed. Module options stay generic; no media/
  archive vendor options in core.
- Rollout compatibility: local export/import/verify needs no protocol change;
  peering/spool sync requires negotiated feature/schema and configured
  peers/grants; old nodes/bundles/state fail typed without silent fallback or
  migration shims.

### Observability and errors

- Stable typed `offline.*` errors (for example `offline.disabled`,
  `offline.invalid_bundle`, `offline.signature_invalid`,
  `offline.untrusted_signer`, `offline.entry_invalid`,
  `offline.unsupported_bundle`, `offline.authority_expired`,
  `offline.authority_conflict`, `offline.stale_epoch`, `offline.conflict`,
  `offline.revocation_stale`, `offline.policy_denied`,
  `offline.approval_required`, `offline.spool_full`, `offline.capacity_limit`,
  `offline.transfer_failed`, `offline.cleanup_failed`,
  `offline.version_mismatch`) mapped into existing `NodError`/protocol
  contracts with bounded, secret-free details.
- Events for bundle export/import/verify/quarantine/conflict, offline action
  denial/allow, trust/revocation update, spool append/sync/receipt/failure,
  peering/transfer lifecycle; metrics for bundles/entries/bytes, import/export
  failures, conflicts, spool utilization/age, sync latency/backlog, stale
  authority denials with bounded labels (no host/source paths as metric labels).
- Progress/cancellation/backpressure for transfer/import/sync per existing
  streaming conventions; failures leave staged data quarantined/cleanable and
  current state unchanged.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Bundle model, verification ordering, conflict model and offline fixtures

- Implement pure domain types/descriptors for bundle manifests/entries/plans/
  policies/conflicts/receipts, canonical encoding/signing/verification order,
  scope/authority/epoch/trust/revocation/conflict validation and fake entry
  validators/stores; fixture bundles for update/recovery/evidence-trust.
- Proof: unit tests for canonical manifest/digest/signature/tamper, unknown/
  secret-like fields, verification order and fail-closed partial rejection,
  stale/conflicting authority/plan/trust/revocation conflicts, replay/duplicate
  id handling, content limits/path validation; property tests for canonical
  digest/idempotency; fuzz harness for manifest/entry decoding.
- Acceptance: deterministic bundle digests/decision outcomes; invalid/stale/
  conflicting/replayed bundles rejected typed with no state change; no CRDT/
  merge path exists; no secrets in model/fixtures.

### Slice 2 — Local export/import, validated entries, atomic apply and rollback

- Implement local directory/removable-media adapter, bundle store with
  quarantine/staging/retention, validators delegating to store-path/input-
  mirror/GitOps permit/plan/policy/trust/checkpoint/evidence components (fixture
  adapters first), atomic import apply with rollback/conflict persistence,
  offline CLI inspect/verify/plan/import/export and audit/approval hooks.
- Proof: application/infrastructure tests for export/import round-trip,
  tampered/partial/oversized/conflicting bundles, quarantine/recovery, atomic
  apply failure preserves prior state, duplicate import idempotency, offline
  compatibility for each entry kind, store-path verification delegation, limit/
  disk preflight, policy/approval/audit assertions; state layout/permissions.
- Acceptance: verified update/recovery bundle imports and applies only through
  existing authority/store/policy paths; conflict/stale/invalid rejects
  unchanged; offline export/import works with no network; no secrets/flags
  bypass.

### Slice 3 — GitOps permit/authority offline window, explicit Iroh peering and
spool sync

- Integrate offline authority/lease/permit expiry with GitOps pull permits/
  coordinator queue; implement explicit configured-peer Iroh peering feature
  with bundle refs/chunk transfer via existing artifact/store-path/digest
  transport and receipts; implement bounded audit/evidence spool export/import/
  sync with existing audit forwarding/evidence stores and fail-closed limits.
- Proof: integration tests with two nodes/no public discovery: offline site
  applies valid unexpired permit then refuses after expiry without new
  authority; reconnect/import stale/conflicting desired state refused; peering
  requires explicit ticket/grant and negotiates feature; transfer bounds/
  timeout/cancel; audit spool sync verifies signed entries/receipts/dedupe and
  fails closed when full/required; failure injection for peer offline/partial
  transfer/corrupt receipt.
- Acceptance: offline actions obey hard authority/lease expiry and refuse
  conflicts; audit/evidence syncs eventually with receipts and bounded spool;
  no public discovery/new listener; existing pull permit/audit semantics
  unchanged when disabled.

### Slice 4 — Trust/revocation bundles, recovery integration, clock/retention
proof and docs

- Implement trust/revocation/domain-delegation update entries with monotonic
  epoch enforcement, recovery/checkpoint bundle composition via DR direction,
  evidence/attestation/verification entries via owning directions, retention/
  GC/cleanup, clock-skew/freshness policy, metrics/events/errors, schema/CLI/
  MCP/NixOS docs, VM/air-gap-style integration proof and verification-matrix
  limits.
- Proof: integration/VM test simulating air-gapped site (no external network)
  with sneakernet/directory bundle export→import→verified rollout/rollback,
  trust/revocation epoch update and stale rollback refusal, recovery bundle via
  checkpoint manifest, audit/evidence spool sync after reconnect; failure-
  injection matrix (clock skew, expired authority/lease, lost/corrupt media,
  oversized/path-traversal archive, wrong domain signer, spool exhaustion,
  rollback failure); performance/retention measurements recorded; leak scan.
- Acceptance: all documented limits (no CRDT/merge, clock trust, media trust,
  non-rollback of external side effects, out-of-band bootstrap) tested/recorded;
  default off; schema/CLI/MCP/NixOS docs updated; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Reconciliation model | Single authority per host/scope + existing epochs/sequences/pull permits; conflicts always refused typed, never merged/CRDT/last-writer-wins; reconnect requires new authoritative update/operator resolution. |
| Bundle composition/format | Canonical signed manifest + content-addressed entries referencing/reusing input-mirror, store-path, GitOps plan/permit, policy, trust/revocation, evidence/checkpoint formats; default bounded directory/manifest, optional adapter archive; no new store/backup format. |
| Offline authority window | Only pre-issued signed permits/leases/grants valid until hard expiry within epoch/sequence/scope; no authority minted/expired extended offline; expiry fails closed for new privileged actions; already-active generation keeps running unless policy says otherwise. |
| Secrets in bundles | Never bundle secret values/private keys/credentials by default; reference secret names/leases and deliver via existing secret/attested paths; removable media encryption/confidentiality is operator/adapter responsibility documented. |
| Sneakernet vs peering | Support directory/removable-media port and explicit configured Iroh peers/tickets/grants over existing transports; no public DHT/mDNS/discovery, no new listener/SSH; peering opt-in with feature negotiation/bounds. |
| Audit/evidence spooling | Bounded durable spool with signed receipts/dedupe and eventual sync via existing forwarding/evidence paths; spool full or required audit failure blocks new audited/privileged work typed, never silently drops/rewrites history. |
| Trust/revocation updates | Monotonic epoch/version enforcement, revocation wins, stale/rollback trust refused; policy sets freshness window and fail-closed behavior offline; trust anchors/domain delegations composed from trust-domain direction. |
| Default mode and limits | Off by default; local export/import/verify opt-in; peering/auto-import/required freshness explicit policy; bounded sizes/retention/retries; clock skew/time-trust and physical-media risks documented honestly. |
| Integration ownership | Compose store-path/input-mirror/DR/provenance/attestation/verification/GitOps/audit components rather than duplicating; offline spec owns transport/reconciliation/spool/conflict semantics only. |
