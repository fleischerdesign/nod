# ADR-071: Evaluate Once, Realize Once — Batched Closure Builds

> **Forward note (ADR-095 revision 2, 2026-12-31 — planning only, not
> implemented):** the configuration layer's isolation proof (proof level 3,
> I3) and full-system proof (level 4) reuse this ADR's `resolve_closures` and
> the existing closure-diff pipeline instead of building a second closure
> pipeline. The layer's typed `EvaluationPort` queries supplement
> `EvaluatorPort`; they do not change deployment resolution/realization
> semantics. Source-coupling changes (embedding `self`/`./.`) must be
> attributed with closure diff rather than reported as isolation failure. See
> [ADR-095 revision 2](095-intent-compiled-configuration-overlays.md) D5/D6 and
> the [configuration-layer spec](../spec/nix-configuration-layer.spec.md).

> **Amended by GitOps 2.0 (ADRs 075–079):** the placement cascade now includes
> the `[gitops.build]` builder pool with ordered fallbacks and deterministic
> fan-out (ADR-077); previews (`nod plan`, `nod sync --plan`/`--dry-run`) no
> longer realize the executing host's closure for unit detail (ADR-076);
> approvals bind the deterministic GitOps `plan_hash`; remote builder results
> are verified and distributed through core store-path trust paths before
> activation (ADR-077, amended by ADR-084); rollouts persist/resume state and
> pull targets use signed `gitops-permit-v2` permits (ADR-078/079/084).

- **Status:** Accepted
- **Date:** 2026-12-03
- **Deciders:** maintainers
- **Amends:** ADR-003 (failure and rollback), ADR-005 (build concurrency),
  ADR-028 (reconciler pipeline)

## Context

Three defects sat on the same path and had one root cause: inspection was also
a builder.

1. **Every changed host was built twice.** `inspect_hosts` called
   `build_toplevel` per reachable host to decide drift, then discarded the
   result; `DeployFleetUseCase::run_host` built the same host again. Five
   changed hosts meant ten `nix build` invocations.
2. **Every host was built alone.** `EvaluatorPort::build_toplevel` accepts one
   attribute, so five hosts ran five independent evaluator warmups. A measured
   warm run: five singles ≈ 5 × 32 s = 160 s; one batch of five ≈ 76 s.
3. **`config.nod.build.buildHost` was ignored by `nod sync` / `nod daemon`.**
   The reconciler passed `builder: None`, so the module option only affected
   `nod build`. The same was true of `.nod.toml`
   `[hosts.<name>.build].build_host`.

The existing drift contract also had a correctness defect: a host that failed
to evaluate or build ended `RollbackTriggered`. With sync's default
`auto_rollback = true`, a failed build of an untouched host rolled it back to
the generation *before* its current one.

## Decision

### 1. Resolution and realization are separate operations

- **Resolve** evaluates what the flake declares. It returns a derivation path
  and the declared output path. It never builds; a status query, a dry run and
  a drift sweep are observation.
- **Realize** makes declared derivations present in the local store. A
  deployer only ever receives a `RealizedClosure`, never a declared path that
  may not exist.

`EvaluatorPort` gains two provided methods:

```rust
async fn resolve_closures(&self, flake_path: &Path,
    requests: &[ClosureRequest], verbose: bool)
    -> Result<Vec<TargetResult<DeclaredClosure>>, NodError>;

async fn realize_closures<'a>(&self, flake_path: &Path,
    requests: &[ClosureRequest], builder: Option<&'a BuilderHost>,
    verbose: bool)
    -> Result<Vec<TargetResult<RealizedClosure>>, NodError>;
```

Both return exactly one result per request, in request order. The outer error
belongs to no target (an unusable flake, an unlaunchable Nix); a per-target
failure belongs in that target's result. `resolve_closures` has no build
fallback — a test adapter that cannot resolve must say so, or "inspection never
builds" would be untestable. `realize_closures` fans out to `build_toplevel`
by default so existing test adapters remain valid; `NixCliEvaluator` overrides
both.

### 2. Inspection resolves the declared closure only

`inspect_hosts` probes reachability, resolves every reachable host's declared
closure in one evaluator call, and reads the live closure concurrently. Drift
compares `DeclaredClosure::out_path` with `current_closure`. A host that did
not answer, declares nothing, or whose declaration failed is not "drifted": it
is unknown in a distinct, reportable way (`Declared::Unknown` /
`Declared::Failed`).

`nod sync status --drift` and `nod sync --dry-run` therefore evaluate but do not
build. They no longer prove that the closure builds; that proof belongs to the
deployment (or to `nod build`). The original `--plan` exception (realizing the
executing host's closure for `dry-activate` unit detail) was removed by
ADR-076: previews never build or activate.

### 3. Deployment realizes only the drift set, once per builder group

`DeployFleetUseCase::execute_targets` takes runtime `DeploymentTarget`s (host,
optional inspected closure, build placement). Its build phase runs before the
first activation wave:

1. validate the wave plan (a dependency cycle fails before any build),
2. group targets by build placement,
3. realize each group with one Nix invocation,
4. attribute failures per target,
5. only then activate.

The Nix adapter resolves with one build-free batch:

```
nix build --dry-run --json --no-link <flake>#<attr> ...
```

and realizes each builder group with one call:

- **local placement**: one `nix-store --realise --keep-going <drv> ...` batch;
- **remote builder placement**: one batched `exec.build` capability request to
  the builder node through the execution router, which realizes its derivations
  locally in one batch (no SSH or Nix remote-builder transport).

`--keep-going` builds the healthy derivations even when another fails.
Attribution is not positional: `nix-store --check-validity --print-invalid`
names the outputs that are still missing. A failed batch resolution falls back
to per-target resolution, the same batch-plus-fallback shape ADR-024 uses for
discovery.

Inspection's evaluated derivation is reused: the deployment never evaluates a
changed host a second time.

### 4. One builder-placement policy for every build path

Per target, highest tier first:

```
CLI --builder <HOST>
.nod.toml [hosts.<name>.build].build_host
config.nod.build.buildHost                 (flake)
[gitops.build].pool selectors              (ordered fallbacks, ADR-077)
target's own exec.build capability        (allow_self_build, ADR-067)
local fallback                             (allow_local_fallback)
```

The policy lives in `application::build_placement` and is used by `nod build`,
`nod switch/test/boot`, the TUI switch action, `nod sync`, and therefore the
daemon. A builder that resolves to this machine, or the literal `local`, means
a local build. A configured builder must be a discovered fleet host advertising
`exec.build`; one that cannot be resolved fails only its own target, while a
bad explicit CLI selector fails the invocation.

Remote build placement uses the node capability model: the builder node receives
one batched `exec.build` request over Iroh/TLS carrying the resolved closure
requests and realizes them locally. There is no Nix `--option builders ssh://…`
path and no silent fallback to SSH. The target's own `exec.build` remains the
default SSH-free self-build path when no builder is configured.

### 5. Failures before activation are terminal, not rollback trigger

A failure in evaluation, build, placement or pre-activation transfer planning
ends the host `Failed` without calling `DeployerPort::rollback`. Nothing on the
host was changed, so a rollback can only move it to an older generation. Switch
and verification failures still enter `RollbackTriggered`. `--fail-fast` aborts
before the first activation if any build in the phase failed; the hosts that
were not activated are reported as aborted, and nothing is switched.

A per-host resolve or build failure no longer aborts the whole cycle by
default. The cycle records the failure and its backoff; healthy hosts still
build and deploy. With `--fail-fast`, the run stops before activation.

### 6. Concurrency

`--concurrency` bounds builder groups and activation waves, not the
derivations inside one Nix invocation. Nix schedules a batch itself; limiting
its internal jobs would reintroduce the per-host serialization this ADR
removes.

## Consequences

### Positive

- Five changed hosts perform one resolution and one realization per builder
  instead of ten independent builds.
- Unchanged hosts are never built; a status or dry-run query never builds.
- `buildHost` and TOML `build_host` finally mean what the module documentation
  says, for every deployment command and the daemon.
- A broken host no longer blocks the rest of the fleet by default.
- A pre-activation failure no longer downgrades an untouched machine.

### Negative / Trade-offs

- Drift is decided on a declared path that has not been built. A host whose
  build will fail appears in a dry run as "would change" without a build
  warning. The deployment reports the failure; the preview does not prove
  buildability.
- The `.drv` files are not GC roots between resolution and realization. If one
  is collected, the target fails and the next cycle resolves again. This is a
  failed cycle, not a correctness hole.
- Batch attribution needs a fallback resolution when Nix cannot evaluate the
  batch, and a validity check when a realization partially fails.
- `--plan` realizes the executing host's closure to keep `dry-activate` unit
  detail; that is a small, intentional store side effect of a preview.
- Nix's `^out` installable form is not used; `nix-store --realise` is the
  portable path for older CppNix versions.
- `DeployerPort::deploy_and_activate` still combines closure copy and
  activation. A copy failure is therefore classified with activation and may
  roll back; separating the two is a follow-up. `TransferFail` maps to terminal
  `Failed` for adapters that report pre-activation transfer failures.

## Alternatives considered

- **Reuse the closure inspection built (option A).** Fixes the double build
  but keeps building every reachable host, including unchanged ones, and still
  builds one host at a time.
- **A separate `BuilderPort`.** The evaluator already owns Nix invocation and
  discovery, and `AppContext` binding a new port would touch every test that
  constructs a context. The two provided methods keep the change additive.
- **Nix `--builders ssh://…` remote builders.** Rejected: SSH is not a nod
  transport. Remote builders are discovered node peers reached through their
  `exec.build` capability, keeping identity, policy and transport in one model;
  ADR-077 (amended by ADR-084) adds the deterministic builder pool, pinned
  source provisioning and store-closure distribution around that same
  capability.

## Compliance

- No code path builds during inspection or `sync status --drift`; a `sync
  --dry-run` builds nothing except the executing host's closure when `--plan`
  asks for unit detail.
- No deployment evaluates a closure that inspection already resolved.
- A deployer receives only a `RealizedClosure`.
- A pre-activation failure never calls `rollback`.
- The quality gate (`cargo test`, strict clippy, `cargo fmt --check`) covers the
  new value types, the two port defaults, the batch argv/parsing, the placement
  cascade, and the failure semantics.
