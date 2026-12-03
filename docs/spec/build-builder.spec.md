# nod — Build Placement and Distributed Compilation

> Gherkin feature specification for placing a target's build on a configured
> fleet host (ADR-005 concurrency shape, ADR-006 target selector, ADR-047
> evaluate-once/realize-once). The builder is a **configured NixOS host of the
> fleet**; the Nix `--builders` SSH transport remains encapsulated in the
> infrastructure evaluator adapter. Each `Feature` is behavior-observable
> against **mock adapters** — no real Nix/SSH/network is required.

---

## Feature: `nod build --builder <HOST>` — remote build through a fleet host

```gherkin
@build @builder @distributed
Feature: A built closure can be compiled on a configured builder host

  Scenario: a builder host is selected through the unified selector
    Given a fleet with hosts `web-01` and `buildy` declared in the flake
      And `--builders` is available on the local `nix` and the builder is a Nix
      host reachable via SSH
    When `nod build web-01 --builder buildy` runs
    Then exactly one builder host `buildy` is resolved via the unified target
      selector (ADR-006)
    And the realization invocation for `web-01` passes
      `--option builders ssh://buildy`
    And the built closure is returned to the requesting store (Nix transports
      the result back automatically)
    And the host is reported as `Prepared` without transfer or activation
    And no SSH flag, user, port or identity plumbing leaks into the CLI or
      domain layers (the `ssh://` URI form is confined to the infra adapter)

  Scenario: a zero-match builder target is a typed error
    Given a fleet with no host named `nowhere`
    When `nod build web-01 --builder nowhere` runs
    Then a typed `no hosts matched target 'nowhere'` config error is raised
    And nothing is built

  Scenario: a multi-match builder selector is a typed error
    Given a fleet with hosts `web-01`, `web-02` (glob `web-*`)
    When `nod build web-01 --builder web-*` runs
    Then a typed `multiple hosts matched` config error is raised listing the
      candidates
    And nothing is built

  Scenario: without a builder source the build stays local
    Given a fleet with host `web-01` with no `config.nod.build.buildHost`
      And no `.nod.toml` build host for `web-01`
    When `nod build web-01` runs (no `--builder`)
    Then the realization invocation has no `--option builders` argument
    And the build is a plain local build

  Scenario: the flake `buildHost` default supplies the builder
    Given host `web-01` declares `config.nod.build.buildHost = "buildy"`
    When `nod build web-01` runs (no `--builder`)
    Then the builder host defaults to `buildy` (flake tier)
    And the realization invocation for `web-01` passes
      `--option builders ssh://buildy`

  Scenario: the TOML tier overrides the flake default
    Given host `web-01` declares `config.nod.build.buildHost = "buildy"`
      And `.nod.toml` declares `[hosts.web-01.build] build_host = "fast-builder"`
    When `nod build web-01` runs (no `--builder`)
    Then the builder host defaults to `fast-builder` (TOML tier)
    And `buildy` is not used

  Scenario: an explicit `--builder` overrides every lower tier
    Given host `web-01` declares `config.nod.build.buildHost = "buildy"`
      And the fleet additionally declares `fast-builder`
    When `nod build web-01 --builder fast-builder` runs
    Then the explicit `--builder fast-builder` wins (highest cascade tier)
    And the flake `buildHost` default and the TOML value are ignored

  Scenario: a builder resolving to the local host is a plain local build
    Given the local machine is a configured fleet host
    When `nod build web-01 --builder local` runs
    Then `--option builders` is not appended (identity to the local behavior)

  Scenario: `--out-link` stays orthogonal to the builder
    Given `nod build web-01 --builder buildy --out-link /tmp/result` runs
    Then the closure is realized via `--option builders ssh://buildy`
    And the out-link symlink is created at `/tmp/result` on the requesting
      store exactly as in a plain local build
```

---

## Feature: per-target placement on multi-target builds and rollouts

```gherkin
@builder @sync @placement
Feature: Every target uses its own configured build host

  Scenario: a multi-target build uses each host's default
    Given `web-01` declares `buildHost = "buildy"`
      And `db-01` declares no `buildHost`
    When `nod build --all` runs
    Then `web-01` is realized with `--option builders ssh://buildy`
    And `db-01` is realized locally
    And the build is not refused because the targets have different builders

  Scenario: `nod sync` honors the per-host buildHost
    Given the reconciler selected `web-01` as drifted
      And `web-01` declares `buildHost = "buildy"`
    When one reconciliation cycle runs
    Then the realization of `web-01` targets `buildy`
    And the built closure is then copied to and activated on `web-01`

  Scenario: `nod daemon` uses the same placement policy as `nod sync`
    Given the daemon selected `web-01` and it declares `buildHost = "buildy"`
    When the daemon runs a cycle
    Then the placement resolves exactly as in a one-shot sync

  Scenario: a broken buildHost fails only its target
    Given `web-01` declares `buildHost = "missing"`
      And `db-01` declares no build host
    When a fleet build runs
    Then `web-01` is reported `Failed` naming the unknown builder
    And `db-01` is still built and reported `Prepared`

  Scenario: one builder group is one Nix invocation
    Given three drifted hosts all resolve to `buildy`
    When the deployment build phase runs
    Then exactly one realization invocation is made for that builder group
    And it receives all three derivations together
```

---

## Cascade (builder selection)

```
Operator override --builder <HOST>       ← highest (CLI, ADR-004 tier 1)
.nod.toml [hosts.<name>.build].build_host  ← persistent per-host (ADR-004 tier 2)
Flake config.nod.build.buildHost          ← host default (ADR-004 tier 3)
(no builder source)                       → plain local build
```

Consistent with the existing four-tier override cascade (`--user`/`--port`
beat `.nod.toml` beat flake beat compiled defaults). `--builder` is the per-run
ad-hoc override; `buildHost` is the stationary per-host default; the two are
one decision at different granularity, not two parallel concepts.

The placement is resolved per target, not per run, so a multi-target build or a
reconciler cycle can have several builder groups. `--concurrency` bounds the
number of groups realized at once, not the derivations inside one Nix
invocation (ADR-047).

---

## Edge cases

Covered:
- Zero-match builder selector → typed `no hosts matched`
- Multi-match selector (`web-*`) → typed `multiple hosts matched`
- No builder source → plain local build
- Flake `buildHost` default → applied
- TOML `build_host` → overrides the flake default
- CLI `--builder` overrides every lower tier
- Builder resolves local → identity to a local build
- `--out-link` orthogonal to the builder
- Multi-target builds with per-host builders
- Sync and daemon use the same placement policy
- Unknown per-host builder fails only that target

Not covered (explicitly out of scope):
- **Builder hosts that are not configured NixOS fleet hosts** — the builder
  must be discoverable in `nixosConfigurations` (discovery/select); raw
  SSH-URL-only build servers are out of scope.
- **Passphrase-protected SSH keys / non-interactive daemon build auth** —
  forwarded to Nix's documented remote-build requirement (keys in
  `~/.ssh/authorized_keys`, `trusted-users`); no new auth capability.
- **Proxy-jump / advanced Nix `--builders` forms** (system-features,
  `ssh://…?ssh-key=…`) — only the simple `ssh://user@port` URI is emitted.
- **Forcing remote-only builds** — `buildHost` is a preference. The adapter
  does not pass `--max-jobs 0`, so Nix may build locally when the builder is
  unreachable.

---

## Out of scope (explicit)

- No change to transfer/activation semantics (build action is
  `DeploymentAction::Build`: build + optional out-link, never deploy).
- No new SSH/no new builder-adapter protocol beyond the `--builders` URI
  mapping in the infra evaluator adapter.
- No new CLI surface beyond `--builder <HOST>` on `nod build`.

---

## Sizing

Small and layered: a domain placement policy, one optional field on the runtime
deployment target, the evaluator's batched realization API, and the command
call sites. Covered by the ADR-047 implementation slices.
