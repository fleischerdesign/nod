# nod — Build System Adapter Contract Specification

> Gherkin-style contract for the build-system adapter SPI of the distributed
> build capability (ADR-080, ADR-081, ADR-082, ADR-083, ADR-084). It defines
> the runtime-registered adapter descriptor, planner/executor/verifier
> responsibilities, the content-addressed graph/action/evidence model,
> source/IFD/impure/CA classification, `BuildContentRef` store-closure/opaque
> artifact and GC-root contracts, typed errors and the vendor-isolation
> boundary. Scenarios are observable against
> `nod-domain` build/ports types, the Nix adapter in `nod-infrastructure`,
> the non-Nix test adapter and the D4 agnosticism proof; no network is
> required.

---

## Feature: Runtime adapter registration and open descriptor

```gherkin
@build @adapter @descriptor @adr-080 @adr-082
Feature: Adapters register a validated open descriptor at runtime

  Scenario: open identifiers, features and platforms are validated strings
    Then adapter ids, action kinds, step/campaign/lease/candidate ids, output
      names, feature labels and platform labels are open validated strings
    And labels are 1..=64 characters of ASCII alphanumerics or `. _ : - +`
      where the identifier rule applies
    And duplicates, empty/trimmed-mismatch values, control characters,
      oversized values and invalid characters are rejected typed
    And `VerificationMode`, `NetworkPolicy`, `IsolationPolicy` and
      `RebuildVerifiability` are closed enums because they are protocol/state
      semantics

  Scenario: a descriptor carries supported modes and capabilities
    Given a `BuildSystemDescriptor`
    Then it carries `adapter_id`, `adapter_version`, `descriptor_schema_version`
      (must equal `BUILD_DESCRIPTOR_SCHEMA_VERSION = 1`), `action_schemas`,
      `verification_modes`, open `platforms`/`features`, `isolation`,
      `network_policies`, `supports_distributed_graph`, `rebuild_support`
      and bounded open `metadata` (max 64 entries)
    And it validates at least one and at most 32 action schemas with
      `schema_version > 0`
    And it declares at least one verification mode and `sandboxed` isolation
    And `rebuild_support.requires_explicit_opt_in = true` requires
      `comparable` or `content_addressed`
    And metadata keys/values are bounded, control-free and reject secret-like
      keys (secret/token/password/private_key/credential/api_key)

  Scenario: descriptor support checks
    Given a descriptor and step requirements
    Then `supports_action(kind, schema_version)` requires an exact declared
      action schema
    And `supports_verification(mode)` requires a declared verification mode
    And `require_verification` rejects unsupported modes or content-addressed
      mode without expected identities on every step or rebuild mode without
      an explicit comparable/content-addressed step marker
    And `supports_isolation`/`supports_network`/`supports_platform`/
      `supports_feature` gate candidate eligibility
    And unsupported combinations are typed (`build.verification_unsupported`
      or `build.adapter_unsupported`), never silently downgraded

  Scenario: the adapter registry is the runtime composition point
    Given `InMemoryBuildAdapterRegistry`
    Then `register` normalizes/validates the descriptor and refuses duplicate
      adapter ids or invalid descriptors
    And `descriptor`/`descriptors` are deterministic
    And `planner`/`executor`/`verifier` return the adapter implementation or
      typed `build.adapter_unsupported`
    And the core never imports or pattern-matches an adapter implementation

  Scenario: the Nix adapter is a normal registered adapter
    Then the Nix adapter id is `nix`, adapter version `1`, action kind
      `nix.derivation` with action schema version `1`
    And it supports `TrustedBuilder`, `ContentAddressed` and `RebuildVerify`,
      sandboxed isolation, `none`/`fixed_output` network policies and
      `supports_distributed_graph = true`
    And its descriptor rebuild metadata is `comparable = true`,
      `content_addressed = true`, `requires_explicit_opt_in = true`
    And it advertises `nix.graph_surface`, `nix.ifd_detection`,
      `nix.pure_evaluation`, `nix.ca_derivations`,
      `nix.rebuild_opt_in_setting` and `nix.eval_side_effect` metadata
```

---

## Feature: Planner port responsibilities and source pinning

```gherkin
@build @adapter @planner @adr-080
Feature: Planning extracts a deterministic graph without building

  Scenario: planner input and outcome
    Given a `BuildRequest` with a pinned `SourcePin` (`revision`, optional
      canonical `digest`, optional adapter-owned `locator`, `pinned`) and at
      least one open target selector
    And a `BuildPlannerConfig` with bounded open adapter settings
    When `BuildPlannerPort::plan` runs
    Then it returns either a validated `BuildGraph` or a typed
      `NotDistributable` outcome with bounded reason and adapter `BuildFallback`
    And the same source, inputs and config produce the same graph/steps/order
    And planning never invokes an executor/verifier, never builds outputs and
      never activates
    And planning rejects more than 100000 steps, more than 1024 targets or
      malformed action/requirements/metadata before planning

  Scenario: request constraints are semantic policy, not live load
    Given request constraints
    Then `allow_fixed_output` is required to allow FOD/network steps
    And `allow_network` requires `allow_fixed_output` and permits general
      network policy
    And `max_steps` is 1..=100000, `max_parallel`/`step_timeout_ms` are > 0
      when set and `max_retries` is at most 64
    And explicit `allow_impure_evaluation` requests are not distributable
      and fail typed before steps
    And no timestamps, measured durations or live availability enter the
      request, graph or plan hash

  Scenario: plan assembly and deterministic fallback
    Given a planner outcome and descriptor
    When `DistributedBuildPlanner` assembles a plan
    Then graph identity/source/descriptor/schema/config are checked against
      the request/descriptor (`build.plan_mismatch`/`build.adapter_unsupported`)
    And FOD/network policy and unsandboxed isolation are rejected at the core
      boundary (`build.not_distributable`/`build.feature_unsupported`)
    And `mode = off` returns `Disabled` without contacting an adapter
    And `mode = auto` selects a deterministic single-builder closure fallback
      only for trusted-builder verification and errors that allow fallback
      (`adapter_unsupported`, `not_distributable`, `verification_unsupported`,
      `feature_unsupported`, `no_eligible_builder`) before any build
    And `mode = required` returns the typed error instead of falling back
    And plan preview never executes or verifies

  Scenario: plan hash and deterministic fields
    Given a `BuildPlan`
    When its canonical hash is computed
    Then the hash is `sha256:<64 lowercase hex>` over canonical JSON
      excluding `plan_hash`/`plan_id`
    And it covers source pin, adapter id/version/descriptor schema, graph
      digest, sorted target refs, verification mode, normalized pool selectors,
      ordered candidates, trust policy, authority policy, limits and bounded
      metadata
    And unordered sets (targets, pool selectors, candidate capability sets,
      trust node sets, authority scope) are normalized while candidate order
      is preserved
    And any source/graph/adapter/policy/candidate/verification/limit change
      changes the hash
    And timestamps, measured durations, live load, cache hits and dynamic
      assignments/leases do not enter the hash

  Scenario: IFD, impure and CA classification in the Nix planner
    Given the Nix planner evaluates a pinned source with
      `nix derivation show -r`
    Then IFD detection requires both
      `allow-import-from-derivation = false` and `eval-cache = false`
    And cached evaluation cannot bypass the IFD-disabled check
    And IFD with builds during evaluation returns `NotDistributable`/typed
      refusal before any build
    And the planner never passes `--impure`; explicit impure requests and
      `__impure`/impure derivations are rejected typed
    And content-addressed derivations (`__contentAddressed`) and non-empty
      dynamic derivation `dynamicOutputs` are rejected typed/not distributable
      on Lix (which reports CA/impure unsupported)
    And the documented pure-mode limitation holds: a source expression using
      an impure builtin whose pure value is empty (`getEnv`) is not statically
      detectable and is not claimed to be detected
    And FOD steps are classified with expected content identity and explicit
      network/FOD policy requirement
    And `requiredSystemFeatures` become open feature requirements and
      missing features make candidates ineligible
    And multi-output derivations expose every output and dependent outputs by
      name
    And `.drv`/path-source materialization in the store is treated as an
      evaluation side effect, not a build
```

---

## Feature: Graph, step and action envelope model

```gherkin
@build @graph @model @adr-080
Feature: Build graphs are content-addressed, acyclic and adapter-opaque

  Scenario: graph structure and canonical digest
    Given a `BuildGraph` with schema version 2, source, adapter id/version,
      descriptor schema version, steps, targets, metadata and optional
      adapter fallback marker
    When the graph is normalized and validated
    Then steps are sorted by step id, step inputs/dependencies/outputs are
      normalized, and targets are sorted/deduplicated
    And a `GraphDigest` is `sha256:<64 lowercase hex>` over canonical JSON of
      the normalized graph with the digest field reset to the zero digest
      value
    And duplicate step ids, missing step/output references, self/cyclic
      dependencies and digest tampering are rejected `build.graph_invalid`
    And steps are 1..=100000, targets 1..=1024, step inputs <=4096, step
      outputs 1..=64 and action payload <=8 MiB
    And step ids are stable adapter-derived identifiers and graph ordering is
      deterministic/topological

  Scenario: step requirements the core understands
    Given a `BuildStep`
    Then its `action` is an `ActionEnvelope` with matching adapter id
    And its `inputs` are `BuildContentRef` refs (native `StoreClosure` or
      opaque `Artifact`), upstream step outputs, or adapter external locators
      (with optional canonical digest)
    And its `depends_on` must exactly equal the sorted unique upstream
      step-output inputs
    And its `requirements` carry at least one open platform/system label
      (<=16), open features (<=64), slots 1..=64 (default 1), bounded
      resource hints (cpu 1..=1024, memory/disk 1..=2^60 bytes), network
      policy, sandboxed isolation (unsandboxed is rejected), optional timeout
      >0 and an explicit rebuild-verifiability marker
    And declared outputs are 1..=64 unique output names with optional
      expected canonical identity and open bounded verification hints

  Scenario: action payloads are opaque and content-addressed
    Given an `ActionEnvelope` with adapter id, action kind, schema version
      (>0), opaque bytes and BLAKE3 `payload_digest`
    Then the core validates envelope fields/bounds/digest but never parses
      payload semantics
    And `action_digest` is the canonical JSON BLAKE3 digest of the complete
      envelope used in provenance
    And adapter-specific payloads contain no secrets and are capped at 8 MiB
```

---

## Feature: Executor port responsibilities and isolation

```gherkin
@build @adapter @executor @adr-080 @adr-082
Feature: Executors build one step locally under lease and verification policy

  Scenario: execution request validation before side effects
    Given a `BuildStepExecutionRequest` with step, graph digest, optional plan
      hash/campaign, source pin, adapter id, verification mode, builder node
      id, optional lease identity, attempt, timeout, cancellation, adapter
      config and input materialization descriptors
    Then the request validates the step/source/adapter/action match
    And attempt must be >0 and timeouts >0
    And the lease builder id must match the execution builder id
    And `ContentAddressed` requires expected identities on every output
    And `RebuildVerify` requires an explicit comparable/content-addressed step
    And input reference/content digest must match its `BuildContentRef`
      (store closure digest or artifact content hash)
    And unsupported adapter/action/feature/isolation/network/verification
      requirements are rejected typed before execution

  Scenario: input materialization and output export
    When `BuildStepExecutorPort::execute` runs
    Then inputs are materialized into the local store through core store-path
      delta pulls (`BuildContentRef::StoreClosure`) or the generic artifact
      service (`BuildContentRef::Artifact`) with signature/trust/content/
      closure checks
    And the step executes isolated in the adapter's sandbox under timeout and
      cooperative cancellation, with no implicit network beyond allowed
      FOD/network policy
    And produced outputs must match declared output names/paths/identities;
      mismatches are typed (`output_mismatch`/`output_corrupt`)
    And each declared output produces one `BuildContentRef` (native
      `StoreClosureRef` for Nix, opaque artifact for generic adapters) and
      `BuildOutputEvidence` with canonical digest, provenance and verification
      record
    And evidence is signed by the builder node key over canonical bytes
      excluding `builder_signature`
    And GC roots are acquired for inputs/outputs for the campaign lifetime and
      released on success/failure/cancel
    And the result is a signed terminal `BuildStepResult`
      (succeeded/failed/cancelled/timed_out) with stable `build.*` failure code
      and usage counters
    And the Nix executor leaves the realized final closure in the local store
      and publishes store closures so core `store.serve`/`store.pull` serves
      targets unchanged

  Scenario: Nix step materialization and sandbox boundary
    Given a Nix action payload for a derivation step
    Then the adapter validates declared outputs and input drv/source/output
      paths against the store
    And it invokes local Nix sandbox builds without implicit network except
      allowed FOD/network policy, checking disk preflight before execution
    And it publishes per-output store closures/evidence (with canonical NAR
      digests `sha256:<hex>` from Nix NAR hashes) through core store-path
      distribution
    And it never carries secrets in graph/action/evidence payloads
    And it never runs arbitrary host commands outside the sandbox or an
      unsandboxed build
```

---

## Feature: Verifier port responsibilities and explicit rebuild metadata

```gherkin
@build @adapter @verifier @adr-082
Feature: Verifiers verify outputs and provide canonical comparable digests

  Scenario: verification request and outcome
    Given a `BuildVerificationRequest` with step, graph digest, required
      verification mode, signed result and adapter config
    When `BuildStepVerifierPort::verify` runs
    Then it validates request/result identity and graph/step match
    And it returns mode, verified flag, canonical output digests and optional
      bounded detail
    And it rejects unsupported verification modes (including a result whose
      status is not succeeded)

  Scenario: canonical digests and rebuild comparison
    Given a produced result
    Then `canonical_digests` returns sorted output-name/canonical-digest pairs
      using canonical content/NAR digests, never timestamped transfer/manifest
      hashes
    And output sets and digests are normalized; duplicate output names with
      conflicting digests are a typed verification failure
    And `compare_rebuild_outputs` requires identical output sets and every
      digest to match, order-independent
    And the coordinator, not the adapter verifier, selects and dispatches the
      independent second builder and owns the campaign state transition

  Scenario: Nix rebuild-verifiability metadata is explicit
    Then fixed-output Nix steps are marked `ContentAddressed`
    And normal Nix derivations are marked `Comparable` only when their
      derivation name is listed in planner setting `rebuild_verify_names`
      (comma/whitespace-separated, each name bounded <=256 characters)
    And all other steps remain `NotSupported`
    And rebuild comparability is never inferred from derivation JSON or graph
      shape
    And a missing verifier/metadata/second builder is typed
      `build.verification_unsupported`/`build.verification_failed`, never a
      downgrade

  Scenario: output evidence and provenance contract
    Given `BuildOutputEvidence`
    Then it carries output name, `reference: BuildContentRef` (`StoreClosure`
      with `StoreClosureRef` for native Nix outputs or `Artifact` with
      `ArtifactRef` for opaque content), `canonical_digest`,
      `BuildProvenance` (step/graph/builder/adapter/action digest, sorted
      unique input digests, optional lease/fencing), `VerificationRecord` and
      optional builder signature
    And `StoreClosureRef` carries root, 64-hex BLAKE3 `closure_digest`,
      `source_node_id` and optional `source_ticket`
    And signature verification binds the provenance builder node id
    And canonical digests use `<algorithm>:<lowercase hex>` with 32..=128 even
      hex characters; NAR/content digests are `sha256:<hex>` and artifact/
      closure content hashes also use BLAKE3 (`blake3:<hex>`)
    And `ArtifactRef` (opaque content only) carries content hash, size,
      optional id/native locator/transfer manifest hash/source ticket and
      bounded signatures (manifest hash is a generic transfer handle, not
      output identity)
```

---

## Feature: Typed errors and no silent downgrade

```gherkin
@build @errors @adr-002 @adr-080
Feature: Adapter and core failures use stable build.* codes

  Scenario: stable machine codes
    Then build failures map to stable `build.*` codes:
      | code | class |
      | build.adapter_unsupported | adapter/action/schema unsupported |
      | build.graph_invalid | malformed/cyclic/corrupt graph or envelope |
      | build.not_distributable | IFD/unsupported shape/policy not allowed |
      | build.verification_unsupported | verification mode/step unsupported |
      | build.feature_unsupported | required feature/unsandboxed unsupported |
      | build.no_eligible_builder | no eligible trusted candidate |
      | build.plan_mismatch | plan/hash/graph/identity mismatch |
      | build.input_unavailable | input missing/transfer failure |
      | build.input_untrusted | input signature/trust/manifest failure |
      | build.output_mismatch | output path/name/identity mismatch |
      | build.output_conflict | conflicting output/attempt |
      | build.output_corrupt | output content/digest corrupt |
      | build.verification_failed | verification/rebuild comparison failed |
      | build.execution_failed | local build command failed |
      | build.disk_full | disk preflight/storage exhaustion |
      | build.lease_expired | lease expired before completion |
      | build.lease_conflict | malformed/duplicate/conflicting lease |
      | build.stale_fencing | stale fencing token/authority epoch |
      | build.slot_exhausted | builder slots/fairness reservation exhausted |
      | build.quota_exceeded | coordinator quota/explicit grant exceeded |
      | build.cancelled | step/campaign cancelled |
      | build.timeout | step/operation timed out |
      | build.builder_untrusted | builder not trusted/authorized |
      | build.builder_offline | builder offline/unreachable |
      | build.state_inconsistent | corrupt/inconsistent campaign/builder state |
      | build.resume_mismatch | changed plan/verification/source on resume |
      | build.authority_lost | coordinator authority lost/superseded |
      | build.policy_denied | build policy denied action |
      | build.approval_required | approval bound to plan hash required |
    And `BuildFailure` validates `build.*` codes/details and rejects unknown
      codes (`build.future_code` cannot be reconstructed)

  Scenario: error contract mapping
    Then `build.graph_invalid` maps to kind `invalid_input` (exit 2)
    And plan/resume/state/lease/fencing/output-conflict failures map to
      `conflict` (exit 4)
    And adapter/not-distributable/verification/feature/no-eligible/policy/
      approval/cancelled failures map to `refused` (exit 3)
    And untrusted input/builder and authority-lost map to `auth` (exit 1)
    And input unavailable/offline/slot/quota/disk-full map to `unavailable`
      (exit 4)
    And timeout maps to `timeout` (exit 4) and other build failures to
      `deployment` (exit 1)
    And retryability is carried explicitly; no opaque `anyhow!` failure is
      used in core build paths
```

---

## Feature: Content transfer, store closures, GC roots and generic artifacts

```gherkin
@build @artifacts @store-path @gc-root @adr-066 @adr-080 @adr-084
Feature: Builds reuse core store closures and generic artifacts with explicit GC-root leases

  Scenario: transfer port contract
    Given `BuildContentTransferPort`
    Then `has_reference` checks verified local presence for a `BuildContentRef`
      (store closure or generic artifact)
    And `materialize_reference` delta-pulls/materializes an input reference
      and returns bytes transferred
    And `verify_reference_digest` verifies a remote store closure
      digest/manifests/chunks/NAR stream (no import) and returns the canonical
      output digest without trusting a same-path local store entry; generic
      artifact verification returns `None` when unsupported
    And `publish_output` publishes one output store closure/evidence (or
      generic artifact for opaque adapters)
    And `prepare_external_input` turns `/nix/store/...` locators into store
      closures and opaque locators into generic artifact refs or `None`
    And `put_graph`/`fetch_graph` store/fetch the content-addressed graph
      document via generic artifacts
    And `cached_outputs`/`cached_outputs_with_trust` return verified cache
      presence for a step's outputs under the required verification mode,
      verifying signed `BuildOutputEvidence` against plan trust/local identity
      and rebuilding legacy unsigned cached records
    And `acquire_gc_roots`/`release_gc_roots`/`has_gc_roots` manage explicit
      `GcRootLease` records (bounded entries, validated store paths,
      idempotent release); builder retained results keep leases and serving
      references active while `BuildStepResultAck.retain_outputs = true`
    And large graphs/evidence/logs are referenced by digest, not embedded in
      signed protocol frames

  Scenario: local store and remote transfer composition
    Then local graph/blob content is stored under
      `<state>/shared/build-artifacts/{graphs,blobs}` atomically and verified
      on read; store closure staging/published roots use
      `<state>/shared/store/...`
    And production wiring composes `RemoteBuildArtifactTransfer` with core
      `StoreDistributionService` for native closures and the generic artifact
      service for graph documents/opaque adapter content
    And cross-node graph-document/opaque transfer with remote builders fails
      typed `artifact.unavailable` during dispatch/transfer when `[artifacts]`
      is disabled; native closures require neither `[artifacts]` nor `[cache]`
    And output publication TTL comes from
      `[store.cleanup].published_root_ttl_secs`; accepted outputs stay
      published until TTL while rejected/unservable results release serving
      references
    And GC-root lease release is attempted on completion/failure/cancel;
      failure is logged best-effort and may leave roots requiring manual
      cleanup

  Scenario: adapter boundary guard
    Then `crates/nod-domain/src/build/*` and `nod-domain/src/ports/build.rs`
      contain no `nix`, `std::process`, `command::new` or `nod_infrastructure`
      references in production code
    And application build modules (`build.rs`, `build_campaign.rs`,
      `build_placement.rs`, `build_protocol.rs`, `build_worker.rs`,
      `gitops_build.rs`, `operations/build.rs`) contain no vendor-specific
      logic
    And `nod-domain`/`nod-application` manifests do not depend on
      `nod-infrastructure`
    And a complete second non-Nix test adapter (`test`/`test.action`) runs
      plan preview, signed two-builder campaign execution, artifact transfer,
      status and coordinator restart/resume end-to-end through the same SPI
    And native store-closure build flows with artifacts disabled are covered
      by `crates/nod-infrastructure/tests/build_store_closure.rs`
```

---

## Feature: Plugging in another build system

```gherkin
@build @adapter @extensibility @adr-080
Feature: A new build system is added by registering an adapter, not editing core

  Scenario: implementing an adapter
    Given a new `BuildSystemAdapter` implementation
    When it returns its validated `BuildSystemDescriptor` and optional
      planner/executor/verifier ports
    And it is registered in the runtime adapter registry/config adapters
    Then `[build].adapters`/`nod.node.build.adapters` enable its id
    And it can plan `BuildGraph`s with its own `ActionKind`/schema versions,
      execute steps through the executor sandbox and verify outputs/provide
      canonical digests
    And it declares platforms, features, isolation/network policies,
      verification modes and rebuild metadata explicitly
    And core `domain`/`application` code requires no changes and no vendor
      names enter plans, graphs, campaign state or events
```

---

## Verification evidence

- Descriptor/config/graph/plan/state/lease/scheduler/verifier unit and
  property tests: `crates/nod-domain/src/build/*`, `nod-domain/tests/build_hardening_properties.rs`.
- Nix adapter planner/executor/verifier and local execution:
  `crates/nod-infrastructure/tests/build_distributed.rs` (planner graph/FOD/
  features/no-build, local executor export/GC-root release, verifier
  content-addressed/rebuild metadata, preview fallback never builds,
  custom adapter proof).
- Second non-Nix adapter end-to-end and vendor-isolation guard:
  `crates/nod-infrastructure/tests/build_adapter_agnosticism.rs`.
- D4 hardening/failure-injection/crash matrices and protocol codec/fuzz
  hardening: `crates/nod-infrastructure/tests/build_hardening.rs`,
  `crates/nod-protocol/tests/build_protocol_hardening.rs`.
- Store-closure build flows with artifacts disabled:
  `crates/nod-infrastructure/tests/build_store_closure.rs`.
- Benchmark baseline and limits:
  `docs/performance/distributed-build-benchmark.md` (orchestration/local
  baseline, not real store-path transport) and
  `docs/performance/store-path-benchmark.md` (real Iroh store-path transport).
