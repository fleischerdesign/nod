# nod — Verifiable Supply-Chain Provenance Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-080–083](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [store-path distribution](store-path-distribution.spec.md),
> [RebuildVerify](build-rebuild-verification.spec.md),
> [distributed build core](distributed-build-core.spec.md),
> [build adapter contract](build-system-adapter-contract.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

A Nix store path is content-verifiable (NAR hash, content-addressed metadata
and, where available, Nix signatures), and `nod` already signs closure graphs,
store-path manifests, build-output evidence, pull permits and audit entries.
Those signatures answer *what bytes are this and which node served them*, but
they do not by themselves give an operator or policy engine a durable,
independently checkable record binding an output to:

- the source revision and flake input lock;
- the builder node identity and, optionally, build-environment attestation;
- the build system/derivation graph, action digest and input closures;
- the verification mode and evidence (`TrustedBuilder`, `ContentAddressed`,
  `RebuildVerify` records);
- the resulting output/closure digest and any policy/approval context.

`RebuildVerify` (D3/D4, [build-rebuild-verification.spec.md](build-rebuild-verification.spec.md))
proves that two independent builders produced matching canonical digests, and
`BuildOutputEvidence` binds builder/lease/provenance fields for build caching
and handoff. Neither is a general, portable attestation layer with external
verification, optional transparency logging, or a policy gate that can require
provenance before distribution and activation. There is also no transparency
log beyond signed manifests, build evidence and the signed audit chain.

The proposed direction is a **verifiable supply-chain layer for store paths and
closures**: signed, content-addressed provenance statements and independent
policy verification that compose with existing distribution, build and rollout
paths without changing Nix store semantics or duplicating rebuild scheduling.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Store-path distribution** ([ADR-084](../adr/084-store-path-distribution.md),
  [store-path-distribution.spec.md](store-path-distribution.spec.md)) remains
  the transport, delta pull, staging, GC-root lease, manifest/NAR/CA
  verification and source-trust mechanism. Provenance is an additional
  evidence layer bound to store paths, manifest hashes and closure digests.
  It does not replace Nix signatures, manifest signatures or closure digests.
- **Distributed build and RebuildVerify** remain the graph planning,
  execution, lease/fencing, cache-evidence and independent two-builder
  verification implementation. Provenance statements reference existing build
  evidence/verification records; this specification does not add a second
  scheduler, second verifier pipeline or duplicate execution.
- **GitOps 2.0** already pins the source snapshot, computes a deterministic
  `plan_hash`, carries rollout authority/epoch and signed pull permits.
  Provenance binds to that revision/plan/source context where present rather
  than inventing another deployment plan format.
- **Signed audit chain** records who did what operationally; the transparency
  log records append-only provenance statements and log checkpoints. The log
  does not replace audit and audit does not imply public verifiability.
- **Build-system adapter contract** already carries canonical
  content/action/evidence digests and open descriptors. New predicates are
  adapters/descriptors in that boundary, not Nix-specific fields in
  `domain/`; existing `build.*` errors and evidence types are extended, not
  forked.
- **Cache trust and key lifecycle** already provide Nix trust/revocation and
  key rotation concepts. Provenance uses the same trust anchors/revocation
  state and adds issuer/policy semantics only where needed.

Existing limits that remain: no public discovery/DHT, no multi-tenant SaaS/
billing/IdP logic in core, no transparency-log guarantee today, and no claim
about CppNix features not live-tested.

## Goals and non-goals

### Goals

1. Produce portable, signed, content-addressed **provenance statements** for
   store paths/closures and build outputs, binding source revision, flake
   inputs, builder identity, build environment descriptor, action/input
   digests, verification records and output binding.
2. Verify statements **offline** (without a daemon or network) and on targets,
   with explicit trust policy, issuer/builder authorization, revocation,
   freshness and optional witness/transparency checks.
3. Provide a **pluggable append-only transparency log** contract: open log
   descriptors, signed checkpoints, inclusion/consistency proofs, pluggable
   storage and optional witness adapters, with no required hosted/public log
   and no hardcoded vendor.
4. Allow policy to **require valid provenance** before distribution,
   activation or build-output acceptance, with fail-closed typed denials,
   optional observe-only rollout, and audited approval-gated overrides.
5. Support **signed evidence reuse** on targets so verification does not
   require re-running builds or downloading full evidence when policy permits,
   while still verifying the source object's manifests/digests/trust.
6. Remain predicate-agnostic and interoperable: open predicate type ids and
   optional external format adapters (for example in-toto/SLSA-style
   predicates or public transparency logs) without importing a vendor SDK or
   requiring an external service in self-hosted deployments.

### Non-goals and limits

- Not a new Nix builder, store implementation, package format or cache
  protocol; no Nix remote-store wire protocol in core.
- Not a replacement for `RebuildVerify`, content verification, signed audit or
  Nix signatures, and not a claim that provenance proves *correctness* or
  absence of compromise.
- No universal public log, no consensus/leader election for log writes, no
  built-in billing or hosted attestation service, no vendor-specific TEE/TPM
  or cloud attestation API in core.
- No secrets, credentials, environment values, private source URLs or
  operator identities beyond what policy requires in predicate payloads;
  attestations are treated as shareable evidence and redacted by design.
- Not a compliance certification or legal attestation product; outputs are
  evidence inputs for operator/enterprise policy.
- Evidence does not fix non-reproducible builds or missing upstream
  derivation metadata; those limits are recorded on the statement.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (names illustrative; final names in the ADR):

- **`AttestationEnvelope`** — versioned canonical JSON document with
  `envelope_version`, unique `statement_id`/content digest, subject binding
  (`store_path` + `nar_hash`/`nar_size`, and/or `closure_digest`/root +
  output name), open validated `predicate_type_id` and schema version,
  canonical `predicate` payload, issuer descriptor (node id/authority/role
  label), optional issuer key id, signatures and issuance metadata. Envelopes
  are content-addressed by canonical bytes; signatures cover the canonical
  envelope excluding signatures.
- **`BuildProvenanceStatement`** (the initial core predicate, open registry
  extensible): source revision/source-snapshot digest, flake lock/input
  closure digest, adapter descriptor id/version, build-graph/plan/action
  digests, input closure digests, builder descriptor (node id, platform,
  capability/feature labels, declared build environment/isolation/network
  policy, no secret values), verification mode and references to existing
  build evidence/`RebuildVerify` records, output store path(s)/closure
  digest(s), and optional policy/approval context (plan hash, approval id).
  `issuer_kind` and `subject_kind` are open validated descriptors.
- **`ProvenancePolicy`** — trusted issuers/builders/keys, required predicate
  types/claims and accepted verification modes, required source-revision or
  plan-hash binding, optional minimum independent builder/attestation count,
  optional freshness bound, revocation handling, transparency requirement
  (`none`, `optional`, `required`) with accepted log ids and optional witness
  threshold, and an override mode (`deny`, or `require_approval`).
- **`ProvenanceDecision`** — allow/deny/observe result with typed reason
  codes and bounded evidence references; never silently upgrades a missing
  requirement.
- **Transparency types** — `LogDescriptor` (open log id/format/version/public
  verification key/checkpoint rules), `LogEntry`, `LogCheckpoint`
  (signed tree head), `InclusionProof`, `ConsistencyProof` and witness
  statement types. The log is an append-only Merkle-style log over
  content-addressed statement digests; format details are versioned and
  pluggable.
- **Open descriptors** for predicate schemas, format encoders/decoders,
  transparency log storage/witness protocols and external log connectors;
  descriptor metadata is bounded and rejects secret-like keys.

Ports (implemented by adapters; domain pure):

- `ProvenanceSourcePort` — emit/fetch references to attestations/evidence
  bundles without exposing storage details.
- `ProvenanceVerifierPort` — verify canonical envelope signatures, predicate
  schema, subject binding, revocation and trust according to policy; format
  adapters translate external predicates.
- `TransparencyLogPort` — append, get entry/inclusion/consistency proof,
  checkpoint read/verify; `WitnessPort` for optional independent co-signing.
- `EvidenceStorePort` — content-addressed, signed, bounded storage and
  retrieval of envelopes/bundles (may reuse shared state or existing generic
  artifact transfer for opaque evidence bytes; Nix closures stay on
  `store-path-v1`).
- `ProvenanceGatePort` — policy decision hook called by build output
  acceptance, store-path publication/pull and activation/rollout use cases;
  returns typed decision and evidence references.
- `ProvenancePolicyPort`/approval/audit integration through existing
  governance ports rather than new policy semantics.

Adapters: local/remote log storage and witness verification; filesystem/
daemon evidence store; external transparency-log connector (optional, separate
non-core adapter); external predicate format adapter (optional); node-protocol
evidence endpoint; existing store-path/build/audit adapters implementing the
gate.

### Open descriptors and protocol contracts

- **Do not hardcode a single attestation format.** Core owns the versioned
  envelope and the `BuildProvenanceStatement` predicate; other predicate types
  and external formats are validated open descriptors resolved by adapters.
  Unknown predicate type ids are stored/forwarded opaquely but fail policy
  unless accepted by the policy's required/allow list.
- **Protocol extension**: add an optional `nod-node/1` feature (working name
  `provenance-v1`) negotiated alongside `capabilities-v1`; mixed peers omit it
  and are refused typed for provenance-dependent requests. It carries bounded
  signed messages for fetching/pushing attestation envelopes, requesting log
  checkpoints/proofs and evidence availability, using canonical JSON
  (`deny_unknown_fields`, frame/collection/text bounds), tenant/trust-domain
  binding, nonce/expiry where state changes, and existing handshake identity.
  Evidence blobs may travel through existing generic artifacts or store-path
  manifests; no new data-plane transfer protocol or listener is introduced.
- **Envelope canonicalization** is deterministic (versioned canonical JSON
  rules); all identifiers validated; metadata sizes/keys bounded; timestamps
  are informational unless policy requires freshness checked against signed
  log/checkpoint time or trusted clock.
- **Transparency log descriptor** defines log id, entry encoding, Merkle hash
  construction/domain separation, checkpoint signature scheme, signing key
  reference and witness policy. Storage adapters are pluggable (local
  append-only file segments, remote node log, external service adapter);
  core does not require a hosted instance.
- **Interop boundary**: format adapters may map core envelopes to/from
  in-toto/SLSA-like statements and public transparency logs when explicitly
  configured. No vendor SDK, cloud KMS or public network is required for core
  self-hosted operation; unsupported conversion fails typed.

### State, consistency and idempotency

- Evidence is stored content-addressed and immutable (for example under
  shared non-secret state or an existing bounded blob store): write
  temp+fsync+rename, verify canonical hash/signature on read, reject
  conflicting duplicate content (same id/digest with different bytes),
  maintain bounded indexes rebuildable from objects.
- Attestation emission is idempotent by canonical statement digest; repeated
  emission is a no-op/replay, conflicting statement ids reject typed.
- Transparency log appends are serialized per log (single-writer-per-log
  file lock or remote adapter contract), fsync before acknowledging, and
  produce monotonically increasing sequence numbers and signed checkpoints.
  No cross-node multi-writer log coordination or consensus is claimed; a log
  is either local/authoritative or exposed via an adapter with its own
  consistency contract. Crash recovery truncates only incomplete tail
  records, never acknowledged entries.
- Evidence retention follows explicit TTL/pins and store-path GC-root/pin
  lifecycle; pruning is non-destructive and does not remove evidence needed
  by retained outputs unless policy/operator explicitly allows. Indexes and
  proof bundles can be exported for offline verification.
- Policy decisions are pure given (envelope set, policy, trust/revocation
  snapshot, optional log checkpoint/proofs); evaluation does not mutate state
  and is cacheable by content digest with explicit invalidation on
  trust/revocation/policy reload. Gate decisions record bounded evidence
  refs in rollout/pull state for resume/rollback consistency.
- Signed evidence reuse: a target can verify an evidence bundle carried with
  or fetched for a closure; bundle verification checks the bundle content
  hashes and signatures offline against local trust/policy and binds the
  attested subject to the verified closure digest/NAR metadata pulled via
  `store-path-v1`. Missing/unverifiable evidence fails closed under requiring
  policy; observe mode records the gap without changing activation.

### Trust, security, policy, approvals and audit

- **Threat model**: compromised or dishonest builder; stolen/leaked issuer
  key; stale/replayed attestation from an older source revision; manifest
  tampering; equivocation/forked log; malicious or unavailable evidence
  server; metadata leakage through predicates/logs; policy misconfiguration;
  compromised witness. Mitigations: canonical signature verification, subject
  digest binding to pulled content, source/plan-hash/revision binding,
  revocation precedence, optional independent builder requirement reusing
  `RebuildVerify` records, append-only log consistency proofs and optional
  witnesses, bounded/redacted predicates, and fail-closed policy.
- **Issuer trust**: reuse node identity/enrollment/rotation/revocation and
  trust anchors; allow dedicated provenance/authority keys via descriptor and
  require explicit trust policy mapping. A builder/coordinator signing key is
  not implicitly authorized to attest every predicate; policy lists accepted
  issuer roles/ids/keys and required predicate/verification combinations.
- **No overclaim**: provenance records the declared verification mode
  (`trusted-builder`, `content-addressed`, `rebuild-verify`) and independent
  builder results; policy may require stronger modes. Absence of a valid
  statement never downgrades to a weaker mode silently.
- **Gates**:
  - *distribution/serving*: policy can require valid provenance for a
    closure/path before publishing or serving it;
  - *build output acceptance*: policy can require/attach provenance before
    importing/handing off accepted outputs (extending existing evidence);
  - *activation/rollout*: policy can require valid provenance bound to the
    resolved closure digest and source revision/plan hash before activation.
  Gate mode defaults are off/observe until explicitly configured; enforcing
  modes fail closed with typed `provenance.*` errors.
- **Approvals**: an override from a missing/failed provenance requirement is
  allowed only if policy explicitly sets an approval-gated override; it
  creates/consumes a single-use approval bound to capability, target/closure
  digest and plan hash where applicable, and is audited. No implicit
  break-glass.
- **Audit**: append/import/verification/denial/override/log checkpoint events
  are audited through existing signed audit; audit detail carries digests,
  predicates/issuer ids and reason codes, never secret values or full
  unbounded payloads. Transparency log entries are not copied into audit.
- **Secrets**: build-environment descriptors contain declared policy/settings
  (isolation, network, platform, adapter version), never env values, tokens,
  credential names that could leak private configuration, or source URLs when
  policy marks them sensitive; field validation rejects secret-like keys
  (reusing the descriptor metadata pattern).

### CLI, catalog, MCP and schemas

- Catalog operations (working names) should stay few and reuse existing
  patterns: read-only `provenance_status`, `provenance_show`/`provenance_verify`
  and `provenance_log_status`/proof inspection exposed to CLI and MCP as
  read-only tools; mutating/elevated operations for attestation emission or
  log append are capability-gated and policy/approval/audit classified in
  `application/catalog.rs` (single source). No shell/exec/SSH/repl tools.
- CLI offers offline verification (`nod provenance verify ...`) that works
  without a daemon/network for evidence bundles/policies; daemon-routed
  operations follow existing local control/peer-auth patterns. Outputs use the
  standard envelope/exit-code contract; `--json` schemas are committed
  snapshots regenerated via `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
- Evidence gates surface as additions to existing capability/operation
  inputs/outputs only where necessary (for example optional policy fields on
  store pull/serve or a gate decision in rollout/build outputs); plan hashes
  include provenance policy inputs where bound so approvals cannot drift.
- No new tool list: MCP derives from the catalog with read-only annotations
  for verification/inspection and explicit destructive/open-world metadata for
  appends/overrides.

### NixOS module and configuration

- A strict, off-by-default `[provenance]` node config section (and matching
  `nod.node.provenance` module options) configures enablement, trusted
  issuers/predicates/verification requirements, evidence store/log adapter
  descriptors, log storage/witness adapters, limits and gate mode
  (`off|observe|require`). It references existing `[store.trust]` and identity
  rather than duplicating key material.
- Unknown fields, relative durable paths, invalid descriptors and contradictory
  gate/witness settings fail config/module evaluation typed. NixOS module
  options stay generic; external log/format adapters plug through descriptors
  (paths/packages) like provider adapters. No vendor-specific options.
- Rollout compatibility: enabling observe mode requires no protocol change;
  requiring mode requires peers advertising the negotiated feature and
  compatible policy; old nodes/state fail typed without silent fallback.

### Observability and errors

- Stable typed `provenance.*` error codes (for example `provenance.unavailable`,
  `provenance.denied`, `provenance.verification_failed`,
  `provenance.policy_denied`, `provenance.subject_mismatch`,
  `provenance.log_conflict`, `provenance.limit`) mapped into the existing
  `NodError`/protocol error contract with bounded, secret-free details.
- Events for attestation accepted/rejected/verified/gate-blocked/overridden
  and log append/checkpoint/witness failure; metrics counters/gauges for
  verification outcomes, evidence bytes/entries, log sequence/checkpoint age
  and denied gates with bounded labels (no paths as high-cardinality labels
  beyond hashes, no tickets/secrets).
- Conditions/progress for long evidence fetches/log proofs use existing
  streaming/progress cancellation semantics; failures leave no partial signed
  records.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Model, canonical envelopes and offline verification

- Implement pure domain types/descriptors/policy evaluation and canonical
  encoding/signature verification with no I/O, plus an in-memory/fake log
  port test double.
- Proof: unit tests for canonical determinism, subject binding, predicate
  schema validation, secret-like metadata rejection, policy precedence/
  revocation/freshness, and tamper cases; property tests for envelope
  sign/verify and policy monotonicity; fuzz harness for envelope/predicate
  decoding bounds.
- Acceptance: same statement yields identical digest across runs; any field/
  signature tamper fails verification; unknown predicate/descriptor fails
  typed; offline verify works with no daemon/network.

### Slice 2 — Emit and reuse evidence from existing build/store paths

- Emit `BuildProvenanceStatement` from existing Nix build evidence, GitOps
  source pin/plan and store-path publication; attach/reference evidence in
  build/pull outputs and evidence bundles; add optional observe-only gate
  evaluation at distribution/activation with no default behaviour change.
- Proof: application/infrastructure tests for emission/idempotency/conflict
  and cleanup; real Nix fixture on Lix 2.95.4 in existing VM infrastructure
  (`vm-gitops-distributed`/new VM slice) verifying build → provenance →
  target pull/verify; test that missing/failed evidence is recorded in observe
  mode without changing activation; policy-gate unit tests; failure injection
  for corrupt/partial evidence and store mismatch.
- Acceptance: valid statement verifies on target against local trust and
  pulled closure digest; malformed/mismatched statement fails typed; observe
  mode emits audit/events with no behaviour regression; schema snapshots
  regenerated and committed.

### Slice 3 — Pluggable transparency log and offline bundles

- Implement local append-only log adapter with signed checkpoints,
  inclusion/consistency proofs, export/import bundles and a remote/witness
  port with a conformance test adapter; implement log descriptor validation
  and crash-safe tail recovery.
- Proof: unit/property tests for Merkle proofs/inclusion/consistency/
  checkpoint verification and log append idempotency; integration/failure
  injection for truncated/corrupt tail, concurrent append lock contention,
  fsync failure rollback, fork/equivocation detection and witness
  unavailability; optional remote log over Iroh test harness.
- Acceptance: offline bundle verifies log inclusion/consistency and detects
  tampered/forged checkpoints; local log survives crash with acknowledged
  entries intact; no public/hosted log required; limits/enforcement documented.

### Slice 4 — Policy gates, signed evidence reuse and external interop

- Enable `require` gate modes for build acceptance/store distribution/
  activation with audit/approval override; add target-side signed evidence
  reuse; implement optional external format/log adapter (non-core) with
  conformance fixtures; update CLI/MCP/catalog/schemas/NixOS module and docs.
- Proof: integration tests for gate allow/deny/observe, approval override and
  plan-hash binding; VM test with two builders/`RebuildVerify` evidence and
  target activation denied on missing/invalid provenance and allowed on
  valid; failure-injection matrix for revocation mid-flight, witness
  equivocation, evidence server offline, stale revision; conformance tests
  for external adapter fixtures (offline).
- Acceptance: fail-closed typed denials with no activation/import on failure;
  approval overrides audited/bounded; token/ticket/secret-free outputs
  verified; migration/limits documented in specification, roadmap and
  verification matrix; no compatibility shim or silent downgrade.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Attestation scope: per store path vs closure vs derivation | Use closure/output-level signed `BuildProvenanceStatement` binding the verified closure digest plus per-output derivations/NAR metadata; avoid signing every store path separately unless policy requires. |
| Required predicate set and external schema | Core owns the versioned statement predicate with open predicate registry; in-toto/SLSA-like mappings are optional adapters, not mandatory or hardcoded. |
| Transparency log requirement | Optional by default with a local log adapter; policy can require inclusion/consistency with optional witness threshold; never require a public/hosted log for self-hosted operation. |
| Gate default | Off/observe in early slices; `require` only explicit config/policy with fail-closed typed errors; overrides only via explicit approval-gated policy. |
| Privacy of provenance metadata | Default to content digests and minimal descriptors; omit source URLs/private paths/env values; predicate fields carry classification descriptors so operators can redact or keep evidence private. |
| Trust in build environment / builder claims | Statements are signed claims by authorized issuers; stronger hardware/attestation evidence (TPM/TEE/etc.) arrives through optional adapters and explicit policy requirements without overclaiming. |
| Non-reproducible builds and `RebuildVerify` | Record the verification mode actually used; policy may require rebuild-verify for selected steps; never imply provenance proves determinism or correctness. |
| External log/format interoperability priority | Defer public-log/vendor format connectors until demand is clear; keep adapter interfaces and offline fixture conformance first. |
| Evidence retention and privacy compliance | Bind retention/GC to store pins/TTL and explicit export bundles; no automatic public publication; deletion/redaction constraints documented when implementation starts. |
