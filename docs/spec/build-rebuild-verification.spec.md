# RebuildVerify Independent Rebuild Verification (D3)

Status: implemented by Phase D3. Related: ADR-080, ADR-081,
[distributed-build-core.spec.md](distributed-build-core.spec.md).

## Policy and metadata

`VerificationMode::RebuildVerify` requires:

- adapter descriptor `rebuild_support.comparable = true` and a declared
  `verification_modes` entry for rebuild verification;
- every step's explicit `BuildRequirements.rebuild_verifiability` marker set
  to `Comparable` or `ContentAddressed` (never inferred from raw Nix JSON).
  The Nix adapter marks fixed-output steps `ContentAddressed` and normal
  derivations only when named in the adapter planner setting
  `rebuild_verify_names` (`[build.adapter_settings]` /
  `nod.node.build.adapterSettings`);
- an adapter `BuildStepVerifierPort` providing canonical output digests
  (NAR/content digests, never timestamped artifact `manifest_hash`).

Missing metadata is a typed `build.verification_failed` (or
`build.verification_unsupported` at plan descriptor validation); the campaign
never falls back to an unverified single-builder path in `auto` mode.

## Coordinator algorithm

1. Campaign start validates at least two distinct eligible builder node ids
   per step (candidate capabilities + trust policy); fewer is typed
   `build.verification_failed` before any lease.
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
   every digest must match exactly. The final step keeps the first outputs,
   records the matching second builder, and transitions to `Verified` through
   `StepRebuildVerified`; mismatch fails/quarantines the step and campaign
   before activation.
5. Duplicate first/second results are acknowledged idempotently without
   mutating state; failed/timed-out second attempts follow the normal retry
   budget and exclude tried builders.

Persisted `RebuildVerifyRecord` (`first_builder_node_id`, first lease/fence,
first outputs/digests, `second_builder_node_id`, `phase
awaiting_second|matched|failed`, bounded detail) is part of campaign state
and resume validation; changed plan/verification policy is refused as
`build.resume_mismatch`.

## Failure semantics

- Mismatched canonical digests, wrong/undeclared outputs, tampered evidence
  signatures/provenance, untrusted builder, missing verifier/metadata,
  missing independent builder or missing/corrupt artifact are typed failures
  (`build.verification_failed`, `build.output_*`,
  `build.verification_unsupported`, `build.builder_untrusted`) with
  `VerificationFailed` events/audit and no activation.
- No silent skip or downgrade to trusted-builder/content-addressed.

## Tests

- `crates/nod-domain/src/build/verify.rs`: existing comparison primitive
  tests (equal/reordered/missing/conflicting outputs/digests).
- `crates/nod-domain/src/build/state.rs`: rebuild state record validation.
- `crates/nod-infrastructure/tests/build_distributed_d2.rs`: D3 tests for
  missing metadata, missing/same-node second builder, independent two-builder
  match, tampered second-builder mismatch with no completed step/activation,
  and rebuilt resume state through normal campaign execution.
- `tests/nixos/vm-gitops-distributed.nix` runs a real Nix `RebuildVerify`
  campaign with explicit `[build.adapter_settings].rebuild_verify_names`
  opt-in: a non-deterministic target derivation is rebuilt independently on
  the second builder, its canonical NAR digest mismatch is rejected as
  `build.verification_failed`, and no target activation occurs.
