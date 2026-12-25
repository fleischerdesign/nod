# ADR-080: Distributed Build Graph Protocol, Adapter SPI and Nix Boundary

- **Status:** Accepted
- **Date:** 2026-12-25
- **Deciders:** maintainers
- **Refines:** ADR-005 (fleet concurrency), ADR-066 (artifacts, iroh-blobs and Nix store transfer), ADR-071 (evaluate once, realize once), ADR-077 (builder pool placement and artifact distribution)
- **Related:** ADR-063 (capability model and open taxonomies), ADR-069 (coordinator/worker boundary), ADR-075 (unified runtime and runtime-only nodes), ADR-081 (distributed build leases, fencing, protocol feature and configuration), [distributed-build-d0-spike.md](../performance/distributed-build-d0-spike.md), [gitops-builder-placement-and-distribution.spec.md](../spec/gitops-builder-placement-and-distribution.spec.md)

## Context

GitOps 2.0 fans out whole closures across a builder pool (ADR-077): one
target closure is still built by one builder's Nix invocation, and splitting a
single closure across builders was explicitly a non-goal. The distributed
build capability is the next goal: evaluate one pinned source into a
deterministic, build-system-agnostic `BuildGraph`, schedule its independent
steps across builders under nod leases/trust/policy, and distribute the
resulting outputs through the existing artifact plane.

D0 had to validate the two plausible integration models before D1 product
code:

1. a **generic graph protocol** where a build-system adapter (Nix first)
   extracts a DAG, nod schedules steps with signed leases/fencing and moves
   inputs/outputs through the existing content-addressed artifact plane, and
   each builder executes one step locally; or
2. a **Nix remote-store protocol over Iroh adapter**, where Nix itself
   schedules derivations against a remote store over the nod transport.

D0 also had to validate the Nix CLI graph surface that a Nix adapter can rely
on across the repository's environment, classify non-distributable shapes and
define the adapter/domain boundary before any product code.

## Decision

### 1. Generic graph protocol is the core; Nix remote-store is not the first adapter

The core distributed build protocol, domain model, scheduler, leases, trust,
verification and artifact flow are build-system-agnostic. The first adapter is
a Nix adapter implemented as a planner/executor/verifier behind
`BuildPlannerPort`/`BuildStepExecutorPort`/`BuildStepVerifierPort`; no Nix
types, paths, command strings or derivations enter `nod-domain` or
`nod-application` (per the hexagonal invariants).

A Nix remote-store-over-Iroh adapter is deferred and is not part of D1–D3. It
may later be added as a separate adapter if a concrete Nix-native use case
justifies it; it must not replace or leak into the generic graph protocol.

Rationale from D0 (see the spike notes for commands and numbers):

- The repository already has the pieces the generic path needs: canonical
  signed artifacts (`ArtifactManifest`, BLAKE3 chunk manifests, Nix
  signatures/trust, Iroh blobs data plane, GC roots, idempotency journal),
  signed node identity/grants/permits, policy/approvals/audit/events/metrics,
  and runtime-only nodes. A remote-store adapter would bypass or duplicate
  that model and would need its own signed-request to Nix daemon/remote-store
  bridge.
- Lix 2.95.2 (the repository flake dev shell) and Lix 2.95.4 (this host) do
  not support content-addressed or impure derivations (`error: ca derivations
  are not supported in Lix`, `error: impure derivations are not supported in
  Lix`) and do not recognize the `ca-derivations`, `dynamic-derivations` or
  `impure-derivations` experimental feature names. A remote-store adapter
  would inherit Nix/Lix wire-protocol and feature skew; the generic protocol
  only depends on the smaller, observable CLI JSON/evaluation surface and can
  reject unsupported shapes deterministically.
- Nix's remote-store/daemon protocol does not carry nod leases, fencing
  tokens, campaign authority, per-step verification policy, approvals or
  audit/usage attribution. Steps scheduled by Nix would still need nod-side
  provenance and policy before activation.
- The generic path reuses the existing single-builder closure build as the
  deterministic fallback (ADR-071/077), so distributed build is additive and
  `off` keeps today's behavior unchanged.
- Cost accepted: the Nix adapter extracts the graph and the coordinator
  schedules steps rather than Nix's own scheduler. D0 measured the overhead:
  graph extraction is ~50–100 ms for 3–257 steps on this host, and per-step
  local `nix-store --realise` invocation costs ~20 ms even for a no-op and
  ~63 ms for a tiny step in a fresh custom store, while a batched plain `nix
  build` of 65 tiny steps took ~0.54 s versus ~4.2 s serialised per-step
  execution. The scheduler therefore needs to dispatch ready steps
  concurrently and support batching small steps per lease/builder (D2), as
  the design brief already requires; these costs are CPU/process overhead, not
  network costs.

### 2. Adapter SPI and descriptor boundary

- `BuildSystemDescriptor` is runtime-registered and open: adapter id,
  descriptor/action schema versions, supported verification modes,
  platform/system/feature labels, executability/isolation constraints,
  rebuild-verifiability declaration and adapter metadata. Capabilities and
  features remain open validated strings advertised in `NodeDescriptor`, never
  closed core enums.
- The core owns `BuildRequest`, `BuildGraph`, `BuildStep`, `BuildOutputSpec`,
  `BuildRequirements`, `ArtifactRef`/evidence, canonical step ordering and graph
  digest canonicalisation. Action payloads are opaque, bounded,
  content-addressed bytes with adapter id, action kind and schema version;
  core validates envelopes and requirements, never action contents.
- `BuildPlannerPort::plan` is deterministic for the same pinned source,
  inputs and config and must not build to plan. Evaluation that requires
  import-from-derivation/build, or an unsupported shape, returns
  `NotDistributable`/typed errors before any step builds; `auto` falls back
  to the existing single-builder closure path and `required` fails typed.
- `BuildStepExecutorPort` rejects unsupported adapter/action schema, feature,
  isolation or verification requirements before side effects. The Nix
  adapter's executor materialises inputs into the local store through the
  existing verified artifact/store path, invokes local Nix sandboxed builds
  for the step's declared outputs, checks outputs against declared
  paths/identities, exports artifacts/evidence and leaves outputs present for
  dependent steps/the final closure builder. It has no implicit network
  except an explicit allowed FOD/network policy and never carries secrets in
  graph/action/evidence payloads.
- Input presence can reuse `NixStorePort::has_store_path` (already present);
  artifact fetch/import/publish/trust reuse the artifact service. GC-root
  release and multi-output artifact packaging are not yet exposed by the
  existing artifact ports and remain explicit D1/D2 extensions (see Open
  questions).

### 3. Nix adapter graph extraction and classification

The Nix adapter uses the stable Nix CLI JSON surface validated in D0 on Lix
2.95.2 and 2.95.4:

- Graph extraction: `nix derivation show -r <installable>` prints a JSON
  object keyed by `.drv` store path. Observed fields are `args`, `builder`,
  `env`, `inputDrvs` (map of `.drv` path to `{outputs: [names],
  dynamicOutputs: {}}`), `inputSrcs`, `name`, `outputs` (map of output name
  to `{path}` or FOD `{path, hash, hashAlgo}`) and `system`.
- `nix build --dry-run --json` is **not** a graph API: it reports only
  top-level installables and derivations currently needing build (already
  valid inputs are omitted). `nix eval --raw .#attr.drvPath` and
  `nix path-info --derivation` return only the top-level derivation path.
- `nix derivation show` also accepts a `.drv` store path, an output job path
  (resolving its deriver) and `--store <root>`; a builder can therefore
  inspect a materialised derivation graph locally without remote-store
  protocol.
- Required system features are carried as the whitespace-separated
  `env.requiredSystemFeatures` string (observed `"big-parallel kvm"`), not a
  top-level JSON field. The adapter parses them into open feature labels and
  compares them with the builder's advertised/declared features; a host
  lacking a feature is ineligible before dispatch (Nix itself also rejects
  the local build with a clear feature/set mismatch).
- Multi-output derivations expose every output in `outputs` and list selected
  output names in a dependent's `inputDrvs.<drv>.outputs` (verified with a
  `dev`-consuming parent). Output references are by name.
- Fixed-output derivations are detected by `outputs.<name>.hash` +
  `hashAlgo` and/or `env.outputHash`/`outputHashAlgo`/`outputHashMode`; the
  fixed path/hash provides the expected output identity. They are classified
  as network-required FOD steps and permitted only under explicit FOD/network
  policy, with hash verification.
- IFD is detected by evaluating with
  `--option allow-import-from-derivation false --option eval-cache false`.
  Without the cache override a previously cached evaluation can bypass a
  later disabled-IFD check (reproduced with `nix derivation show`). Default
  IFD evaluation builds intermediate derivations during evaluation; disabled
  detection fails before building. The planner must not allow IFD builds.
- Impure evaluation is not permitted: the adapter never passes `--impure`.
  In pure mode `builtins.currentSystem` is missing and `builtins.getEnv`
  yields an empty value; with `--impure` the same fixture produces a
  different derivation. There is no marker in derivation JSON for a source
  expression that called an impure builtin under pure mode, so the adapter
  contract is pure evaluation only plus typed rejection of explicit impure
  requests/shapes; this limitation is recorded as a risk.
- Content-addressed derivations and impure derivations are rejected by Lix
  before graph materialisation; dynamic derivation edges are represented by
  `inputDrvs.<drv>.dynamicOutputs` (empty map on ordinary graphs). The
  adapter rejects any non-empty `dynamicOutputs` or unsupported/unknown shape
  as not distributable/typed unsupported; CppNix fixtures for CA/dynamic
  shapes remain a CI/D1 validation constraint because no CppNix binary is
  installed here.
- Evaluation instantiates `.drv` files (and copies a path-flake source) into
  the store even when no output builds; this is a store side effect of graph
  extraction, not a build. Plan preview must not build or activate; D1/D2
  must manage GC roots for pinned source/derivations used by a campaign and
  document the store metadata side effect.

Classification summary:

| Shape | Representation / detection | D0 classification |
|---|---|---|
| Normal derivation | `inputDrvs`/`outputs`/`system` JSON | Distributable graph step |
| Multi-output | `outputs` map; dependent `inputDrvs.*.outputs` | Distributable; output refs by name |
| Fixed-output (FOD) | output `hash`/`hashAlgo`, env `outputHash*` | Distributable only under explicit FOD/network policy; content hash verified |
| Required features | `env.requiredSystemFeatures` split on whitespace | Requirements/feature eligibility; missing feature rejects/refuses |
| IFD | eval fails with IFD disabled and fresh cache | `NotDistributable`/fallback (`auto`) or typed failure (`required`); never build during plan |
| Impure | pure eval only; explicit `--impure` forbidden; Lix rejects `__impure` | Not distributable/typed unsupported; pure-eval limitation recorded |
| CA derivation | Lix rejects `__contentAddressed`; CppNix untested | Unsupported on Lix (`build.adapter_unsupported`/not distributable); verification mode only where descriptor supports it |
| Dynamic derivation | `dynamicOutputs` non-empty; Lix feature unavailable | Not distributable/typed unsupported |
| Cycles/corrupt/unknown graph | CLI/graph validation failure | Typed graph error before steps |

### 4. Verification modes

Verification policy is enforced per step/campaign and may be strengthened by
config/policy, never silently weakened. Unsupported policy/adapter
combinations fail typed (`build.verification_unsupported`):

- **TrustedBuilder**: builder node is explicitly trusted through existing
  trust/grants/policy; verify node identity, lease/fencing, builder
  signature, declared output paths/identities and signed artifact
  provenance/evidence (same trust model as `exec.build` and existing artifact
  manifest/Nix signature checks).
- **ContentAddressed**: adapter supplies/derives expected output content
  identity/digest (FOD hash today; CA derivations only where a validated
  adapter/runtime supports them), and the coordinator verifies exported
  artifact content/NAR hash and path/identity before accepting it. Existing
  artifact trust already exempts content-addressed Nix paths from Nix
  signatures while still checking content hashes and manifest signatures.
  Ordinary non-CA/non-FOD derivations have no pre-build content digest on
  Lix; requesting this mode for them is a typed unsupported combination
  rather than a silent downgrade.
- **RebuildVerify**: adapter marks a step rebuildable/comparable (declared in
  descriptor/policy; Nix derivation JSON has no static determinism marker,
  so eligibility is explicit policy/adapter metadata, not inferred), and the
  coordinator executes an independent second build on another eligible
  builder and compares canonical output digests (NAR/content digests, not the
  timestamped artifact manifest hash). Equality is required; mismatch/missing
  capability is a typed verification failure/quarantine with no activation.
  D3 implements this workflow in `build-rebuild-verification.spec.md` using
  explicit step metadata and the adapter canonical-digest verifier port.

### 5. Rejected alternatives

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
- **Treating fix-output or CA paths as generic trusted-builder outputs** —
  fixed hashes must be verified; CA/dynamic/impure shapes are rejected where
  the runtime cannot represent them.

## Consequences

- D1 can build the core graph/plan/SPI and the local Nix adapter against a
  validated CLI surface and deterministic rejection rules; no product code
  depends on the Nix remote-store protocol.
- The Nix adapter must carry adapter-specific extraction/classification and
  output/executor logic in `infrastructure`; core stays Nix-free and the
  second test adapter can prove the SPI.
- Per-step scheduling overhead is real on small steps: D2 must parallelise
  ready steps and batch small steps to avoid multiplying per-step process
  and manifest/transfer costs; the artifact plane's existing batching/cache
  read-through remains optional and policy-controlled.
- Some Nix shapes remain unavailable in this environment (CA, impure, dynamic
  on Lix); they fail closed today and need CppNix/CI fixtures before they can
  ever be admitted as distributable.
- The approved refinements recorded in the spike notes are folded into the
  binding design brief and D1: multi-output artifact packaging is one artifact
  per output/closure with evidence listing all output refs, GC-root lifecycle
  uses an explicit lease/release API, Nix rebuild verifiability is explicit
  adapter metadata (FOD content hashes or an explicit opt-in list, never
  inferred), and CppNix compatibility remains a CI constraint.
