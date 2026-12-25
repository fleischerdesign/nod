# RebuildVerify Independent Rebuild Verification

Status: implemented (D3), hardened and verified (D4). Related: ADR-080,
ADR-081, ADR-082, ADR-083,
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
  (NAR/content digests, never timestamped artifact `manifest_hash`).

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
   lease/fencing, declared outputs, expected identities if any, artifact
   presence/materialization, and remote artifact manifest/payload NAR digest
   verification so an existing same-path local store entry is never trusted
   as the new artifact). The adapter verifier recomputes canonical digests.
   Evidence digests must match the recomputed digests. The step moves
   `OutputAvailable -> Ready` via `StepRebuildPending`, retaining the first
   evidence/digests and acquiring GC roots (first result accepted
   provisionally).
3. The scheduler dispatches a second attempt explicitly excluding the first
   builder (and all earlier tried builders), alone rather than batched. If no
   independent second builder is eligible, the step fails typed with
   `build.verification_failed`; no lease/activation occurs.
4. The second successful result is validated identically, including fetching
   and verifying its remote artifact payload/manifest rather than reusing the
   first result's local store path. Its builder must differ from the first;
   both signed outputs and recomputed canonical digests are compared with
   `compare_rebuild_digests` before any store import: output name sets and
   every digest must match exactly (order-independent, duplicates normalized;
   missing/extra outputs or conflicting duplicate digests fail). The final
   step keeps the first outputs, records the matching second builder, and
   transitions to `Verified` through `StepRebuildVerified`; mismatch
   fails/quarantines the step and campaign before activation.
5. Duplicate first/second results are acknowledged idempotently without
   mutating state; failed/timed-out second attempts follow the normal retry
   budget and exclude tried builders.

Persisted `RebuildVerifyRecord` (`first_builder_node_id`, first lease/fence,
first outputs/digests, `second_builder_node_id`, `phase`
`awaiting_second|matched|failed`, bounded detail) is part of campaign state
and resume validation; changed plan/verification policy is refused as
`build.resume_mismatch`.

## Canonical digests and evidence

- Nix canonical output digests are `sha256:<lowercase hex>` converted from the
  Nix NAR hash (`sha256-<base64>` from path info/query), not an artifact
  manifest hash; content-addressed artifact refs also carry BLAKE3 content
  hashes.
- `BuildOutputEvidence` binds output name, artifact ref, canonical digest,
  provenance (step/graph/builder/adapter/action digest, input digests,
  lease/fencing), verification record and builder signature.
- Remote transfer verification recomputes the manifest hash and payload
  content digest and exposes `verify_artifact_digest` so the coordinator
  compares the verified second artifact's canonical digest rather than
  trusting a same-path local copy.
- Artifact manifests keep `created_at` and a timestamped `manifest_hash` for
  transport/idempotency; plans, leases, provenance and rebuild comparisons use
  canonical content/NAR digests only.

## Failure semantics

- Mismatched canonical digests, wrong/undeclared outputs, tampered evidence
  signatures/provenance, untrusted builder, missing verifier/metadata,
  missing independent builder or missing/corrupt artifact are typed failures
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
- CppNix CA/dynamic/impure fixtures remain a CI/environment constraint; Lix
  2.95.x rejects CA/impure derivations and the adapter reports typed
  unsupported rather than downgrading.
- Non-deterministic builds are expected to fail `RebuildVerify`; there is no
  allowance for legitimate differences beyond the exact canonical digest
  match contract.
- `RebuildVerify` intentionally executes the step twice on independent
  builders; this is the only duplicate execution (no straggler speculation).
