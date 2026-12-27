# RebuildVerify Independent Rebuild Verification

Status: implemented (D3), hardened and verified (D4; store-closure evidence
and remote verification per ADR-084). Related: ADR-080, ADR-081, ADR-082,
ADR-083, ADR-084,
[distributed-build-core.spec.md](distributed-build-core.spec.md),
[build-system-adapter-contract.spec.md](build-system-adapter-contract.spec.md).

## Policy and metadata

`VerificationMode::RebuildVerify` requires:

- adapter descriptor `rebuild_support.comparable = true`, a declared
  `verification_modes` entry for rebuild verification and sandboxed isolation;
- every step's explicit `BuildRequirements.rebuild_verifiability` marker set
  to `Comparable` or `ContentAddressed` (never inferred from raw Nix JSON).
  The Nix adapter marks fixed-output steps `ContentAddressed` and normal
  derivations only when named in the adapter planner setting
  `rebuild_verify_names` (`[build.adapter_settings]` /
  `nod.node.build.adapterSettings`; comma/whitespace-separated names bounded
  to 256 characters each);
- an adapter `BuildStepVerifierPort` providing canonical output digests
  (NAR/content digests, never a timestamped transfer/manifest hash).

Missing metadata is a typed `build.verification_failed` (or
`build.verification_unsupported` at plan descriptor validation); the campaign
never falls back to an unverified single-builder path in `auto` mode.

`VerificationMode::satisfies` and `resolve_verification` enforce that policy
may strengthen a requested mode but never weaken it; `ContentAddressed`
requires expected identities for every output, `RebuildVerify` requires the
explicit step marker, and unsupported combinations fail typed. `RebuildVerify`
is not an `auto` fallback path: `auto` fallback is limited to
`trusted-builder` verification.

## Coordinator algorithm

1. Campaign start/plan validates at least two distinct eligible builder node
   ids per step (candidate capabilities, platform/features/slots, trust policy
   and verification mode); fewer is typed `build.verification_failed` before
   any lease.
2. The first successful result is fully validated (signature, provenance,
   lease/fencing, declared outputs, expected identities if any, reference
   presence/materialization, and remote store-closure digest/NAR streaming
   verification so an existing same-path local store entry is never trusted
   as the new output). The adapter verifier recomputes canonical digests.
   Evidence digests must match the recomputed digests. The step moves
   `OutputAvailable -> Ready` via `StepRebuildPending`, retaining the first
   evidence/digests and acquiring/reconciling GC roots (first result accepted
   provisionally without importing its closure on the coordinator). The
   acknowledgement sets `retain_outputs = true`, so the builder keeps its
   GC-root leases and serving references active and resends the result instead
   of marking it terminal; the first builder's closure publication remains
   available for the retained output.
3. The scheduler dispatches a second attempt explicitly excluding the first
   builder (and all earlier tried builders), alone rather than batched. If no
   independent second builder is eligible, the step fails typed with
   `build.verification_failed`; no lease/activation occurs.
4. The second successful result is validated identically, including streaming
   and verifying its remote store closure digest/NAR rather than reusing the
   first result's local store path. Its builder must differ from the first;
   both signed outputs and recomputed canonical digests are compared with
   `compare_rebuild_digests` before importing the chosen closure: output name
   sets and every digest must match exactly (order-independent, duplicates
   normalized; missing/extra outputs or conflicting duplicate digests fail).
   The final step keeps the first outputs, materializes the chosen closure
   delta on match, records the matching second builder, and transitions to
   `Verified` through `StepRebuildVerified`; mismatch fails/quarantines the
   step and campaign before activation. The final acknowledgement has
   `retain_outputs = false`, releasing the builder's retained GC-root leases;
   accepted outputs stay published until the configured publication TTL while
   rejected/unservable results release their serving references.
5. Duplicate first/second results are acknowledged idempotently without
   mutating state (a duplicate first retained result continues to request
   `retain_outputs`); failed/timed-out second attempts follow the normal retry
   budget and exclude tried builders.

Persisted `RebuildVerifyRecord` (`first_builder_node_id`, first lease/fence,
first outputs/digests, `second_builder_node_id`, `phase`
`awaiting_second|matched|failed`, bounded detail) is part of campaign state
and resume validation; changed plan/verification policy is refused as
`build.resume_mismatch`.

## Canonical digests and evidence

- Nix canonical output digests are `sha256:<lowercase hex>` converted from the
  Nix NAR hash (`sha256-<base64>` from path info/query), not a manifest hash;
  generic content-addressed artifact refs also carry BLAKE3 content hashes
  where opaque adapters use them.
- `BuildOutputEvidence` binds output name, `BuildContentRef` reference
  (`StoreClosureRef` for Nix outputs), canonical digest, provenance
  (step/graph/builder/adapter/action digest, input digests, lease/fencing),
  verification record and builder signature.
- Remote closure verification streams closure pages/manifests/chunks from the
  source, verifies signatures/digests/NAR hashes without importing, and
  exposes the root canonical NAR digest so the coordinator compares the
  verified second closure's canonical digest rather than trusting a same-path
  local copy.
- Generic artifact manifests keep `created_at` and a transport manifest hash
  for opaque content/idempotency; plans, leases, closure refs, provenance and
  rebuild comparisons use canonical content/NAR/closure digests only.

## Failure semantics

- Mismatched canonical digests, wrong/undeclared outputs, tampered evidence
  signatures/provenance, untrusted builder, missing verifier/metadata,
  missing independent builder or missing/corrupt closure/reference are typed
  failures
  (`build.verification_failed`, `build.output_mismatch`,
  `build.output_corrupt`, `build.input_untrusted`,
  `build.verification_unsupported`, `build.builder_untrusted`,
  `build.verification_failed` for missing metadata/second builder) with
  `BuildVerificationFailed`/audit records and no activation.
- No silent skip or downgrade to trusted-builder/content-addressed.
- Failed/timed-out second attempts consume the retry budget without allowing
  the first builder to be reused as the "independent" second builder.

## Tests

- `crates/nod-domain/src/build/verify.rs`: comparison primitive tests
  (equal/reordered/missing/conflicting outputs/digests; verified-record mode
  strengthening).
- `crates/nod-domain/src/build/state.rs`: rebuild state record validation and
  `StepRebuildPending`/`StepRebuildVerified` transitions.
- `crates/nod-domain/tests/build_hardening_properties.rs`:
  `rebuild_verify_comparison_and_quarantine_never_activate_on_mismatch` and
  campaign/evidence invariant properties.
- `crates/nod-infrastructure/tests/build_distributed_d2.rs`: D3 tests for
  missing metadata, missing/same-node second builder, independent two-builder
  match, tampered second-builder mismatch with no completed step/activation,
  explicit metadata requirement and rebuilt resume state through normal
  campaign execution.
- `crates/nod-infrastructure/tests/build_store_closure.rs`:
  `rebuild_verify_store_closure_digest_mismatch_quarantines_without_import`
  covers remote store-closure digest verification and mismatch quarantine with
  artifacts disabled; `retained_rebuild_result_ack_keeps_builder_gc_root_until_final_ack`
  covers `retain_outputs` retention/final acknowledgement and accepted-output
  publication retention. `build_distributed.rs` cached-output tests cover
  signed-evidence verification against plan trust/local identity and rebuilding
  forged/unsigned cached records.
- `crates/nod-infrastructure/tests/build_distributed.rs`: Nix verifier
  content-addressed/rebuild/metadata-driven eligibility tests.
- `crates/nod-infrastructure/tests/build_hardening.rs`: D4 input/output
  corruption, verifier failure, evidence signature mapping and recovery tests.
- `tests/nixos/vm-gitops-distributed.nix` runs a real Nix `RebuildVerify`
  campaign with explicit `[build.adapter_settings].rebuild_verify_names`
  opt-in: a non-deterministic target derivation is rebuilt independently on
  the second builder, its canonical NAR digest mismatch is rejected as
  `build.verification_failed`, and no target activation occurs.
- `tests/nixos/vm-gitops-federation.nix` verifies shared-builder quotas during
  real distributed campaigns; `crates/nod-infrastructure/tests/build_benchmark.rs`
  (ignored release baseline) measures the campaign/orchestration overhead for
  rebuild-verification-capable runs indirectly through the generic coordinator
  (documented in
  [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md)).

## Limits

- Rebuild verification requires explicit adapter metadata (Nix
  `Comparable`/`ContentAddressed`, opt-in names or FOD content hashes) and at
  least two distinct eligible builders per step; a single-builder fleet fails
  typed rather than skipping verification.
- CppNix has not been live-tested in this environment; Lix 2.95.4 rejects
  CA/impure derivations and the adapter reports typed unsupported rather than
  downgrading. CppNix CA/dynamic/impure fixtures remain an open testing
  constraint.
- Non-deterministic builds are expected to fail `RebuildVerify`; there is no
  allowance for legitimate differences beyond the exact canonical digest
  match contract.
- `RebuildVerify` intentionally executes the step twice on independent
  builders; this is the only duplicate execution (no straggler speculation).
