# ADR-082: Build Verification Modes and Independent Rebuild Verification

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-25
- **Deciders:** maintainers
- **Refines:** ADR-066 (artifacts, Iroh blobs and Nix store), ADR-068 (remote trust, policy, approvals and authority), ADR-071 (evaluate once, realize once), ADR-080 (generic build graph protocol and adapter SPI), ADR-081 (distributed build leases, fencing, protocol feature and config)
- **Related:** ADR-072 (cache engine), ADR-077 (builder pool and distribution), ADR-083 (builder federation and shared builders), [build-rebuild-verification.spec.md](../spec/build-rebuild-verification.spec.md), [build-system-adapter-contract.spec.md](../spec/build-system-adapter-contract.spec.md), [distributed-build-core.spec.md](../spec/distributed-build-core.spec.md), [verification-matrix.md](../verification-matrix.md), [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md)


> **Amended 2026-12-27 (ADR-084):** output evidence uses
> `BuildOutputEvidence.reference: BuildContentRef` (`StoreClosure` for native
> Nix outputs); trusted builder ids come from `[store.trust].trusted_nodes` /
> plan trust policy; remote verification streams the closure digest/manifests/
> chunks and verifies canonical NAR digests without importing into the
> coordinator store (RebuildVerify); rebuild comparison remains canonical
> content/NAR digests, never timestamped transfer/manifest hashes. Generic
> artifact manifests keep their transport timestamp/hash for opaque content
> only, not output identity. `BuildStepResultAck.retain_outputs` keeps first/
> retained RebuildVerify builder results, GC-root leases and serving
> references active until the final acknowledgement; accepted outputs stay
> published until `[store.cleanup].published_root_ttl_secs` while rejected/
> unservable results release serving references. Cached output reuse verifies
> signed `BuildOutputEvidence` against plan trust and local identity and
> rebuilds legacy unsigned cached records.

## Context

A builder that produces a step output is not automatically a trusted source,
and not every build shape carries a content identity that can be checked
without rebuilding. Before distributed build, single-builder builds trusted
the executor/builder chosen by placement plus store-closure manifest/Nix
signatures (or generic artifact signatures for opaque adapters). A
distributed campaign moves individual steps to builders that may be untrusted
volunteers, federated partners or different hardware, so output trust has to
be an explicit policy decision per campaign/step and never silently downgraded.

The design brief requires three verification modes — trusted builder,
content-addressed and independent rebuild verification — with typed refusal
when the adapter cannot support the requested mode. The implementation also
needs a canonical output comparison that is independent of timestamped
artifact metadata and a policy boundary that prevents an `auto` fallback from
weakening verification.

## Decision

### 1. Verification modes are a closed policy enum; support is adapter metadata

`VerificationMode` is a closed core enum because its semantics are protocol and
state: `TrustedBuilder` (default), `ContentAddressed` and `RebuildVerify`.
Adapters declare supported modes in `BuildSystemDescriptor.verification_modes`
and declare rebuild capability in `BuildRebuildSupport`:

- `comparable`: adapter can produce comparable canonical output digests for
  rebuild comparison;
- `content_addressed`: adapter can supply expected content identities for
  outputs;
- `requires_explicit_opt_in`: comparable steps require explicit adapter
  metadata/policy, never inference from graph shape.

`BuildSystemDescriptor::require_verification` rejects a mode that the adapter
does not declare, content-addressed mode when any step lacks an expected
identity, or rebuild mode when any step is not explicitly declared
`Comparable`/`ContentAddressed`. `VerificationMode::satisfies` gives the
strengthening order: `TrustedBuilder` is satisfied by any mode,
`ContentAddressed` requires content-addressed or rebuild verification, and
`RebuildVerify` requires rebuild verification. `resolve_verification` lets
campaign policy strengthen a request but never weaken it. Unsupported or
contradictory combinations fail typed (`build.verification_unsupported`,
`build.adapter_unsupported`), never fall back to a weaker check.

`[gitops.build].verification` (`trusted-builder`|`content-addressed`|
`rebuild-verify`, default `trusted-builder`) and `[build].default_verification`
carry the policy defaults; `nod build --verification` overrides per invocation.
Config validation rejects non-default verification with
`gitops.build.distributed = "off"` because that combination is a contradictory
no-op.

### 2. TrustedBuilder

A builder is trusted only when explicitly authorized:

- the coordinator's `BuildTrustPolicy` lists the builder node id in
  `trusted_builder_node_ids` (GitOps candidates derive this from
  `[store.trust].trusted_nodes`; the CLI uses the resolved candidate node ids),
  or the candidate is the local executor and `trust_local` is set;
- the campaign/lease and builder/result messages carry valid Ed25519
  signatures, tenant/trust-domain binding, authority epoch/sequence, lease
  fencing token, expiry and nonce replay protection (ADR-081);
- each output evidence carries signed provenance (builder node id, step id,
  graph digest, action digest, input digests, lease id/fencing token),
  declared output names/paths and identities, and a `BuildContentRef`
  (`StoreClosure` or opaque `Artifact`); core store-path manifest/closure
  signature, Nix signature/revocation and NAR/closure digest checks apply.

Untrusted candidates are rejected before lease dispatch (`build.builder_untrusted`).
`require_signed_outputs` and evidence signature verification are required for
campaign acceptance. A trusted builder acknowledgement only confirms queueing;
only a signed terminal result with valid fencing is accepted.

### 3. ContentAddressed

The adapter provides an expected content identity per output
(`BuildOutputSpec.expected_identity`). On current Lix this is available for
fixed-output derivations (FOD content hashes); content-addressed derivations
remain unsupported on Lix 2.95.x and require a validated CppNix
runtime/adapter, otherwise the mode/shape is a typed refusal. The Nix adapter
marks FOD steps `ContentAddressed` and verifies both the declared identity and
the recomputed output digest; the generic coordinator compares the evidence
digest against the expected identity and the verified closure/artifact payload
digest.

Content-addressed verification allows a coordinator to use an explicitly
permitted untrusted builder (`BuildTrustPolicy.allow_untrusted_verified_builders`)
only under `ContentAddressed` or `RebuildVerify`; `TrustedBuilder` never does.
For FOD/network steps, core enforces the explicit `allow_fixed_output` policy
before planning/execution. A digest/path mismatch is
`build.output_mismatch`/`build.output_corrupt` or
`build.verification_failed`, and the output is quarantined without activation.

### 4. RebuildVerify: independent second execution and canonical comparison

Rebuild verification is explicit and policy-driven; there is no statement of
deterministic output in Nix derivation JSON and the core never infers one from
graph shape. A campaign in `RebuildVerify` requires:

1. the adapter descriptor declares `rebuild_support.comparable = true` and
   supports `RebuildVerify`; every step must carry
   `BuildRequirements.rebuild_verifiability` as `Comparable` or
   `ContentAddressed`;
2. at least two distinct eligible builder node ids per step (candidate
   capabilities, platform/features/slots, trust policy and verification mode);
   fewer is a typed `build.verification_failed` before any lease;
3. an adapter `BuildStepVerifierPort` supplying canonical output digests.

The Nix adapter sets `ContentAddressed` for fixed-output steps and
`Comparable` only for derivations explicitly named in the planner setting
`[build.adapter_settings].rebuild_verify_names` (comma/whitespace-separated
names; never inferred). Other adapters declare their own explicit metadata;
the core accepts no vendor-specific list.

Coordinator algorithm (`BuildCampaignCoordinator`):

1. A successful first result is fully validated (signature, provenance,
   lease/fencing, declared outputs, expected identities, reference
   presence/materialization, remote store-closure digest/NAR streaming
   verification) so an existing same-path local store entry is never trusted as
   the new output. The adapter verifier recomputes canonical output digests and
   checks them against evidence. The step is recorded provisionally with a
   `RebuildVerifyRecord` (`phase = awaiting_second`, first builder/lease/fence,
   first outputs/digests) and transitions via `StepRebuildPending` from
   `OutputAvailable` to `Ready` (the first closure is not imported on the
   coordinator during verification). The acknowledgement sets
   `retain_outputs = true`, so the builder retains its GC-root leases and
   serving references and resends the result instead of marking it terminal.
2. The scheduler dispatches a second attempt that explicitly excludes the
   first builder and every earlier tried builder, alone rather than batched.
   Missing eligible second builder fails typed; no lease/activation occurs.
3. The second result is validated identically, including streaming/verifying
   its remote store closure digest/NAR rather than reusing the first local
   path, and its builder must differ from the first. `compare_rebuild_digests`
   requires identical output name sets and every canonical digest to match
   exactly (order-independent, duplicate outputs normalized; missing/extra
   outputs or conflicting digests fail).
4. On match, the first verified outputs are retained, the chosen closure is
   materialized delta-style, the second builder is recorded,
   `StepRebuildVerified` moves the step to `Verified`, and the record phase
   becomes `matched`; the final acknowledgement has
   `retain_outputs = false`, releasing retained builder GC-root leases while
   accepted outputs stay published until the publication TTL. On mismatch/
   tamper/failure the step fails, the record phase becomes `failed`, evidence
   is quarantined and the campaign never activates; rejected/unservable
   results release serving references. No silent skip or downgrade to another
   mode.
5. Duplicate first/second results are acknowledged idempotently without
   mutating state (a duplicate retained first result continues to request
   `retain_outputs`). Failed or timed-out second attempts consume the normal
   retry budget while continuing to exclude tried builders. Persisted
   `RebuildVerifyRecord` is part of campaign state and resume validation;
   changed plan/verification policy is refused (`build.resume_mismatch`).
   Cached build-output reuse verifies signed `BuildOutputEvidence` against
   plan trust and local identity and rebuilds legacy unsigned cached records.

Explicit limit: rebuild verification intentionally runs a step twice on
independent builders; this is the only duplicate execution. Speculative
parallel execution of the same step (straggler speculation) remains out of
scope.

### 5. Canonical evidence, digests and timestamped manifests

Plans, leases, results, provenance and evidence use canonical digests, never
timestamped manifest/transfer hashes (`created_at`/manifest hashes):

- `CanonicalDigest` is `<algorithm>:<lowercase hex>` (32..=128 even hex
  chars). Nix NAR output digests use `sha256:<hex>` (converted from the Nix
  NAR hash SRI/base64 value); generic content-addressed artifact refs also
  have BLAKE3 content hashes (`ArtifactHash`, `CanonicalDigest::blake3_content`).
- `GraphDigest` and `BuildPlanHash` are `sha256:<64 lowercase hex>` computed
  over canonical JSON (the plan hash excludes `plan_id`, `plan_hash` and
  volatile/assignment fields; unordered sets are normalized while candidate
  priority order is preserved).
- `BuildOutputEvidence` carries output name, `BuildContentRef` reference
  (`StoreClosureRef` for Nix outputs), `canonical_digest`, provenance,
  verification record and builder signature over canonical bytes excluding
  `builder_signature`. `action_digest` is the canonical digest of the action
  envelope (adapter id, action kind, schema version, payload and payload
  digest).
- Generic `ArtifactManifest` remains the signed transfer wrapper for opaque
  content and keeps its timestamp; its manifest hash is an
  idempotency/transport handle, not a Nix output identity. Native store closure
  verification streams closure pages/manifests/chunks from the source,
  verifies signatures/digests/NAR hashes without importing, and returns the
  root canonical NAR digest for comparison rather than trusting a cached local
  store path.
- Idempotency keys are transport/journal identities separate from content
  digests. Rebuild comparison requires matching canonical output digests, not
  matching manifest/transfer hashes.

### 6. Failure semantics, policy, audit, events and verification

- Mismatches, tampered evidence signatures/provenance, untrusted builders,
  missing verifier/metadata, missing independent builder and corrupt/missing
  closure or artifact payloads are typed failures (`build.verification_failed`,
  `build.verification_unsupported`, `build.builder_untrusted`,
  `build.output_mismatch`, `build.output_corrupt`,
  `build.input_untrusted`). They emit `build_verification_failed`,
  record signed audit entries and never activate a target.
- `BuildPolicyPort` actions (`build.plan`, `build.lease`, `build.claim`,
  `build.execute`, `build.verify`, `build.result`, `build.cancel`,
  `build.status`) are open policy action ids; approvals bind `plan_hash`.
  Build-fleet policy/catalog capability mappings include `build.execute`,
  `build.plan`, `build.status`, `build.cancel`; remote node policy requires
  explicit grants.
- Metrics/counters include campaigns planned/started/resumed/completed/failed/
  cancelled, leases issued/accepted/rejected/expired/cancelled, steps
  completed/failed/cached/verified, retries, fallbacks, verification failures,
  bytes in/out and active lease/step/slot/queue gauges. No secrets appear in
  plans, graphs, leases, results, evidence, events, audit or logs.
- Tests: domain verify/model properties and state tests
  (`crates/nod-domain/tests/build_hardening_properties.rs`,
  `crates/nod-domain/src/build/verify.rs`), D3 coordinator/verifier tests
  (`crates/nod-infrastructure/tests/build_distributed_d2.rs`), D4 hardening
  and crash matrices (`crates/nod-infrastructure/tests/build_hardening.rs`),
  Nix planner/executor/verifier tests
  (`crates/nod-infrastructure/tests/build_distributed.rs`), and the real-Nix
  `vm-gitops-distributed` five-VM check (opt-in non-deterministic
  `RebuildVerify` mismatch refusal without activation).

## Consequences

- Output trust is explicit per policy; an adapter/runtime that cannot supply
  content identities or rebuild comparability rejects the mode typed instead
  of silently producing unverifiable outputs.
- Ordinary Lix derivations still build under `TrustedBuilder`; stronger modes
  are opt-in policy and can permit untrusted/volunteer builders only where the
  verification semantics justify it.
- `RebuildVerify` costs a second independent execution and requires at least
  two eligible builders; it is unsuitable for single-builder fleets unless the
  campaign is failed typed before build.
- CppNix has not been live-tested; Lix 2.95.4 rejects CA/impure derivations and
  the adapter reports typed unsupported rather than downgrading. CppNix
  fixtures remain an open testing constraint.

## Rejected alternatives

- **Infer determinism/rebuildability from graph shape or derivation JSON** —
  no such marker exists; explicit adapter metadata/policy is required.
- **Use a timestamped manifest/transfer hash as output identity/plan hash input** — it
  changes with `created_at` on every export; content/NAR/closure digests are canonical.
- **Rebuild in place or reuse the first builder's local path** — would trust a
  same-path store entry produced by the first attempt; the second result must
  be independently verified (remote closure digest/NAR streaming) on another
  builder.
- **Silently fall back from RebuildVerify/ContentAddressed to TrustedBuilder in
  `auto` mode** — would hide missing verification capability; `auto` fallback
  is limited to trusted-builder policy and unsupported combinations fail typed.
- **Reuse a Nix-daemon remote-store protocol for verification** — inherits
  Nix/Lix wire/feature skew and bypasses nod lease/fencing/provenance.

## Implementation

Domain: `crates/nod-domain/src/build/{descriptor,verify,model,state,plan}.rs`
(verification enum/descriptor support, canonical digests, evidence signature,
rebuild state/record, plan checks). Application:
`crates/nod-application/src/{build,build_campaign,build_worker,gitops_build}.rs`
(plan validation, candidate trust, independent second-builder dispatch,
quarantine, remote digest verification, GitOps verification policy).
Infrastructure: `crates/nod-infrastructure/src/build/{nix,remote_transfer}.rs`
(Nix FOD/content/NAR verification, explicit `rebuild_verify_names` opt-in,
remote manifest/payload digest verification). The requirements and scenarios
are recorded in
[build-rebuild-verification.spec.md](../spec/build-rebuild-verification.spec.md)
and the adapter responsibilities in
[build-system-adapter-contract.spec.md](../spec/build-system-adapter-contract.spec.md).
