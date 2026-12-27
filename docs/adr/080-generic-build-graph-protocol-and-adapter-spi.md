# ADR-080: Distributed Build Graph Protocol, Adapter SPI and Nix Boundary

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-25
- **Deciders:** maintainers
- **Refines:** ADR-005 (fleet concurrency), ADR-066 (artifacts, iroh-blobs and Nix store transfer), ADR-071 (evaluate once, realize once), ADR-077 (builder pool placement and artifact distribution)
- **Related:** ADR-063 (capability model and open taxonomies), ADR-069 (coordinator/worker boundary), ADR-075 (unified runtime and runtime-only nodes), ADR-081 (distributed build leases, fencing, protocol feature and configuration), ADR-082 (verification modes and rebuild verification), ADR-083 (builder federation and shared builders), [distributed-build-d0-spike.md](../performance/distributed-build-d0-spike.md), [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md), [build-system-adapter-contract.spec.md](../spec/build-system-adapter-contract.spec.md), [distributed-build-core.spec.md](../spec/distributed-build-core.spec.md)


> **Amended 2026-12-27 (ADR-084):** native Nix step inputs/outputs/external
> inputs use `BuildContentRef::StoreClosure(StoreClosureRef)` and core
> store-path distribution (`store-path-v1`) with signed closure/NAR evidence;
> generic artifacts (`iroh-blobs`) carry graph documents and non-Nix opaque
> adapter content. Graph/plan/lease/result/message schema versions are 2,
> the protocol feature is `build-graph-v2`, and builder role validation uses
> `store.serve`, node identity and enabled Iroh rather than `[artifacts]`.
> Cross-node distributed graph builds still require `[artifacts]` for graph
> documents/opaque content and fail typed `artifact.unavailable` during
> dispatch/remote transfer when disabled. Rebuild comparison verifies remote
> closure digests/NAR streams without import using canonical content/NAR
> digests, never timestamped manifest hashes; `retain_outputs` keeps retained
> outputs leased/served until final ack, cached evidence is verified against
> plan trust/local identity with legacy unsigned records rebuilt, and
> local/self closure verification requires a bound store-distribution service.
> The D4 orchestration benchmark is historical; real store-path transport is
> measured in [store-path-benchmark.md](../performance/store-path-benchmark.md).

## Context

GitOps 2.0 fans out whole closures across a builder pool (ADR-077): one
target closure is built by one builder's Nix invocation, and splitting a
single closure across builders was explicitly a non-goal in that effort. The
distributed build capability evaluates one pinned source into a deterministic,
build-system-agnostic `BuildGraph`, schedules its independent steps across
builders under nod leases/trust/policy, and distributes native store closure
outputs through core store-path distribution and opaque content (graphs,
non-Nix adapter payloads) through generic artifacts. It is implemented complete through D4
(ADR-080–083, the four distributed build specs and the D0/D4 benchmark notes).

D0 validated the two plausible integration models before product code:

1. a **generic graph protocol** where a build-system adapter (Nix first)
   extracts a DAG, nod schedules steps with signed leases/fencing and moves
   inputs/outputs through core store-path distribution (generic opaque
   content through artifacts), and each builder executes one step locally; or
2. a **Nix remote-store protocol over Iroh adapter**, where Nix itself
   schedules derivations against a remote store over the nod transport.

D0 also validated the Nix CLI graph surface a Nix adapter can rely on across
the repository's environment, classified non-distributable shapes and defined
the adapter/domain boundary. The measurements are recorded in
[distributed-build-d0-spike.md](../performance/distributed-build-d0-spike.md).

## Decision

### 1. Generic graph protocol is the core; Nix remote-store is not an adapter

The core distributed build protocol, domain model, scheduler, leases, trust,
verification and artifact flow are build-system-agnostic. The first adapter is
a Nix adapter implemented as a planner/executor/verifier behind
`BuildPlannerPort`/`BuildStepExecutorPort`/`BuildStepVerifierPort`; no Nix
types, paths, command strings or derivations enter `nod-domain` or
`nod-application` (enforced by the vendor-isolation guard test in
`crates/nod-infrastructure/tests/build_adapter_agnosticism.rs`, including
manifest dependency checks).

A Nix remote-store-over-Iroh adapter remains out of scope and is not part of
the distributed build program. It may later be added as a separate adapter if
a concrete Nix-native use case justifies it; it must not replace or leak into
the generic graph protocol. Rationale from D0 and the final implementation:

- The repository already has the pieces the generic path needs: canonical
  signed store closures/manifests (`StoreClosureRef`, `StorePathManifest`,
  closure digest/NAR verification, GC-root leases, shared staging, idempotency
  journal), signed node identity/grants/permits, policy/approvals/audit/events/
  metrics, and runtime-only nodes. A remote-store adapter would bypass those
  models and would need its own signed-request bridge to a Nix daemon/
  remote-store protocol.
- Lix 2.95.2 (the repository flake dev shell) and Lix 2.95.4 (the D0 host) do
  not support content-addressed or impure derivations (`error: ca derivations
  are not supported in Lix`, `error: impure derivations are not supported in
  Lix`) and do not recognize the `ca-derivations`, `dynamic-derivations` or
  `impure-derivations` experimental feature names. A remote-store adapter
  would inherit Nix/Lix wire-protocol and feature skew; the generic protocol
  depends on the smaller observable CLI JSON/evaluation surface and rejects
  unsupported shapes deterministically.
- Nix's remote-store/daemon protocol does not carry nod leases, fencing
  tokens, campaign authority, per-step verification policy, approvals or
  audit/usage attribution. Steps scheduled by Nix would still need nod-side
  provenance and policy before activation.
- The generic path reuses the existing single-builder closure build as the
  deterministic fallback (ADR-071/077), so distributed build is additive and
  `off` keeps the pre-distributed behavior unchanged.
- Cost accepted: graph extraction is ~50–100 ms for 3–257 steps on the D0
  host, and per-step local `nix-store --realise` invocation costs ~20 ms even
  for a no-op and ~63 ms for a tiny step in a fresh custom store, while a
  batched plain `nix build` of 65 tiny steps took ~0.54 s versus ~4.2 s
  serialised per-step execution. The D4 benchmark baseline re-measured the
  release-build orchestration/planner/transfer costs in
  [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md).
  The scheduler dispatches independent ready steps concurrently and supports
  batching small steps per lease/builder; these costs are CPU/process overhead,
  not network costs.

### 2. Adapter SPI and descriptor boundary

- `BuildSystemDescriptor` is runtime-registered and open: adapter id,
  adapter/descriptor/action schema versions, supported verification modes,
  platform/feature labels, isolation/network policies, rebuild-verifiability
  support and bounded adapter metadata. Build-system ids, capabilities,
  features and platforms remain open validated strings advertised in
  `NodeDescriptor`, never closed core enums. `VerificationMode`,
  `IsolationPolicy`, `NetworkPolicy` and the rebuild marker are closed because
  they are protocol/state semantics.
- The core owns `BuildRequest`, `SourcePin`, `BuildGraph`, `BuildStep`,
  `BuildInput`, `BuildOutputSpec`, `BuildRequirements`, `ActionEnvelope`,
  `ArtifactRef`, `BuildContentRef` (generic artifact or native store closure),
  `StoreClosureRef`, `BuildOutputEvidence`, `BuildProvenance`, usage and
  graph/plan digests. Action payloads are opaque, bounded, content-addressed bytes
  with adapter id, action kind and schema version; core validates envelopes
  and requirements, never action contents. Request/graph/step metadata maps
  are bounded and reject secret-like keys.
- `BuildPlannerPort::plan` is deterministic for the same pinned source,
  inputs and config and must not build to plan. Evaluation that requires
  import-from-derivation/build, or an unsupported shape, returns
  `NotDistributable`/typed errors before any step builds; `auto` falls back to
  the existing single-builder closure path and `required` fails typed.
- `BuildStepExecutorPort` rejects unsupported adapter/action schema, feature,
  isolation, network or verification requirements before side effects. The Nix
  adapter's executor materialises inputs into the local store through the
  existing verified artifact/store path, invokes local Nix sandboxed builds
  for the step's declared outputs, checks outputs against declared
  paths/identities, publishes per-output store closures/evidence (or generic
  artifact evidence for opaque content) and leaves outputs present for
  dependent steps/the final closure builder. It has no implicit
  network except an explicit allowed FOD/network policy and never carries
  secrets in graph/action/evidence payloads.
- `BuildContentTransferPort` covers input presence/fetch, canonical remote
  closure/artifact digest verification, per-output publish, content-addressed
  graph storage/fetch, output cache presence and explicit GC-root lease/release
  (`GcRootLease`); production wiring composes core store-path distribution with
  the generic artifact service (`RemoteBuildArtifactTransfer`) so
  `BuildContentRef::StoreClosure` uses delta store pulls/publishing and
  `BuildContentRef::Artifact` uses generic artifacts/graphs. Adapters map native
  identities into `BuildContentRef`/`CanonicalDigest`/`NativeLocator` values.
- The complete adapter contract, bounds and error mapping are recorded in
  [build-system-adapter-contract.spec.md](../spec/build-system-adapter-contract.spec.md).
  A second non-Nix test adapter proves the SPI end-to-end in
  `crates/nod-infrastructure/tests/build_adapter_agnosticism.rs` (plan,
  signed leases, two-builder DAG execution, artifact transfer, status, and
  coordinator restart/resume without any vendor hooks).

### 3. Nix adapter graph extraction and classification

The Nix adapter uses the stable Nix CLI JSON surface validated in D0 on Lix
2.95.2 and 2.95.4:

- Graph extraction: `nix derivation show -r <installable>` prints a JSON
  object keyed by `.drv` store path. Observed fields are `args`, `builder`,
  `env`, `inputDrvs` (map of `.drv` path to `{outputs: [names],
  dynamicOutputs: {}}`), `inputSrcs`, `name`, `outputs` (map of output name
  to `{path}` or FOD `{path, hash, hashAlgo}`) and `system`. The adapter
  normalizes both the Lix map and Nix 2.34 format 4 (`derivations` wrapper
  with relative store-path keys/outputs).
- `nix build --dry-run --json` is **not** a graph API: it reports only
  top-level installables and derivations currently needing build (already
  valid inputs are omitted). `nix eval --raw .#attr.drvPath` and
  `nix path-info --derivation` return only the top-level derivation path.
- `nix derivation show` also accepts a `.drv` store path, an output path
  (resolving its deriver) and `--store <root>`; a builder can inspect a
  materialised derivation graph locally without a remote-store protocol.
- Required system features are carried as the whitespace-separated
  `env.requiredSystemFeatures` string (observed `"big-parallel kvm"`), not a
  top-level JSON field. The adapter parses them into open feature labels and
  compares them with the builder's advertised/declared features; a host
  lacking a feature is ineligible before dispatch (Nix itself also rejects
  the local build with a clear feature/set mismatch).
- Multi-output derivations expose every output in `outputs` and list selected
  output names in a dependent's `inputDrvs.<drv>.outputs` (verified with a
  `dev`-consuming parent). Output references are by name; packaging is one
  content reference/evidence record per output/closure.
- Fixed-output derivations are detected by `outputs.<name>.hash` +
  `hashAlgo` and/or `env.outputHash`/`outputHashAlgo`/`outputHashMode`; the
  fixed path/hash provides the expected output identity. They are classified
  as network-required FOD steps and permitted only under explicit FOD/network
  policy, with hash verification (only sha256 verified in this adapter).
- IFD is detected by evaluating with
  `--option allow-import-from-derivation false --option eval-cache false`.
  Without the cache override a previously cached evaluation can bypass a
  later disabled-IFD check (reproduced with `nix derivation show`). Default
  IFD evaluation builds intermediate derivations during evaluation; disabled
  detection fails before building. The planner never allows IFD builds.
- Impure evaluation is not permitted: the adapter never passes `--impure`.
  In pure mode `builtins.currentSystem` is missing and `builtins.getEnv`
  yields an empty value; with `--impure` the same fixture produces a
  different derivation. There is no marker in derivation JSON for a source
  expression that called an impure builtin under pure mode, so the adapter
  contract is pure evaluation only plus typed rejection of explicit impure
  requests/shapes; this limitation is documented and tested.
- Content-addressed derivations and impure derivations are rejected by Lix
  before graph materialisation; dynamic derivation edges are represented by
  `inputDrvs.<drv>.dynamicOutputs` (empty map on ordinary graphs). The adapter
  rejects any non-empty `dynamicOutputs` or unsupported/unknown shape as not
  distributable/typed unsupported; CppNix fixtures for CA/dynamic shapes
  remain a CI constraint because no CppNix binary is installed in this
  repository's environment.
- Evaluation instantiates `.drv` files (and copies a path-flake source) into
  the store even when no output builds; this is a store side effect of graph
  extraction, not a build. Plan preview never builds or activates; campaign
  GC-root leases cover pinned source/derivations used by a campaign
  (best-effort release on cleanup, see ADR-081 limits).

Classification summary (final implementation):

| Shape | Representation / detection | Classification |
|---|---|---|
| Normal derivation | `inputDrvs`/`outputs`/`system` JSON | Distributable graph step |
| Multi-output | `outputs` map; dependent `inputDrvs.*.outputs` | Distributable; output refs by name; one content reference/evidence per output |
| Fixed-output (FOD) | output `hash`/`hashAlgo`, env `outputHash*` | Distributable only under explicit FOD/network policy; expected content hash verified (`ContentAddressed`, `sha256` only) |
| Required features | `env.requiredSystemFeatures` split on whitespace | Open requirement/feature eligibility; missing feature rejects/refuses before dispatch |
| IFD | eval fails with IFD disabled and fresh cache | `NotDistributable`/fallback (`auto`) or typed failure (`required`); never build during plan |
| Impure | pure eval only; explicit `--impure` forbidden; Lix rejects `__impure` | Not distributable/typed unsupported; pure-mode `getEnv`-like limitation documented |
| CA derivation | Lix rejects `__contentAddressed`; CppNix untested | Unsupported on Lix (`build.adapter_unsupported`/not distributable); verification mode only where descriptor supports it |
| Dynamic derivation | `dynamicOutputs` non-empty; Lix feature unavailable | Not distributable/typed unsupported |
| Cycles/corrupt/unknown graph | CLI/graph validation failure | Typed graph error before steps |

### 4. Verification modes

Verification policy is enforced per step/campaign and may be strengthened by
config/policy, never silently weakened. Unsupported policy/adapter
combinations fail typed (`build.verification_unsupported`). The complete
verification contract, evidence/digest rules and independent rebuild workflow
are in ADR-082 and
[build-rebuild-verification.spec.md](../spec/build-rebuild-verification.spec.md):

- **TrustedBuilder**: builder node is explicitly trusted through existing
  trust/policy (`[store.trust].trusted_nodes` / plan trust policy); verify
  node identity, lease/fencing, builder signature, declared output
  paths/identities and signed store-closure provenance/evidence (manifest/
  closure signatures, Nix signature/revocation policy, NAR/closure digest).
- **ContentAddressed**: adapter supplies/derives expected output content
  identity/digest (FOD hash today; CA derivations only where a validated
  adapter/runtime supports them), and the coordinator verifies the published
  store closure NAR/closure digest and path/identity before accepting it.
  Content-addressed Nix paths are exempt from Nix signatures only under
  `[store.trust].content_addressed_exempt` plus strict CA validation
  (canonical store-path derivation/NAR-hash binding and flat/text raw-content
  proof), while content hashes, manifest signatures and closure digest still
  apply.
  Ordinary non-CA/non-FOD derivations have no pre-build content digest on
  Lix; requesting this mode for them is a typed unsupported combination
  rather than a silent downgrade.
- **RebuildVerify**: explicit adapter/step metadata marks a step
  rebuildable/comparable (Nix: FOD `ContentAddressed` or an explicit
  `rebuild_verify_names` opt-in list; never inferred), and the coordinator
  executes an independent second build on another eligible builder, verifies
  the remote closure digest/NAR stream without importing it, and compares
  canonical content/NAR digests (never a timestamped transfer/manifest hash).
  Equality is required; mismatch/missing capability is a typed verification
  failure/quarantine with no activation.

### 5. Federation, campaigns and integration

Leases, fencing, protocol feature `build-graph-v2`, schema-v2 campaign/builder
state, builder
admission, configuration, catalog/CLI/MCP operations, events/metrics/usage and
GitOps integration are recorded in ADR-081 and the specs
[distributed-build-core.spec.md](../spec/distributed-build-core.spec.md),
[gitops-distributed-build.spec.md](../spec/gitops-distributed-build.spec.md)
and
[build-federation-and-shared-builders.spec.md](../spec/build-federation-and-shared-builders.spec.md).
Federated shared builders use explicit per-coordinator grants/quotas and a
local one-slot fairness reservation without consensus or double booking
(ADR-083).

### 6. Final implementation, hardening and benchmarks

D0–D4 are complete at the documented baseline:

- domain (`crates/nod-domain/src/build/*`, `ports/build.rs`): descriptors,
  graph/plan/digests, action envelopes, scheduler primitives, leases/messages,
  campaign/builder state, verification comparison and typed errors;
  D4 model/property matrices in
  `crates/nod-domain/tests/build_hardening_properties.rs`.
- application (`crates/nod-application/src/{build,build_campaign,build_worker,build_protocol,gitops_build}.rs`,
  `operations/build.rs`, `catalog.rs`): plan/fallback selection, campaign
  coordinator, builder worker, composite protocol handler, GitOps plan/hash
  integration and `build_plan`/`build_status`/`build_cancel`/`build_builders`/
  `build_queue`/`build_leases` catalog operations.
- infrastructure (`crates/nod-infrastructure/src/build/*`,
  `node_protocol.rs`, state adapters): Nix planner/executor/verifier, local
  and remote artifact transfer, atomic campaign/builder state stores and lock,
  signed protocol transport, optional pull/claim loops; schema snapshots
  under `docs/reference/schemas/`.
- D4 hardening/failure-injection/crash-consistency matrices in
  `crates/nod-infrastructure/tests/build_hardening.rs` and
  `crates/nod-protocol/tests/build_protocol_hardening.rs`; second non-Nix
  adapter proof and vendor-isolation guard in
  `build_adapter_agnosticism.rs`; ignored release benchmarks and baseline in
  [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md);
  real-Nix VM checks `vm-gitops-distributed` and `vm-gitops-federation`.

### 7. Limits

- No splitting one atomic step/derivation across machines; one step is built
  by one builder at a time and a graph is distributed over its DAG.
- No Nix remote-store/daemon wire protocol over Iroh.
- No speculative duplicate execution (straggler speculation); the only
  intentional second execution is `RebuildVerify`.
- No arbitrary command execution, unsandboxed builds or secret provisioning
  into build steps; build isolation/network policy is adapter/local sandbox.
- Lix 2.95.x cannot represent CA/dynamic/impure derivations; CppNix has not
  been live-tested in this environment and compatibility/CA fixtures remain an
  open CI/testing constraint.
- Campaign GC-root release is best-effort during cleanup; failures are logged
  and can require manual root release. `[build].campaign_retention_secs` is
  enforced on new campaign creation in `start_campaign` (not resume/load,
  status reads or every tick): persisted terminal campaigns
  (`completed`/`failed`/`cancelled`) whose `updated_at.or(started_at)` is
  strictly older than the retention window are deleted under per-campaign
  locks; active phases, recent/at-boundary terminal campaigns, missing/future
  timestamps, the campaign id being created and busy-locked campaigns are
  retained fail-closed, already-deleted documents are ignored, and cleanup
  errors are logged via `warn` without blocking creation. There is no
  periodic background pruner.
- No consensus, leader election, distributed work-queue consensus or shared
  rollout authority; each campaign has one coordinator authority (ADR-081/083).

## Rejected alternatives

- **Nix remote-store protocol over Iroh first** — inherits Nix/Lix wire and
  feature skew, bypasses nod leases/fencing/policy/verification and does not
  serve non-Nix build systems; deferred as an optional later adapter.
- **Nix-specific graph/scheduler types in core** — violates the hexagonal
  and open-taxonomy invariants and blocks other build systems/test adapters.
- **Using `nix build --dry-run --json` as the graph API** — omits valid/
  cached inputs and returns only top-level entries; the scheduler needs the
  complete DAG from `nix derivation show -r`.
- **Allowing IFD or `--impure` planning** — builds during planning or produces
  host-dependent graphs; both violate deterministic planning and are rejected
  before steps.
- **Treating fixed-output or CA paths as generic trusted-builder outputs** —
  fixed hashes must be verified; CA/dynamic/impure shapes are rejected where
  the runtime cannot represent them.
- **Inferring rebuild comparability from derivation JSON or manifest hashes** —
  no determinism marker exists and manifest hashes are timestamped; explicit
  metadata and canonical content/NAR digests are required (ADR-082).

## Consequences

- Build-system-agnostic core and SPI with a clean Nix boundary; a second
  non-Nix adapter composes through the same registry/coordinator/worker/protocol
  and is guarded against vendor leakage.
- Per-step scheduling overhead is managed by parallel ready-step dispatch and
  optional batching; D4 baseline numbers and limits are documented in
  [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md)
  and cross-linked from the D0 spike and roadmap.
- Some Nix shapes remain unavailable in this environment (CA, impure, dynamic
  on Lix); they fail closed today and need CppNix/CI fixtures before they can
  be admitted as distributable.
- Multi-output packaging is one store closure reference/evidence per output
  (or generic artifact for opaque adapters); GC-root lifecycle uses the
  explicit lease/release port; rebuild verifiability is explicit adapter
  metadata; store-path transport benchmark and verification evidence are
  reproducible from the committed suite.
