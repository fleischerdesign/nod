# nod — Implementation Roadmap (Living Backlog)

> **Status:** Living operational document — updated at every release and plan
> change; not an architecture or decision record (accepted ADRs and
> specifications remain authoritative for decisions and contracts).
> **Date:** 2027-01-02
> **Deciders / maintainers:** maintainers
> **State:** `develop` at v7.2.1 plus local CFG/M1.1/docs and unreleased ADR-091 customer-held authority commits; 7.2.1 rollout verified on all five hosts.
> **Related:** [product plan](product-plan.md),
> [user journeys](user-journeys.md),
> [business plan](business-plan.md),
> [architecture roadmap](roadmap.md),
> [Nix augmentation planning](nix-augmentation.md),
> [verification matrix](../verification-matrix.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md),
> [ADR-092](../adr/092-remote-device-enrollment.md),
> [ADR-094](../adr/094-intent-based-configuration-layer.md),
> [ADR-095](../adr/095-intent-compiled-configuration-overlays.md),
> [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md),
> [CHANGELOG](../../CHANGELOG.md).

This document is the single ordered backlog of open work. It complements, and
does not replace, the architecture roadmap (implemented capabilities and
explicit limits), the product plan (direction and milestones M1–M5), the
specifications and ADRs (contracts and decisions), the verification matrix
(proof) and the CHANGELOG (release history).

## Source-of-truth hierarchy and rules

| Question | Authoritative source |
|---|---|
| What was decided and which contract applies | Accepted ADRs in `docs/adr/` and specifications in `docs/spec/` |
| Direction, product ideas and milestones M1–M5 | [Product plan](product-plan.md) (Proposed — planning only) |
| Implemented capabilities and explicit limits | [Architecture roadmap](roadmap.md) and [verification matrix](../verification-matrix.md) |
| Ordered open work, dependencies, acceptance and decision blockers | This document (living; statuses updated at releases and plan changes) |

**Graduation rule (binding).** Any architecture-affecting direction in this
document graduates only through
[Graduation and sequencing](nix-augmentation.md#graduation-and-sequencing):

1. Review the direction with maintainers/users and resolve open product
   decisions.
2. Write and accept an ADR (`Status: Accepted`) recording context, decision,
   rejected alternatives, breaking changes and limits.
3. Write or update the implementation specification in `docs/spec/` with
   normative contracts, schemas, state versions, error codes, config/module
   options, CLI/catalog/MCP operations and migration notes.
4. Implement in bounded slices behind off-by-default configuration and feature
   negotiation; each slice adds the appropriate unit/property/integration/
   failure/VM proof and updates the verification matrix.
5. Synchronize documentation and release notes only after checks pass.
6. Record limits honestly in the verification matrix and architecture roadmap.

**Trigger rule for work outside the sequence.** Per the
[product plan § Sequence](product-plan.md#sequence): *A feature outside this
sequence starts only if the maintainers need it in their own operations, two
prospective users raise the problem independently, or a pilot cannot start
without it.*

**Architecture changes need an accepted ADR before implementation; this roadmap
does not override that rule.** No feature outside an accepted plan should be
started just because it appears in this document; item status and these rules
govern. `Blocked on decision` items cannot start or claim implementation until
their decision resolves; `Parked / on trigger` items are not committed and start
only when the trigger and graduation rule apply. Planning work (for example
`CFG-0`) claims no implementation.

**Repository boundary.** `core nod` is this repository and stays complete and
self-hosted with no license gate, phone-home, tenant or billing logic
([ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md)).
`separate service repo` is the hosted UI/API/control plane consuming nod's
generic ports, protocol and `nod-coordinator` worker library. `nixfiles` is the
consumer fleet configuration used for real rollouts.

## Status legend and item format

| Status | Meaning |
|---|---|
| `In progress` | Active work exists (branch, revision or rollout) but is not yet proven/merged/released. |
| `Next` | Ordered next work, unblocked or awaiting only completion of current in-flight items. |
| `Parallel` | Can progress alongside the main sequence (planning, validation or conversations). |
| `Blocked on decision` | Cannot start or claim implementation until the named decision is resolved. |
| `Later` | Committed sequence item that has not started; depends on earlier milestones. |
| `Parked / on trigger` | Not committed or ordered; starts only when the trigger/graduation rule applies. |
| `Done/recent` | Completed context, not backlog; detailed history lives in the architecture roadmap and CHANGELOG. |

Each item has a stable ID (`REL-*`, `DOC-*`, `DEC-*`, `M<milestone>.<n>`,
`CFG-*`, `AUG-*`, `LIM-*`, `DONE-*`), **status**, **outcome**, **depends on**,
**proof / done when**, **source** and **owner repository**. Detail that cannot
be stated honestly in a one-line acceptance criterion is written under the
section's notes; it is never implied to be implemented.

### Status at a glance

| Area | Current state |
|---|---|
| Now / in flight | `REL-1` done (`307f514` + re-review SHIP); `REL-2` done/recent (v7.2.1 released `ef2a0d2`); `REL-3` done/recent (rollout epoch 41 at `5b0c5761`; all 5 hosts verified incl. `hom-wrk-01`; sync status all healthy/not drifted); `DOC-1` done/recent |
| Decision blockers | `DEC-1`/`DEC-2` resolved 2026-12-31 (ADR-091/092 accepted, specs complete); `DEC-3` resolved 2027-01-02 (ADR-100: trusted-builder operation and build location); `DEC-4` resolved 2027-01-01 (ADR-099); `DEC-5` resolved by CFG-0; `DEC-6` resolved 2027-01-02 (all rows answered or explicitly gated; validation evidence tracked as milestone gates) |
| Next sequence | `M1.1`/`M1.2`/`M1.3`/`M2.1`/`M2.2`/`M2.3`/`M2.4` done/recent; `M3` next in the product sequence (UI/hosted demo, physical hardware, validation) |
| Committed sequence | `M2.1`/`M2.2`/`M2.3`/`M2.4` done/recent; `M3` → `M4` → `M5` (`Later`; gated by decisions and earlier milestones) |
| Parallel planning track | `CFG-0` done; `CFG-1` done/recent (spike + GO with conditions); ADR-095 revision 2 **accepted with conditions 2026-12-31**; `CFG-2` done/recent (read-only `config_check`/`config_explain` implemented off by default with tests/docs); `CFG-3` done/recent (greenfield intent compiler: loader v1, `device-container` template, `config_propose`, `config_check --full`, VM, tests/docs); `CFG-4a` done/recent (existing-repository intent compiler slice: init/verify, coverage, propose evidence/undo, local commit/undo, freeze/export; trigger: maintainer direction 2027-01-01 own operations: existing nixfiles fleet); `CFG-4b` done/recent (intent schema v2 + loader v2: exclude-module with fallout confirmation, snapshot override/remove with freeze acknowledgment, selectors with refresh/drift, package kind; `init --upgrade`; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet), not verified maintainer need for tags/packages/exclusions); `CFG-4c` done/recent (hand boundary/rollout: adopt/release/detach, verified patch path, derivation-diff attribution, `config_gate`/apply gate; trigger recorded as maintainer direction 2027-01-01, nixfiles use unverified); `CFG-4d` done/recent (repo-own option preference/brings and in-scope option diff via definition index + batched values; trigger recorded 2027-01-02: maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet), not a verified need; R9 evidence spec §11.3; nixfiles use of brings/preference output unverified); `CFG-5a` done/recent (Policy v2 for config writes, `ProposalDigest`-bound commit approvals, commit audit; trigger recorded 2027-01-02: maintainer direction 2027-01-01, nixfiles use of Policy v2/approvals unverified; ADR-051 self-approval caveat; CFG-5b–5e deferred); `CFG-5`–`CFG-7` parked; `CFG-5b-1` done/recent (apply-side Policy v2 for `deploy_apply` from the plan-bound `config_gate`, one deploy approval bound to existing `GitOpsPlan.plan_hash`, global agent-approver ban, signed v5 apply audit entry, CFG-5a gap fixes; trigger recorded 2027-01-02: maintainer direction 2027-01-01, autonomous roadmap execution; own operations: existing nixfiles fleet — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals/apply gate unverified; maintainer continued autonomous execution 2027-01-02; ADR-051 self-approval caveat continues; no new ADR; CFG-5b-2/5c/5d/5e deferred) |
| Parked / limits | `AUG-1`–`AUG-19`, `LIM-1`–`LIM-9` (not active work) |

## 1. Now — in flight (7.2.1 residual cleanup and docs)

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `REL-1` | `Done/recent` | Correct the 7.2.1 Iroh transport change after the independent review verdict DON'T SHIP; keep the accepted pull-permit range-ticket test | Independent review findings | Re-review verdict SHIP on `307f514`; targeted tests repeated; full standard gate passes at the release commit | Commits `62b1621`, `dba17b8`, `307f514`; review handoff; [ADR-093](../adr/093-standalone-serving-endpoint-port-range-and-in-band-ticket-addressing.md) | core nod |
| `REL-2` | `Done/recent` | Release `nod` 7.2.1 with corrected transport work, accepted test, and local ADR-095 documentation commit `1050551` | `REL-1`, release documentation updates (`DOC-1`) | Released `ef2a0d2` with standard gate (1855 passed/0 failed/14 ignored), schema 2/2, `nod 7.2.1`, module-eval and all 15 flake checks sequentially; tag `v7.2.1` and GitHub release verified | [CHANGELOG](../../CHANGELOG.md); [verification matrix](../verification-matrix.md); [product plan](product-plan.md) | core nod |
| `REL-3` | `Done/recent` | Pin nixfiles to `v7.2.1`, gate it and complete the rollout across all five hosts | `REL-2` | nixfiles gate passed at pin `ed993e4c` (29 checks); rollout epoch 41 completed at `5b0c5761ec335fd8c4493f4724763ca118aaf9dd`; all 5 hosts verified (`cld-edge-01`, `cld-ops-01`, `hom-srv-01`, `hom-wrk-01`, `mob-nb-01`) on `nod 7.2.1`: daemon active, 0 failed units, range 4101–4109, mesh-only firewall (IPv4+IPv6), port 4100 listening; state `applied=verified=5b0c5761…`; `nod sync status --all --drift --json` rc 0, empty stderr, all 5 hosts pending/drifted/unreachable false and healthy with current==target; verified integration snapshot and Authentik 31/31 recorded in [verification matrix](../verification-matrix.md) | nixfiles repository; [ADR-093](../adr/093-standalone-serving-endpoint-port-range-and-in-band-ticket-addressing.md) | nixfiles |
| `DOC-1` | `Done/recent` | Bring documentation in line with ADR-094/095 and the living roadmap; verify older Proposed ADR disposition | None; partly supports `REL-2` | Links resolve; overview ADR list and README configuration-layer entry repaired; spec body rewritten in CFG-0; roadmap linked from product plan/roadmap/overview/README; ADRs 029/030/031 disposition recorded | [overview](overview.md); [README](../../README.md); [nix-configuration-layer spec](../spec/nix-configuration-layer.spec.md); [ADR-094](../adr/094-intent-based-configuration-layer.md); [ADR-095](../adr/095-intent-compiled-configuration-overlays.md) | core nod |

### REL-1 — 7.2.1 transport correction

The independent review verdict on the two local 7.2.1 commits was **DON'T
SHIP**. Commit `62b1621` (`fix(transport): key Iroh connection cache by dial
target`) keyed the Iroh connection cache by dial target and introduced
auxiliary outbound endpoints for same-node-id targets; commit `dba17b8`
(`test(gitops): cover pull-permit rollout over standalone range ticket`) added
the pull-permit range-ticket end-to-end test.

Review blockers that must be removed or answered:

- Auxiliary endpoints use the same `NodeKeypair` and register on relays,
  colliding with the primary endpoint (the relay demotes the primary; the
  auxiliary endpoint has no accept loop or message handlers).
- Auxiliary endpoint lifecycle is unbounded and not pruned on close or
  eviction.
- A lock is held across an `await`.
- Relay-only timeout cleanup is missing or incorrect.
- Stale reconnect handling is incomplete.
- Target-specific liveness is needed for `open_session`.

Accepted input: `dba17b8` is accepted as a pull-permit end-to-end test over a
standalone range ticket (recording deployer; it does not exercise the full
`SyncReconciler` loop).

The revision in progress must land one of the safe designs (direct-only
relay-safe auxiliary design or a safer single-endpoint strategy), add bounded
lifecycle/cleanup, and cover it with targeted tests (local relay regression,
evict/stale reconnect, cleanup). Until the re-review returns SHIP, no release
note may claim the transport fix is complete. Implementation-specific notes
stay in this item rather than becoming a separate decision blocker; the scope
of the 7.2.1 gate is fixed in `REL-2`.

Resolution (`307f514`, reviewed SHIP): outbound cache keys use the canonical
node identity plus sorted/deduplicated address set with separate inbound
slots; conflicting direct targets use lazy outbound-only direct endpoints
with relay disabled, no discovery, accept loop, protocol handlers or watcher,
bounded by a cap of 32 and cleaned up on last lease, targeted/identity
eviction and transport close. Relay-only conflicts are typed rejected or use
the primary single-endpoint fallback; target-specific liveness/eviction is
used by node-protocol and store-path reuse retries. Reviewer residuals remain
documented in the 7.2.1 verification record (connect/close race, detached
background aux close, cancellation mid-close, primary route race, missing
mixed relay+direct ticket regression, aux cap semantics, and the pre-existing
Iroh same-identity serving relay limitation).

### REL-2 — 7.2.1 release gate and release

1. Bump `7.2.0` → `7.2.1` in the root `Cargo.toml`, the eight workspace crates
   (`nod-domain`, `nod-application`, `nod-protocol`, `nod-infrastructure`,
   `nod-engine`, `nod-node`, `nod-coordinator`, `nod-testkit`), `Cargo.lock`
   and `flake.nix`.
2. Add `CHANGELOG.md` section `7.2.1 — 2026-12-30`; leave no `Unreleased`
   section.
3. Update README/overview/roadmap/verification matrix honestly (exact results,
   checks run and not run, limits; never claim an unrun check).
4. Run the gate at the exact release commit:
   - `cargo fmt --all -- --check`;
   - `cargo clippy --workspace --all-targets --offline -- -D warnings`;
   - isolated full workspace tests (`--offline --no-fail-fast`, modest
     parallelism; expected roughly 1847+ passed / 0 failed — record the actual
     count and method; 7.2.0 baseline was 1843 passed, 0 failed, 14 ignored);
   - schema snapshots (main and protocol suites; committed files unchanged
     unless DTOs changed);
   - `git diff --check`;
   - `nix build .#default` producing `nod 7.2.1` (`bin/nod --version`);
   - `.#checks.x86_64-linux.module-eval`;
   - the 13 VM checks plus `providers` that were omitted from the 7.2.0
     release gate, run sequentially/bounded at the release commit when
     feasible; record exact results and method. Do not claim a single-process
     `nix flake check` if it is infeasible on the host.
5. Push `develop` fast-forward (includes local ADR-095 documentation commit
   `1050551` and the corrected fix commits), create annotated tag `v7.2.1`,
   create the GitHub release and verify it with `gh release view`.

### REL-3 — nixfiles pin and rollout

- Run `nix flake update nod` in nixfiles to pin `v7.2.1` and run the nixfiles
  gate: `nix fmt`, `deadnix --fail`, `statix check`, `nix flake check` (29
  checks, bounded flags).
- Push after confirming coordinator compatibility: 7.2.0 parity and unchanged
  configuration mean no out-of-band upgrade is required unless the release
  changes that (see gate rules).
- Wait for the rollout watcher epoch to complete without error, then verify
  all five hosts — `cld-edge-01` (.1), `cld-ops-01` (.2), `hom-srv-01` (.10),
  `hom-wrk-01` (.20, currently online) and `mob-nb-01` (.30):
  closure, `nod 7.2.1`, daemon active, 0 failed units, `node.toml` range,
  mesh-only firewall rule, state `applied=verified`, and
  `nod sync status --all --drift --json` exit 0 with empty stderr.
- Record the integration snapshot, Authentik 31/31, OpenChamber PID/start
  unchanged, swapfile/directives/nix defaults, and confirm the live one-shot
  range bind check remains valid.

### DOC-1 — documentation consistency

- `docs/architecture/overview.md` ADR list stops at ADR-093; add ADR-094 and
  ADR-095.
- README lacks the configuration-layer/ADR-095 entry in its documentation
  index; add it.
- `docs/spec/nix-configuration-layer.spec.md` body still described the
  superseded in-place model at the time of DOC-1; the full CFG-0 rewrite
  (2026-12-31, ADR-095 revision 2) is now done — see `CFG-0`/`DEC-5` below.
- Implementation-roadmap link added from the product plan, architecture
  roadmap, architecture overview and README docs index (done in this change).
- Review the older Proposed ADRs [029](../adr/029-post-activation-health-verdicts.md),
  [030](../adr/030-provider-loading-and-protocol.md) and
  [031](../adr/031-configuration-model.md) for disposition (accept, retire or
  supersede) as document hygiene. No implementation is implied; verify their
  described behaviour against the implemented roadmap/specs before changing
  status.

**DOC-1 completion notes (2026-12-30):** the overview ADR list and README
configuration-layer/ADR-095 and implementation-roadmap entries are repaired;
the nix-configuration-layer spec keeps its top superseded notice while the
full body rewrite belongs to `CFG-0`/`DEC-5` (not a quick edit); the living
roadmap is linked from the product plan, architecture roadmap, overview and
README. Older Proposed ADRs 029 (post-activation health verdicts), 030
(provider loading/protocol) and 031 (configuration model) are recorded as
parked document-hygiene historical records: their described behaviour is
implemented/refined by ADR-090/health-verdicts, ADR-088/089/provider protocol
v2 and ADR-042/strict configuration respectively; no implementation or status
upgrade is implied.

## 2. Open decisions and blockers

These items block work below or public claims. A decision is not an
implementation; after a decision, the graduation rule still applies (accepted
ADR + completed spec before implementation). `DEC-1`/`DEC-2` overlap in
substance with `M1.2`/`M1.3`: the decision is the review/acceptance gate, the
M1 item is the resulting specification-complete readiness item.

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `DEC-1` | `Done/recent` | Review, accept or change ADR-091 and complete the customer-held deployment authority specification; settle the signing experience and local signing software; the hosting service must not be able to deploy unsigned work | Resolved 2026-12-31 by maintainer direction | ADR-091 **Accepted** 2026-12-31; customer-held spec complete normative (config/wire/state/local rollback/closed remote paths/errors/CLI-catalog-MCP/signing/negative tests); decisions: local rollback default in customer-held mode, coordinator loss not unhealthy, 30-day default validity, Ed25519-only v1 with algorithm id, signature list v1 one signer, CLI/desktop local signer first, primary+offline backup keys; `DEC-3` later resolved by [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) (2027-01-02) | [ADR-091](../adr/091-customer-held-deployment-authorization.md); [customer-held spec](../spec/customer-held-deployment-authority.spec.md) | core nod + separate service repo |
| `DEC-2` | `Done/recent` | Review, accept or change ADR-092 and complete the remote-enrollment specification; unblock device onboarding | Resolved 2026-12-31 by maintainer direction | ADR-092 **Accepted** 2026-12-31; remote-enrollment spec complete normative (token model/coordinator registry/wire/limited session/display code/pending TTL 24 h default/retry/re-enrollment/config/catalog-CLI-MCP/policy-audit/errors/migration/negative+VM test plan); operator assigns existing host config/profile; issue not MCP-exposed | [ADR-092](../adr/092-remote-device-enrollment.md); [remote enrollment spec](../spec/remote-enrollment.spec.md) | core nod |
| `DEC-3` | `Done/recent` | Decide where builds run for customers without their own builder, aligned with customer-held signing, untrusted-code isolation, operated builders, quotas and provenance | Resolved 2027-01-02 by product decision (delegated by the maintainer), recorded in [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) | ADR-100 **Accepted — product decision (2027-01-02)**: core boundary (no tenant/builder service in core; hosted service never holds customer signing keys or signs/substitutes builder statements); Phase 1 customer-appointed trusted builder (customer-owned builder/CI default; one dedicated single-customer builder per pilot when none, with isolation/trust/quota model); operated binary cache allowed without replacing builder trust; Phase 2 shared multi-tenant builder deferred with trigger and requirements; trusted-builder statement contract, wire formats, schemas and code unchanged; ADR-091/customer-held spec/product plan/roadmap updated | [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md); [product plan § Open questions](product-plan.md#open-questions); [customer-held spec](../spec/customer-held-deployment-authority.spec.md); [ADR-095 § 9](../adr/095-intent-compiled-configuration-overlays.md) | product + separate service repo / core nod |
| `DEC-4` | `Done/recent` | Decide how the nod runtime and base system are kept up to date | Resolved 2027-01-01 (ADR-099, unreleased on `develop`) | Documented single-closure update unit, boot counting/boot assessment fallback, bootspec change reporting, opt-in reboot, layout pre-check and binding compatibility promise; implementation, tests, module-eval, state fixtures, `vm-base-update` and docs | [ADR-099](../adr/099-device-base-and-runtime-update-path.md); [device images spec](../spec/device-images-and-profiles.spec.md#phase-4--baseruntime-updates-dec-4-adr-099); [product plan § Open questions](product-plan.md#open-questions) | maintainers + core nod / nixfiles |
| `DEC-5` | `Done/recent` | Deep design review of ADR-095 / "Never write Nix" before any spec rewrite, Phase 0 spike or implementation; decide ADR-095 status (accept/change/reject) | None; resolved 2026-12-31 by CFG-0/CFG-1 | Reviewed design and use-case/edge-case catalogue; ADR-095 revision 2 accepted with CFG-1 conditions (2026-12-31); spec rewritten and CFG-1 spike complete (spec §11.3/§11.4); D1–D8 and R1–R9 recorded | [ADR-095](../adr/095-intent-compiled-configuration-overlays.md); [spec](../spec/nix-configuration-layer.spec.md); [ADR-094](../adr/094-intent-based-configuration-layer.md) | core nod |
| `DEC-6` | `Done/recent` | Resolve product/spec open questions before the milestones and claims that depend on them (see mapping below) | Resolved 2027-01-02 by product decision (delegated by the maintainer); all rows answered or explicitly gated | Each mapped question has a recorded answer or explicit milestone gate in [product plan § Product decisions](product-plan.md#product-decisions-2027-01-02) and the DEC-6 resolution below; no open product decision remains. Validation evidence stays tracked as explicit milestone gates (`M3.2`/`M3.3`/`M4.1`/`M4.2`/`M4.3`), not as open decisions | [product plan](product-plan.md); [user journeys](user-journeys.md); specs below | maintainers + product / core nod / separate service repo |

### DEC-1 — customer-held deployment authorization

**Resolution (2026-12-31, M1.2).** ADR-091 is **Accepted**; core
implementation landed unreleased on `develop` 2027-01-01 (two-VM `vm-authority`
and workspace/CLI proof); the customer-held deployment authority specification is complete
and normative (1,151 lines): strict `authority.kind = "customer_held"` config
with coordinator delivery peer, `authorization_keys` (primary + offline backup,
2..=16), `max_validity_days` default 30 (1..=365), `local_rollback` default
true; optional feature `release-authorization-v1` with optional
`GitOpsPermit.release_authorization` preserving v2 signing bytes; canonical
`ReleaseAuthorization` v1 with signature list and explicit algorithm ids
(Ed25519-only v1, exactly one signature entry), release ordering/replay/
downgrade, expiry, closed remote-path table, target verification order, state
`private/release-authorizations.json` v1 (acceptance state + queued authorizations) with `pull-permits.json` kept at schema v2 (stripped permits re-attached before verification),
local rollback contract, typed `authorization.*` errors, read-only catalog/
MCP verification ops plus CLI-only `nod authority keygen/sign/status/verify`,
signing workflow/key rotation/recovery, hosted limits, migration notes and
negative/VM test plan. Decisions: local rollback default only in customer-held
mode (existing modes unchanged); coordinator contact loss not unhealthy;
30-day default validity; Ed25519-only v1 behind algorithm-open format; v1 one
signer entry, multi-sig/P-256/phone/HSM later; first signer local CLI/reference
+ small desktop app; managed mode explicit opt-in later; trusted-builder
statement contract recorded. `DEC-3` (operator location) was later resolved by
[ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)
(2027-01-02) without changing this contract.

Original scope record (kept): two-signature model (coordinator schedules,
customer authorizes what runs); closed remote paths; local rollback on failing
health verdicts; signing experience and small local signing application
(hosted UI not sufficient authority); algorithms/hardware keys; offline backup
key guidance; multi-signature future; service cannot deploy unsigned work.
`M1.2` gates hosted work, `M3` and `M4`.

### DEC-2 — remote device enrollment

**Resolution (2026-12-31, M1.3).** ADR-092 is **Accepted — implementation not
started**; the remote-enrollment specification is complete and normative
(973 lines): token kinds single-device/batch/re-enrollment with schema v1
fields and domain-separated signatures; coordinator as sole registry with
private `enrollment-registry.json` v1 (0600, atomic, lock, backup caveats);
optional feature `remote-enrollment-v1` carrying the complete signed token,
limited one-exchange unknown-device session, 10-step check order,
idempotent retry/lost response, crash/concurrency semantics, pending
acceptance/retention default 24 h (1 h..30 days), display code (6-char human
label only, rate-limited), host-bound re-enrollment with atomic key
replacement, config/module options, catalog/CLI/MCP operations (issue not
MCP-exposed; read-only status/list MCP-exposed; revoke/accept/reject
MCP-exposed with policy/audit), policy/audit/events/metrics, typed error table,
migration notes, negative matrix + `tests/nixos/vm-enrollment.nix` relay VM
plan. Decisions: pending TTL default 24 h; display code yes (label only);
re-enrollment requires host-bound new token and operator acceptance; operator
matches pending via display code + label + node id; operator assigns existing
NixOS config/profile at acceptance, no auto config generation; enrollment
never grants deployment authority; legacy local token_file unchanged.
`M1.3` gates `M2.2`; screenless/pending UX was later resolved in DEC-6 (2026-12-31, M2.2), hardware attestation
later.

### DEC-3 — build location for customers without a builder

**Resolution (2027-01-02, product decision delegated by the maintainer).**
[ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) is
**Accepted — product decision (2027-01-02)**. Decisions:

- **Core boundary:** nod core provides local/offline signing and verification
  tooling and GitOps pull/health/rollback; core has no tenant/builder service
  and never runs customer builds inside a hosted control plane. The hosted
  service never holds customer signing keys and never signs or substitutes
  builder statements.
- **Phase 1 (now, demo/pilots):** every release is built by a customer-appointed
  trusted builder. Customer-owned builder/CI (own NixOS builder, CI runner or
  Nix consultancy) is the default and preferred route. A customer without a
  builder uses one dedicated, single-customer builder per pilot operated by the
  maintainer or a consultancy as part of a setup/support engagement — not a
  shared multi-tenant build service (consistent with one isolated instance per
  pilot). Isolation/trust/quota model: separate machine or VM per customer; no
  shared Nix store or build cache; coordinator/signer/control-plane secrets and
  customer application secrets never present on the builder; repository
  evaluation/imports/IFD treated as untrusted code under a dedicated
  unprivileged user/sandbox; outbound network restricted to declared
  inputs/substituters; CPU/RAM/wall-clock/disk bounds; builds only from a pinned
  Git revision and `flake.lock`; the builder produces closure + closure digests
  and signs the trusted-builder release statement with its own Ed25519 builder
  key; the customer pins that key in the local signer (`--builder-key`); the
  service may store/relay statement bytes but never modify or sign them.
  Provenance: builder node id, revision and the signed
  summary/targets/`closure_digest`/checks/undo of the existing contract;
  operator keeps build logs/activity under its retention policy. Reproducibility
  is not assumed or claimed; the customer reviews the signed statement (and may
  compare against an own build).
- **Operated cache vs build:** an operated binary cache may serve public/store
  closures by digest in pilots (no untrusted execution, no secrets), but it
  does not replace builder trust and does not make the service a builder.
- **Phase 2 deferred — shared multi-tenant operated builder:** not offered now.
  Trigger: at least two pilot customers need builds and have no own
  builder/consultancy and a paid operating model supports it. Before
  implementation an accepted spec/ADR update must define per-build ephemeral
  isolation (VM/microVM or equivalent) with no persistent state, isolated
  stores/caches, no secrets, restricted network, hard per-build and per-tenant
  quotas (CPU, RAM, wall time, disk, concurrency), per-customer or per-build
  builder keys and signed statements, provenance (builder identity, revision,
  evaluator/Nix version, closure digests, checks), audit/abuse controls and an
  external security review. Untrusted repository/block/agent code must never
  execute in coordinator/signer/control plane.
- **Unchanged contract:** resolves DEC-3 and the former open trusted-builder
  operator items in ADR-091 and the customer-held spec without changing the
  trusted-builder statement contract, wire formats, schemas or existing code. `nod authority statement-sign` remains the local/test helper.

Original scope record (kept): the product plan's open question must align with
ADR-091 (the signer must obtain digests from a builder the customer trusts),
untrusted-code isolation for shared builders evaluating customer
repository/block/agent code (per-tenant or ephemeral isolation, no secrets
during evaluation, separated stores and caches, provenance, quotas), operated
builders and quota/provenance policy. The decision does not gate `M2.3` (the
device-profile module only evaluates a local NixOS configuration and adds no
build service or hosted authority), and resolves `M3.1`/`M4.3` operated
cache/build readiness as: operated cache allowed, no shared build farm,
dedicated single-customer builder per pilot when needed.

### DEC-4 — keeping nod runtime and base system current

**Resolution (2027-01-01, unreleased on `develop`).** ADR-099 is **Accepted**
and the [device-images specification](../spec/device-images-and-profiles.spec.md)
Phase 4 is normative. Decisions:

- **One update unit:** the customer-signed NixOS system closure is the only
  way anything on a device changes, covering `nod.daemon.package`, nixpkgs,
  kernel, initrd, systemd and systemd-boot. Every change uses the existing
  GitOps pull permit and ADR-098 health/local rollback. There is no separate
  nod self-updater, no A/B partitions, no reflash-only update and no channel
  server in core; a nod-only update is a release whose closure differs only in
  the nod package.
- **Two rollback layers:** runtime ADR-098 rollback stays; boot-level rollback
  uses upstream `boot.loader.systemd-boot.bootCounting` (tries) plus
  `nod.bootAssessment` (`nod-boot-check.service` ordered before
  `boot-complete.target`, `nod-boot-recover.service` `OnFailure=` of
  `nod-daemon`), `panic=<n>`/`boot.panic_on_fail`, and optional hardware
  watchdog (M3.2). "Boot good" means kernel/initrd/root/stage-2 and required
  units stay up; network/coordinator/application health stay ADR-098.
- **Boot-relevant changes:** kernel/initrd/parameter changes after live switch
  report `boot_change_pending` from bootspec comparison; existing
  `PendingReboot` and `/run/reboot-required` are unchanged; opt-in
  `rebootAfterBootChange` (default false) records `awaiting_reboot`, reboots
  and records `boot_verified`/fallback with fresh health observation.
- **Compatibility promise (binding before pilots):** coordinator/signer N and
  N-1 with coordinator first and additive protocol changes (major version only
  with overlap release); rollback-safe state (release N never writes state N-1
  cannot read; existing files gain no fields/enum values/schema versions; new
  data in new files; two-release schema bumps; N-1 downgrade only, refuse
  unreadable state) checked by committed 7.2.1 fixtures and
  `tests/state_compat.rs`; option renames via `mkRenamedOptionModule` for ≥1
  minor release; supported nixpkgs includes pinned and every tree with
  `boot.loader.systemd-boot.bootCounting`/`preferred` (systemd-boot ≥260,
  asserted); layout v1 updateable in place for life with early
  `gitops.pull_layout_incompatible` refusal when `/etc/nod/device-layout.json`
  labels/version change, v2 only for new installs.
- **Image lifecycle:** image is a day-0 installer only, then in-place updates
  and catch-up to head (ADR-090); reflash is last-resort recovery (wipes
  state/identity, new enrollment token); installer unchanged. Documented
  residual risks: broken systemd-boot binary update, ESP vfat write power loss,
  all generations bad.
- **Ownership:** core nod owns module options/units, daemon reconciliation and
  state, status/events/audit, layout pre-check, state fixtures, VM proof,
  docs/ADR and per-release compatibility CHANGELOG section; operators/nixfiles
  own pinning/cadence/canary/watchdog/signing; the separate service repo owns
  UI for fallback/pending reboots (channels are branches/tags).
- **Proof:** pure check `boot-check-script`, `module-eval` fixtures/assertions,
  domain/application/infrastructure tests, `tests/state_compat.rs`, and
  `vm-base-update` (two VMs; boot counting with `canTouchEfiVariables=false`,
  v2 boot change/manual reboot, early-panic fallback/quarantine/profile moved
  back, broken nod live switch recovery, opt-in auto reboot). Limits: QEMU
  `x86_64-linux` only, injected panic not real kernel bugs, hardware
  watchdog/firmware quirks/ESP power loss/broken systemd-boot not proven
  (M3.2/documented); N-1 binary skew covered by state fixtures, not a VM.
- Affects `M2.1` (image now installs a boot-assessed base), `M4.3` (upgrade
  path/compatibility promise now specified and implemented) and `M3.2`
  (physical hardware/hardware watchdog validation remains).

### DEC-5 — deep design review for the Nix configuration layer / "Never write Nix"

**Resolution (2026-12-31, CFG-0).** The deep design review completed with the
Architect: read-only probes on `nixfiles` and the nine-repository evidence
produced decisions **D1–D8** (intents as data plus vendored Nix loader;
generated Nix only preview/export; one anchor or overlay repo, never a side
wrapper flake; operations `set`/`add`/`override`/`exclude-module`/`retract`
with fixed priorities 100/50 and no `unset` of base values; derived ownership
and paired base/candidate evaluation; proof levels 0–4; evidence core and
typed ports; repository-canonical schema versioning; Policy v2). ADR-095 was
revised to **revision 2** and the
[specification](../spec/nix-configuration-layer.spec.md) rewritten (domain and
ports, coexistence/single-truth model, U1–U5 use cases, full edge-case
register, WP1–WP12 work packages, spike gates R1–R9). ADR-095 stays
**Proposed**; CFG-1 spike results decide final accept/change/reject. No code
was implemented and no spike was run by CFG-0. Related ADRs carry proposed
amendments: ADR-051 (Policy v2), ADR-063 (repository-canonical artifact schema
exception), ADR-016/071 (typed `EvaluationPort`, closure/diff reuse).

Original scope (kept as review record):

Scope to cover (reference list; not every point must be decided in the
roadmap itself, but each must be analysed in the review):

- **Entrances and users:** the two entrances — existing NixOS (Entrance A) vs
  device/non-Nix users (Entrance B); multi-user workflows; UI forms.
- **Repository reality:** arbitrary existing repository layouts; dynamic module
  systems, conditions, directory scans and repository-own frameworks; hidden
  systems and adapters/hooks; repository-own options vs upstream fallback;
  conflicts, priorities, weak lists and forced values; computed values/code
  vs literals; package references.
- **Safety and governance:** secrets never values; privileged options and root
  services; unprovable requests; drift and manual edits; policy, approvals and
  audit; agent patches never approve or sign; building-block provenance and
  versioning.
- **Operations, cost and exit:** evaluation cost, memory and caching;
  offline/late catch-up; rollout and undo; export/freeze and exit;
  alternatives comparison; UX/security/SaaS/exit/cost trade-offs.
- **Hosted boundary:** SaaS tenant boundary; customer Git as canonical source;
  service drafts/caches only; customer-held signing (ADR-091); builder
  isolation for untrusted repository/block/agent code, no secrets during
  evaluation, separated stores/caches, provenance and quotas.

### DEC-6 — product/spec open questions mapped to milestones

| Open question | Resolution and validation gate |
|---|---|
| Is a local signing step acceptable? | **Resolved 2027-01-02 (DEC-6):** local signing stays mandatory/default for customer-held mode; no service-side signing of release authorizations and no weakening to hosted keys; CLI + small local desktop signer first; validate usability with a non-Nix person in the M3.2 demo and pilots M4.1; if friction blocks people, improve the local signer UX/key options (additive, e.g. future phone wallet/HSM), not the trust model; managed mode stays explicit opt-in future |
| How is a screenless device recognised (code/label/one-device token)? | **Resolved 2026-12-31 (M2.2, DEC-6 screenless row):** Entrance A/self-provisioned devices use a host-bound single-device `enrollment.token_file` and activate immediately; image devices always use a batch token and write the `nod-enroll: state=… code=… label="…" node=<first12> expires=…` line to `/dev/console` (ttyS0+tty1), journal, `<state>/enrollment-status.json` (0644, secret-free) and `enrollment_local_state` events; LED/QR/local page/audio/printed label and dashboard are out of core and read that file/list; a no-output device is onboarded one at a time by accepting the one new pending entry by node id, never by code |
| Which entrance does the website lead with? | **Resolved 2027-01-02 (DEC-6):** public website leads with Entrance B — device makers/teams that manage devices without Nix knowledge — with "Devices that repair themselves after a bad update, even offline" once those parts are implemented, because the first demo and revenue target device makers; existing NixOS users get a clearly visible secondary entrance ("Your flake, with plan, health check and rollback across all machines") linking to CLI/docs/self-hosted quickstart; public claims remain gated by implemented features; revisit after M3.3 conversations if evidence contradicts |
| Does history move from hosted to self-hosted in full, including signatures? | **Resolved 2027-01-02 (DEC-6):** yes — no lock-in includes history. Signed audit-chain entries and rollout history must be exportable in a documented, versioned, self-verifying format and importable into self-hosted nod; customer-held signatures stay valid (no service re-signing); the service may store/serve but must not be the sole holder; core owns the format and verifier; must be specified implementation-ready (new spec/ADR amendment if data formats change) and implemented before any self-hosted/exit claim (M4.3). Product commitment, not implemented today |
| Can Nix errors be made understandable from real failures? | **Resolved 2027-01-02 (DEC-6):** approach proven on real captured assertions (M2.4); continue collecting real failures in M3.2/M4.3 and give each new failure class a typed/readable finding with raw detail fallback; no claim of full translation; public "readable errors" claims only for shown real failure classes |
| Is closure size/install time acceptable on slow links? | **Resolved 2027-01-02 (DEC-6 measurement gate in M3.2):** on the reference hardware over a constrained link (10 Mbit/s down, 2 Mbit/s up, 50 ms RTT; plus a slower ~5 Mbit/s check) record install time (offline image install is unaffected), initial enrollment/update download, typical incremental update and closure/image size; acceptance for public slow-link claims: a typical device-profile release reaches a device within 15 minutes initial download and a typical incremental update within 5 minutes at 10 Mbit/s; if exceeded, prioritize closure slimming/cache/delta work before making the claim; publish measured numbers, not guarantees |
| What compatibility promise and upgrade path apply before pilots? | **Resolved 2027-01-01 (DEC-4, ADR-099):** coordinator/signer N and N-1 (coordinator first), additive protocol changes, rollback-safe state with committed 7.2.1 fixtures (`tests/state_compat.rs`), option renames via `mkRenamedOptionModule`, bootCounting-capable nixpkgs assertion, layout v1 in place for life / v2 new installs, single-closure update with boot assessment/fallback, and [upgrade guide](../operations/upgrade-path.md); production gateway and backups remain M4.3 operational items; DEC-3 resolved 2027-01-02 by ADR-100 |
| Is pilot demand assumed correctly (teams with devices without Nix knowledge)? | **Resolved 2027-01-02 (DEC-6):** hypothesis to validate; M3.3 structured conversations (≥5 recorded conversations with device makers/Nix consultancies using business-plan questions); checkpoint one paying pilot by 2027-06-30 (business plan); if missed, reconsider target group before adding features; no feature investments based on assumed demand beyond the demo path |
| How do alternatives compare (NixFleet, Thymis, balena, Mender)? | **Resolved 2027-01-02 (DEC-6):** positioning baseline: NixFleet (signed GitOps for NixOS fleets), Thymis (web dashboard/device provisioning), balena and Mender (container device update platforms); differentiators: whole-system NixOS reproducibility, local/offline health rollback, customer-held keys/local signing, complete self-hosted core/no lock-in; do not publish a feature/price comparison table before a dated, verified M3.3 evaluation; revisit quarterly |
| Is an external security review complete before customer production? | **Resolved 2027-01-02 (DEC-6):** mandatory gate in M4.2 before any customer production use; scope includes ADR-091 authority/closed remote paths/rollback, ADR-092 enrollment attacks, ADR-099 update/boot fallback, Policy v2/approvals/agent ban (ADR-051/095), ADR-100 builder/trust boundary and hosted-service boundary; findings fixed and re-reviewed; pilots before completion run isolated with explicit customer consent; use grant/setup revenue for the review |

Spec-level questions (Podman vs Docker runtime, reference hardware, container
images in closure vs pulled on device, who creates the NixOS configuration for
an accepted device, pending-device retention and screenless recognition):
pending-device retention/screenless recognition were resolved in M2.2 (below);
the M2.3 profile questions are resolved by ADR-097 and the device-images spec
Phase 2a: Podman rootful through upstream `virtualisation.oci-containers` (no
Docker/rootless in that slice), images pulled on the device by digest by
default (`name@sha256:<digest>`, `pull = "missing"`) with an explicit in-store
archive route (`imageFile`, `pull = "never"`, `name:tag`), runtime path
credentials that never enter the Nix store (any secret backend), fully
qualified image names used as given (no implicit namespace/mirror rewriting);
M2.3 itself added no configuration/profile generation or resolution in core
(assigned existing configuration/profile references stay opaque). Decided
2027-01-02: **reference hardware** is one device type only — an x86_64 UEFI
fanless mini-PC, Intel N100/N305-class (or equivalent AMD), 8 GB RAM, 128 GB
SSD, dual GbE if available, standard UEFI/systemd-boot, no vendor-specific
lock-in; exact model/purchase recorded in M3.2; ARM/SD deferred; M2.3 is proven
on `x86_64-linux` in QEMU only and base/runtime update proof remains QEMU only
(hardware watchdog/firmware/boot proof belongs to M3.2). **NixOS configuration
for an accepted device:** nod core owns configuration generation/validation via
`nod.deviceProfile`, the canonical `device-container` template and the typed
intent/config compiler; the service never generates or keeps a competing Nix
configuration or second truth; for the first M3.1 demo the service UI collects
image reference/env/ports/volumes and commits/renders configuration through
core typed operations (template/deviceProfile/intent/config); manual operator
assignment of an existing config/profile at enrollment (M2.2) remains valid;
hand-written Nix stays first-class.
The scope of the 7.2.1 gate and review notes is tracked in `REL-2`/`REL-1`,
not duplicated as a separate decision.

**DEC-6 resolution (2027-01-02, product decision delegated by the
maintainer).** All mapped rows and spec-level questions are answered or
explicitly gated as above and in [product plan § Product
decisions](product-plan.md#product-decisions-2027-01-02); DEC-6 moves to
`Done/recent` with no open product decision. Validation evidence stays tracked
as explicit milestone gates: local signing usability (M3.2/M4.1), slow-link
measurements and real Nix failures (M3.2/M4.3), ≥5 conversations, alternatives
evidence and the paying-pilot checkpoint by 2027-06-30 (M3.3), external security
review (M4.2), and hosted-to-self-hosted history export/import before any
exit/self-hosted claim (M4.3). Reaffirmed already-resolved rows: screenless
device recognition (M2.2), Podman runtime and digest-pulled
images/credential paths (M2.3), and the compatibility promise/upgrade path
(DEC-4, ADR-099). Public claims remain gated by implemented features and these
gates.

**DEC-6 screenless resolution (2026-12-31, M2.2):** the screenless-device row
is resolved by the contract recorded in
[remote-enrollment.spec.md](../spec/remote-enrollment.spec.md) sections 5, 7
and 13 and the implementation decisions A1–A19 there: Entrance A/self-provided
devices use a host-bound single-device token from `enrollment.token_file` and
activate immediately; image devices always use a batch token delivered as the
installer seed `/nod-seed/enrollment.token` (copied to
`<state>/private/enrollment.token` mode 0600 owner `nod` after guard checks,
before the installed marker; schema v1, batch kind, coordinator pin match and
not expired, else installer `seed-invalid`; qcow2 seeding unsupported); the
device writes the secret-free `nod-enroll: state=… code=… label="…"
node=<first12> expires=…` line to `/dev/console` (ttyS0+tty1), journal and
`<state>/enrollment-status.json` (0644) and emits `enrollment_local_state` on
state changes; pending polling caps at 30 s with the retryable/terminal error
split; a no-output device is onboarded one at a time by accepting its one new
pending entry by node id (never by code); LED/QR/local page/audio/printed label
and the dashboard live in the service/external layer reading the status file
or device list.

## 3. Next — M1 Foundations

M1 comes from the [product plan § Sequence](product-plan.md#sequence). `M1.1`
is implemented (unreleased local commit); `M1.2`/`M1.3` are complete
(ADR-091/092 accepted and specs complete; ADR-091 core implementation landed
unreleased, ADR-092 implementation landed in M2.2).

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `M1.1` | `Done/recent` | Fix `nod iso --format`: `LocalIsoBuilder` now honours the requested format (`iso`, `raw-efi`, `qcow2`) instead of always building `isoImage`, and refuses unsupported formats typed | None | Unit tests prove format handling (and typed refusal for unsupported formats); VM/boot check where appropriate; CLI/reference docs and CHANGELOG/verification matrix updated | [device images spec](../spec/device-images-and-profiles.spec.md); [day-0 spec](../spec/day0-provisioning-and-scaffolding.spec.md) AC2 | core nod |
| `M1.2` | `Done/recent` | ADR-091 review → accepted; implementation specification completed (contracts, signing flow, trust boundary, local signer, hosted limits, negative tests); core implementation landed unreleased; gates `M3`/`M4` | `DEC-1` done | ADR-091 Accepted 2026-12-31; complete normative spec with config/wire/state/errors/CLI/catalog/MCP and negative-test plan for every remote path (spec 1,151 lines); unreleased core implementation with strict config/module, `release-authorization-v1` protocol, target verification/ordered state, closed remote paths, delivery-peer boundary, local rollback without coordinator, governance signer rules, catalog/CLI/MCP status+verify, local offline keygen/sign/statement-sign CLI and `tests/authority_cli.rs` + adversarial/offline-rollback `vm-authority` proof | [ADR-091](../adr/091-customer-held-deployment-authorization.md); [customer-held spec](../spec/customer-held-deployment-authority.spec.md); [verification matrix](../verification-matrix.md) | core nod (+ separate service repo for signing app UX) |
| `M1.3` | `Done/recent` | ADR-092 review → accepted; implementation specification completed (token issuance, enrollment protocol handler, coordinator registration, identity/trust, device UX/security); gates `M2.2` | `DEC-2` done | ADR-092 Accepted 2026-12-31; complete normative spec with schemas/state/errors/CLI/catalog/MCP and negative/VM test plan (spec 973 lines) | [ADR-092](../adr/092-remote-device-enrollment.md); [remote enrollment spec](../spec/remote-enrollment.spec.md) | core nod |

`M1.1` fix scope: verify the `IsoBuilder` port path and `LocalIsoBuilder`
honour the requested format end to end (`raw-efi`, `qcow2`, ISO), returning a
typed error for a format the builder cannot produce rather than silently
building `isoImage`. Keep the existing day-0 contract and update tests/docs
honestly. This is a prerequisite for `M2.1`.

`M1.1` resolution (2026-12-31, unreleased local commit on `develop`): the
shared pure `iso_build_attr` helper maps strict lowercase `iso`, `raw-efi` and
`qcow2` to `config.system.build.isoImage`, `.raw` and `.qcow`; the CLI validates
before host discovery/Nix evaluation and `LocalIsoBuilder` validates before
spawning `nix`, returning a typed `NodError::Config` listing supported formats.
Unit and CLI tests plus recorded gate results are in the
[verification matrix](../verification-matrix.md); day-0/device-images specs,
CLI help, product plan and CHANGELOG `Unreleased` updated. No VM/boot check was
run (no NixOS image fixture in this change); no version bump (unreleased).

`M1.2` implementation resolution (2027-01-01, unreleased local commits on
`develop`): the customer-held authority contracts in the
[customer-held spec](../spec/customer-held-deployment-authority.spec.md) are
implemented in `nod-domain` (release authorization/statement documents, golden
signing vectors, digest/state/order/closed-path types, approved errors),
`nod-protocol` (optional permit field and `release-authorization-v1` feature
with v2 bytes preserved), node config and NixOS module options/assertions,
`nod-application` (target acceptance/persistence order, worker rechecks,
delivery-peer boundary, closed-path gate, governance signer rules, coordinator
directory selection/attachment and no rollback permits to customer-held
targets), `nod-infrastructure` (private fsync+backup state store, bounded
directory loader, protocol gate) and CLI/catalog/MCP (`release_authorization_status`,
`release_authorization_verify`, local `nod authority` keygen/sign/statement-sign).
Proof: domain/application/infrastructure/config/CLI tests and schema snapshots
(see [verification matrix](../verification-matrix.md)), plus the two-VM
`vm-authority` check (compromised coordinator refusal, authorized release,
offline local rollback while the control link is down, ordering/replay/conflict
and private-key non-exposure). DEC-3 (operated builder, later resolved by
ADR-100 2027-01-02) and the separate signing GUI/hosted UI remain out of
scope/open; existing modes stay on their existing behavior and state. No
version bump (unreleased).

## 4. M2 — Device path (first end-to-end demo; depends on M1)

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `M2.1` | `Done/recent` | Self-installing device image layout v1 (ADR-096): `nod.deviceImage` owns `system.build.raw`/`qcow` (single raw source), public-only `nod-image/v1` manifest and `SHA256SUMS`, minimal offline installer with target selection/classification/confirmation state machine, strict `DeviceImageConfig` mirror and `nod iso` raw/qcow failure hint; installs the system to disk and boots it | `M1.1` | Pure `device-image-plan` check, module-eval fixtures/assertions, Rust config/hint tests and VM `vm-image-install` (raw P1 to blank 4 GiB and reboot; P2a/P2b first/second boot checks incl. node key/installed.json/image scan/checksums; qcow2 P3 installed-same overlay unchanged; P4 non-empty refusal unchanged; P5 ambiguous-target no writes); image contains no private key/reusable token/SSH host key; overwrite requires explicit confirmation or unattended/allow setting; docs updated. Full enrollment remains `M2.2` | [device images spec](../spec/device-images-and-profiles.spec.md); [ADR-096](../adr/096-self-installing-device-image.md); [user journeys](../architecture/user-journeys.md#the-first-ten-minutes) | core nod |
| `M2.2` | `Done/recent` | Enrollment end to end: operator command to issue/list/revoke a token; daemon/coordinator runtime handler for enrollment messages; device registers and appears in the dashboard; screenless/label/one-device-token UX per spec | `M1.3`, `DEC-2`, `DEC-6` screenless decision | NixOS VM test enrolls a new node through a relay without an inbound port; replay, concurrent redemption, expiry, revocation, wrong tenant, wrong pin, exhausted uses, lost-response retry and crash-around-consumption tests; token issuance not exposed over MCP; no token in logs/events/metrics/audit; policy and audit covered | [remote enrollment spec](../spec/remote-enrollment.spec.md); [ADR-092](../adr/092-remote-device-enrollment.md) | core nod (+ separate service repo for dashboard) |
| `M2.3` | `Done/recent` | Device-profile NixOS module (ADR-097): `nod.deviceProfile` turns one digest-pinned container image plus environment/ports/volumes/restart/limits into a Podman-backed NixOS system through upstream `virtualisation.oci-containers`; opt-in in-store archive mode; runtime credential paths and env files never enter the Nix store; strict `DeviceProfileConfig` mirror; foundation for templates P2/P3 and no inbound port required | `M2.1` (`DEC-3` does not gate: local module only) | Profile evaluates without nod-specific tools and yields readable upstream configuration; disabled host toplevel equals module-disabled baseline; module-eval proves rendered fields, archive mode, assertion negatives and path-literal refusal; `vm-device-profile` proves offline two-node digest pull, runtime credentials, loopback/0.0.0.0 port behavior, kill/restart persistence, tag-move resistance, specializations, offline archive and leak/auth-file/closure checks; Podman/Docker, closure-vs-pulled and credential decisions resolved in ADR-097/spec; templates remain thin layers; container health/rollback/broken-image proof is `M2.4` | [device images spec](../spec/device-images-and-profiles.spec.md); [ADR-097](../adr/097-device-profile-module.md); [product plan P2/P3](product-plan.md#product-ideas) | core nod |
| `M2.4` | `Done/recent` | Container health mapped to systemd/health checks; failed release rolls back without operator action; readable errors without Nix knowledge; offline device catches up | `M2.2`, `M2.3` | `vm-device-health-rollback` proves healthy v1b, crash-loop and HTTP-500 activation `Degraded` verdicts, automatic device-local rollback without operator action, quarantine refusal, volume data kept, findings naming `nod.deviceProfile.containers.web`/`...health.http`, audit/events/status, and offline catch-up to head v5 only with no non-loopback listener; module-eval health options/origins/health file; Rust classifier on captured real assertion output + ErrorBody `setting`/`raw_detail`; health maps to `requiredUnits`/existing checks; rollback semantics align with ADR-091 (shared `gitops.pull.local_rollback`, amended future customer-held field) | [device images spec](../spec/device-images-and-profiles.spec.md); [health verdicts spec](../spec/health-verdicts.spec.md); [ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md) | core nod (+ separate service repo for dashboard/hosted UI, physical hardware M3.2) |

`M2.1` resolution (2026-12-31, unreleased local commit on `develop`): the
`nod.deviceImage` NixOS module (`modules/nixos/device-image.nix`, imported by
`modules/nixos/default.nix`) builds a minimal installer closure plus payload
(`modules/nixos/device-image/installer.nix`) and a shellcheck-clean
`modules/nixos/device-image/nod-image-install.sh`, owning layout-v1
`system.build.raw`/`.qcow` outputs (`<baseName>.img`/`.qcow2`,
`nod-image.json` schema `nod-image/v1`, `SHA256SUMS`). Enabled payload hosts get
by-label ext4/vfat mounts and systemd-boot with layout/label/no-pinned-node-id/
no-store-secret/overwrite-policy assertions; disabled hosts have no raw/qcow
and unchanged toplevel. The installer verifies the medium, selects/classifies
targets read-only first (installed-same never writes and powers off; busy
refuses; non-empty requires `overwrite = "allow"` and unattended; interactive
confirmation requires `erase <disk>` on tty1), partitions/formats, installs
offline via `nixos-install`, verifies payload/boot files/guards (removing only
empty state directories created by `nixos-enter` activation/tmpfiles),
renames `installing.json` to `installed.json` and reports one
`nod-install: result=... reason=... stage=...` line. `NodConfig` has a strict
camelCase `DeviceImageConfig` mirror; `nod iso` adds the device-image hint on
raw-efi/qcow2 failures when disabled without refusing before build or changing
`iso`. Proof: `device-image-plan` check, module-eval fixtures/assertions, Rust
config/hint tests, schema snapshots unchanged, and `vm-image-install`
(P1/P2a/P2b/P3/P4/P5; KVM). Limits: `x86_64-linux` UEFI layout v1 only, no
Disko/ARM/SD/ISO replacement/rollback/recovery/bit-for-bit reproducibility
claim; image carries public material only and first boot creates the node key;
enrollment seed delivery and remote enrollment are M2.2. Proof record is in
[verification matrix](../verification-matrix.md).

`M2.2` resolution (2026-12-31, unreleased local commits on `develop`): the
remote-enrollment specification and ADR-092 are implemented in hexagonal
layers and documented in the [verification matrix](../verification-matrix.md):
signed schema-v1 token/request/response documents with domain separation and
display code/label rules; durable flock-serialized coordinator registry,
device/pending/token state machine, cleanup and limits; coordinator
`EnrollmentService` with in-memory rate/nonce guards, audit/events/metrics;
seven catalog operations, `nod coordinator enrollment` CLI, MCP exposure
(issue excluded) and schema snapshots; optional `remote-enrollment-v1`
protocol feature with boxed v1 payloads and one-exchange limited sessions for
unknown/pending/rejected/expired keys through the read-only registry gate;
daemon coordinator handler, cleanup task and metrics; background device
enrollment worker with sanitized token loaders, frozen pending display flow,
30-second pending poll cap, retryable/terminal backoff, console/journal/status
output, `enrollment_local_state` events, active identity persistence and
re-enrollment; plus installer seed-delivery support
(`/nod-seed/enrollment.token`). Proof includes domain/infrastructure/
application/CLI/worker/e2e tests, schema snapshots, module-eval, the new
two-VM relay-only `vm-enrollment` check (P0 legacy local path, P1
single-device immediate activation, P2 batch pending/accept within 30 s with
console/journal/status/list code match, P3 single-token replay
`token_exhausted`, P4 unknown-key heartbeat `session_limited` with unchanged
registry bytes, P5 re-enrollment acceptance revokes old key and old-key
handshake refused, P6 active device capability call refused by default-deny
policy) and re-run `vm-fleet`/`vm-daemon`. Limits: the hosted dashboard/UI,
LED/QR/local page/audio/printed-label recognition and hardware attestation
remain outside core (dashboard in the separate service repository);
configuration/profile generation and resolution are CFG-3/M3.1 (the M2.3
profile module adds only host-side `nod.deviceProfile` options; the enrollment
`profile` reference stays opaque); qcow2 seed-token delivery is not supported;
no multi-coordinator registry federation.

`M2.3` resolution (2026-12-31, ADR-097, unreleased local commits
`04c8eb9`/`b0e89ce`/`9269f1c` on `develop`; `DEC-3` does not gate): the pure
off-by-default
`nod.deviceProfile` NixOS module (`modules/nixos/device-profile.nix`,
imported by `modules/nixos/default.nix`) maps a fully qualified image name
plus tag/digest or in-store archive, optional runtime-path `registryAuth`,
non-secret `environment`/runtime `environmentFiles`, and
`containers.<name>` (`command`, `entrypoint`, `ports`, named `volumes` under
`stateDir`, numeric `user`, `network`, `restart`, `resources.memoryMiB`) to
upstream `virtualisation.oci-containers` with Podman
(`podman-<name>.service`). Pulled images use `name@sha256:<digest>` with
`pull = "missing"`; archive mode uses `imageFile`, `pull = "never"` and
`name:tag`; registry credentials and environment files are runtime path
strings (Nix path literals rejected, `/nix/store` refused) and never enter the
store, evaluation or logs. Assertions give per-setting messages and sane
defaults (loopback ports default `127.0.0.1`, firewall untouched; tmpfiles
create `stateDir`/container/volume directories with documented modes/owners;
`Restart=` at `mkOverride 90`; `always`/`on-failure` retry forever with
`RestartSec=2s`, `RestartSteps=6`, `RestartMaxDelaySec=60s`,
`StartLimitIntervalSec=0`; `never` disables backoff). `NodConfig` gains the
strict camelCase `DeviceProfileConfig` mirror shared with
`tests/fixtures/device-profile.nod.json` (unknown fields/bad enums rejected,
missing-field defaults). Proof (recorded in the
[verification matrix](../verification-matrix.md)): Rust config tests,
`module-eval` (disabled toplevel equals `disabledModules` baseline, rendered
oci-containers/login/restart/tmpfiles fields, archive mode, negative fixture
per assertion message, `builtins.tryEval` refusal of a `./pw` path literal and
shared-fixture JSON equality) and the offline two-VM `vm-device-profile` check
(CNCF distribution registry with test CA TLS/runtime htpasswd; device with
firewall on, ~1.5 GiB RAM and no nod daemon): boot without secrets fails login
and retries without staying failed; runtime secrets start pinned v1 with uid
1000, 64 MiB memory limit and 1000:1000 volume files; another node reaches
`0.0.0.0:8081` but not loopback `8080`; `podman kill` restarts and increments
the persistent counter; moving tag v1 to v2 and removing the local image
still pulls v1 by digest; v2 specialization updates while keeping data;
switching back to booted v1 with the registry stopped starts offline; archive
specialization loads the store archive offline; random secrets are absent
from journal/`systemctl show`/`/etc`, `/run/containers/0/auth.json` is root
0600, and the nod package is absent from the closure. Recorded proof: isolated
full workspace tests 1976 passed/0 failed/15 ignored across 87 sections plus
schema snapshots no diff; `module-eval` exact derivation realised (disabled
toplevel equality, rendered fields, archive/restart, assertion negatives,
path-literal refusal, shared fixture); `vm-device-profile` passed all phases
in 190.61 s. Limits: `x86_64-linux`
proof, rootful Podman only (no Docker/rootless/compose), no IPv6 bind
addresses/arbitrary host paths/devices/privileges, no image pruning, no
nod-delivered credentials, no container health/rollback/readable errors/offline
catch-up (M2.4), no configuration/profile generation/forms (CFG-3/M3.1; the
`profile` enrollment reference remains opaque), no bit-for-bit reproducibility
claim; no CLI/catalog/MCP/daemon/schema change.

`M2.4` resolution (2026-12-31, ADR-098, unreleased local commits on
`develop`): the device health contract is written to `/etc/nod/health.json`
(`nod-health/v1`, healthChecks values + origins) for daemon + pull-enabled
hosts; the device profile maps `containers.<name>.health.{enable,http,tcpPort,
startupSecs,startTimeoutSecs}` onto required systemd units, HTTP/TCP probes,
`settleSecs` and finite `TimeoutStartSec` at `mkOverride 90`; the target
worker loads the contract from the activation closure and judges with a settle
window, post-switch counters and early failures; `gitops.pull.local_rollback`
(Nix default derived from `deviceProfile.enable`) captures the running closure,
automatically restores it once after a `Degraded` switch/test activation under
the existing deployment lock, records `private/pull-local-rollback.json`
schema 1 stages/outcomes/quarantine, emits `pull_local_rollback` events,
`rollback` audit and label-only metrics, quarantines failed closures
(`gitops.pull_closure_quarantined`), skips first boot
(`no_previous_closure`), stops on `rollback_unhealthy`, resumes per durable
stage and treats an already-running rollback permit as a no-op; findings name
settings via origins; `nod_domain::nix_diagnostics::classify` extracts
settings from real assertion/upstream option output and `ErrorBody` carries
`setting`/`raw_detail` (last 16 KiB) with human CLI settings guidance; offline
intermittent devices catch up to head only (ADR-090). Proof: domain/infra/
application/CLI tests, real captured assertion fixture, module-eval health
fixtures/assertions, schema snapshots regenerated and `vm-device-health-rollback`
(two VMs: coordinator relay/registry/GitOps daemon + device firewall on,
~1.5 GiB RAM, intermittent) passing P1–P5. Limits: `x86_64-linux` QEMU only,
no Podman native `--health-cmd`/container logs, rollback does not restore
application data, boot/kernel failures and boot counting remain M3+/DEC-4,
physical hardware M3.2, hosted UI/config generation M3.1; the broken-build
nod-binary replacement case is covered by crash-resume unit tests, not the
VM.

`DEC-4` / base/runtime update path resolution (2027-01-01, ADR-099,
unreleased local commits on `develop`): one update unit (customer-signed NixOS
closure) with boot-level fallback via `nod.bootAssessment` (systemd-boot
bootCounting, `nod-boot-check.service` on `boot-complete.target`,
`nod-boot-recover.service` on failure of `nod-daemon`, initrd panic params,
optional watchdog setting), bootspec `boot_change_pending` reporting and
opt-in `rebootAfterBootChange`, daemon startup boot-assessment reconciler
(`private/boot-assessment.json` v1, fallback quarantine in existing
`pull-local-rollback.json`, event `boot_fallback`, audit `rollback` reason
`boot_fallback`, metric `nod_boot_fallback_total`, `exec.activate action=boot`
on the booted closure), pre-activation layout check
(`gitops.pull_layout_incompatible`), additive pull-status `boot_assessment`,
binding compatibility promise with committed 7.2.1 state fixtures and the
`vm-base-update` proof. Limits: QEMU `x86_64-linux`, injected panic, no
hardware watchdog/firmware/ESP power-loss/broken systemd-boot proof (M3.2),
N-1 binary skew by state fixtures not VM.

**M2 exit criteria (from the product plan).** The first demo has five steps:
boot a prepared image on a real device; the device enrolls and appears in a
minimal web dashboard; deploy a container by entering its image reference and
settings; deploy a deliberately broken version; health checks fail, the device
rolls back, and the dashboard shows why. Done when, per the
[product plan § First demo](product-plan.md#first-demo):

- a person without Nix knowledge completes steps 1–4 using only the UI and a
  one-page guide;
- the device needs no inbound port;
- rollback in step 5 happens without operator action;
- a device that was offline during a rollout catches up after reconnecting;
- the flow is covered by a NixOS VM test and has run on physical hardware.

**M2 exit-criteria evidence (2026-12-31, after M2.4):** the two-VM
`vm-device-health-rollback` check covers the device-side flow end to end:
a device without inbound ports (firewall on, relay-only loopback Iroh)
receives a working container release healthy, receives a deliberately broken
container release whose health fails, rolls back automatically without an
operator action, reports why (readable setting-named findings plus raw
health/audit/events), refuses the quarantined failed closure, rolls back an
HTTP-500 readiness failure, and catches up after being offline to the latest
head only. `vm-device-profile` covers the profile/registry/secret/offline
image behavior, `vm-enrollment` covers screenless enrollment, and
`vm-image-install` covers the self-installing image. The UI one-page flow
(M3.1), hosted service repository surfaces, configuration generation/forms
(CFG-3/M3.1, with core ownership decided 2027-01-02) and
physical-hardware validation/measurements (M3.2) remain M3 work; the reference
hardware is decided (one x86_64 UEFI fanless mini-PC; see
[product plan § First demo](product-plan.md#first-demo)) and the slow-link
measurement gate belongs to M3.2.

Not in the demo: multi-tenancy, SSO, billing, ARM/SD images, and any
augmentation direction the flow does not need.

## 5. M3 — Demo (depends on M2)

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `M3.1` | `Later` | Minimal web UI/API in the separate service repository: add a device with a token; see online/version/deviations; roll out a customer-signed release with rollback; see who changed what and when; customer-held signing workflow from ADR-091 (local signing tool; hosted UI is not sufficient authority); service UI collects image reference/env/ports/volumes and commits/renders configuration through core typed operations (`nod.deviceProfile`, canonical `device-container` template, typed intent/config compiler; service never generates or keeps a competing Nix configuration or second truth); no multi-tenancy yet | `M2`, `M1.2` (`DEC-1`); `DEC-6` configuration ownership (resolved 2027-01-02) | End-to-end UI demo flow with one-page guide; signing uses customer-run software and trusted-builder statement/digests; configuration committed/rendered through core typed operations; manual operator assignment of an existing config/profile at enrollment remains valid and hand-written Nix stays first-class; audit/evidence visible; service repo tests/acceptance; core remains self-hosted and complete | [product plan § Hosted service](product-plan.md#hosted-service-first-version), [§ Product decisions](product-plan.md#product-decisions-2027-01-02); [customer-held spec](../spec/customer-held-deployment-authority.spec.md#signing-experience) | separate service repo (+ core contract) |
| `M3.2` | `Later` | Physical hardware demo on the decided reference hardware (one x86_64 UEFI fanless mini-PC, Intel N100/N305-class or equivalent AMD, 8 GB RAM, 128 GB SSD, dual GbE if available, standard UEFI/systemd-boot; exact model/purchase recorded), one-page guide; execute and record the demo flow; slow-link measurement gate over a constrained link (10 Mbit/s down, 2 Mbit/s up, 50 ms RTT; plus a slower ~5 Mbit/s check): record install time (offline image install unaffected), initial enrollment/update download, typical incremental update and closure/image size; collect real Nix failures; validate local signing usability with a non-Nix person | `M3.1`, `M2`; DEC-6 gates (2027-01-02) | Recorded run on physical hardware (incl. hardware watchdog/firmware/boot proof); measurements recorded and assumptions updated; public slow-link claim only if a typical device-profile release reaches a device within 15 minutes initial download and a typical incremental update within 5 minutes at 10 Mbit/s, else closure slimming/cache/delta prioritized; publish measured numbers, not guarantees; guide validated by a person without Nix knowledge; new real failure classes get typed/readable findings with raw detail fallback; demo done criteria met | [product plan § First demo](product-plan.md#first-demo), [§ Assumptions and risks](product-plan.md#assumptions-and-risks), [§ Product decisions](product-plan.md#product-decisions-2027-01-02); [ADR-099](../adr/099-device-base-and-runtime-update-path.md) | separate service repo + core nod / hardware |
| `M3.3` | `Parallel` | User conversations and public presentation alongside M1–M3; validate demand without Nix knowledge and record findings; website leads with Entrance B and clearly visible secondary Entrance A (2027-01-02 decision); ≥5 recorded structured conversations with device makers/Nix consultancies using business-plan questions; alternatives positioning baseline recorded; checkpoint one paying pilot by 2027-06-30 (business plan), else reconsider target group; no feature investments on assumed demand beyond the demo path | Can start early; public claims gated by implemented features and these gates (`DEC-6` product decisions 2027-01-02) | Conversation notes/findings recorded (≥5); demand and alternatives evidence; dated verified alternatives evaluation before any comparison table; checkpoint result recorded; no public target message before its missing parts are implemented; public claims use measured numbers and real failure classes | [product plan § Direction](product-plan.md#direction), [§ Sequence](product-plan.md#sequence), [§ Product decisions](product-plan.md#product-decisions-2027-01-02); [business plan](business-plan.md) | maintainers / product |

`M3.3` validates the assumptions in the
[product plan § Assumptions and risks](product-plan.md#assumptions-and-risks)
with the 2027-01-02 product decisions as gates: the public website leads with
Entrance B and a clearly visible secondary Entrance A, revisited after M3.3
conversations if evidence contradicts; demand is validated through ≥5 recorded
conversations with device makers/Nix consultancies using the business-plan
questions and the one-paying-pilot checkpoint by 2027-06-30 (if missed,
reconsider the target group before adding features); the alternatives
positioning baseline is recorded and no feature/price comparison table is
published before a dated, verified M3.3 evaluation; no feature investments are
made on assumed demand beyond the demo path. Do not use target messages (see
[product plan § Direction](product-plan.md#direction)) before their missing
parts are implemented.

## 6. M4 — Pilots (depends on M3)

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `M4.1` | `Later` | Isolated per-pilot instance, customer signing in use (local signing usability validated with non-Nix users), customer-owned builder or one dedicated single-customer builder per pilot when the customer has no own builder per ADR-100 (no shared build farm), long-running device reliability record, incident/rollback drills, support and retention needs defined | `M3`, `DEC-1`/`DEC-2`/`DEC-3`/`DEC-4` (all resolved), `DEC-6` gates for pilots | One isolated instance per pilot; customer signing used; local signer usability observed with non-Nix users (friction recorded or signer UX improved additively, not the trust model); customer-owned builder/CI or one dedicated single-customer builder per engagement with the ADR-100 isolation/trust/quota model; reliability record maintained over time; incident and rollback drills executed and recorded; support/retention documented | [product plan § Sequence](product-plan.md#sequence), [§ Hosted service](product-plan.md#hosted-service-first-version), [§ Product decisions](product-plan.md#product-decisions-2027-01-02); [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md); [business plan](business-plan.md) | separate service repo + maintainers |
| `M4.2` | `Later` | External security review (mandatory gate before any customer production use); negative tests for trust rules; fix findings and re-review; scope includes ADR-091 authority/closed remote paths/rollback, ADR-092 enrollment attacks, ADR-099 update/boot fallback, Policy v2/approvals/agent ban (ADR-051/095), ADR-100 builder/trust boundary and hosted-service boundary; funded by grant/setup revenue | `M3`, `M4.1` preparation; `DEC-1`; DEC-6 security-review decision (2027-01-02) | Review scheduled/completed before any customer production use; negative tests for every trust rule (ADR-091 closed remote paths, replay/downgrade/expiry/wrong target/digest/crash, adversarial compromised coordinator and offline rollback VM; ADR-092 enrollment attacks and relay VM; ADR-099 boot fallback; ADR-100 builder/trust boundary and hosted-service boundary; Policy v2/approvals/agent ban); findings fixed and re-reviewed; pilots before completion run isolated with explicit customer consent | [product plan § Assumptions](product-plan.md#assumptions-and-risks), [§ Product decisions](product-plan.md#product-decisions-2027-01-02); [ADR-091 § Proof](../adr/091-customer-held-deployment-authorization.md); [ADR-092 § Proof](../adr/092-remote-device-enrollment.md); [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) | maintainers / core nod |
| `M4.3` | `In progress` | Operational readiness: production TLS gateway/coordinator/relay (currently only the in-repo loopback harness; no production service), operated binary cache allowed by digest and dedicated single-customer builder route per ADR-100 (no shared build farm), backups/restore, upgrade path and compatibility promise, base/runtime update strategy per `DEC-4`, hosted-to-self-hosted history export/import in a documented, versioned, self-verifying format (signed audit-chain entries and rollout history; customer-held signatures stay valid without service re-signing) before any self-hosted/exit claim, documented reliability/limits, Nix error clarity improvements from real failures | `DEC-3`, `DEC-4`, `M4.1`; DEC-6 gates (2027-01-02) | Core upgrade path/compatibility promise and base/runtime update mechanism documented/tested (ADR-099, [upgrade guide](../operations/upgrade-path.md), `vm-base-update`, `state_compat`, `boot-check-script`, module-eval); production gateway/coordinator/relay deployed and tested; backup/restore exercised; operated cache only as allowed (no shared build farm; builder route per ADR-100); history export/import format specified implementation-ready and implemented/tested (signed audit-chain entries and rollout history exportable/importable, self-verifying, customer-held signatures valid without service re-signing); Nix errors improved from recorded real failures (each new failure class typed/readable with raw fallback, no full-translation claim); reliability/limits documented | [roadmap § Deferred](roadmap.md#deferred--future-roadmap); [product plan](product-plan.md); [§ Product decisions](product-plan.md#product-decisions-2027-01-02); [user journeys](user-journeys.md#later-stages); [upgrade guide](../operations/upgrade-path.md); [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) | separate service repo + core nod |

**M4.3 readiness (2027-01-02, unreleased core):** the core upgrade path and
compatibility promise (`docs/operations/upgrade-path.md`, ADR-099), base/runtime
update strategy (`nod.bootAssessment`, boot fallback, layout pre-check,
`vm-base-update`, `boot-check-script`, `state_compat`, module-eval) are
documented and tested. Still open for full M4.3: production
gateway/coordinator/relay deployed and tested, backup/restore exercised,
operated cache as allowed by ADR-100 and the dedicated single-customer builder
route arranged per engagement (no shared build farm), hosted-to-self-hosted
history export/import specified and implemented before any self-hosted/exit
claim (DEC-6 product commitment 2027-01-02), documented long-running
reliability record, Nix error improvements from recorded real failures, and the
external security review (M4.2) (service repo/maintainers).

**Pilot entry criteria:** `DEC-1`, `DEC-2`, `DEC-3` and `DEC-4` resolved or
accepted; `DEC-6` rows resolved (2027-01-02) with validation gates tracked;
`M1`–`M3` done; external security review scheduled or completed as required for
the pilot's production use (mandatory before any customer production use;
pilots before completion run isolated with explicit customer consent). Pilots
run on isolated instances; do not build tenancy for them. A customer without
its own builder gets one dedicated single-customer builder per pilot per
ADR-100; no shared multi-tenant build farm and no service-held customer signing
keys.

## 7. M5 — Self-service platform (separate service repo, ordered by pilot needs; depends on M4)

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `M5.1` | `Later` | Tenancy, accounts and SSO/OIDC/SCIM/RBAC in the service | `M4`, actual pilot need | Tenant isolation, account lifecycle, OIDC/SSO/SCIM and role checks tested in the service repo; core has no tenant logic | [product plan § Sequence](product-plan.md#sequence); [roadmap § Deferred](roadmap.md#deferred--future-roadmap) | separate service repo |
| `M5.2` | `Later` | Billing, quotas, retention and reports | `M5.1`, pilot need | Billing/quota/retention/report flows implemented and tested in the service; no pricing/quota logic in core | [business plan](business-plan.md); [roadmap § Deferred](roadmap.md#deferred--future-roadmap) | separate service repo |
| `M5.3` | `Later` | Hosted coordinator/relay/gateway/build services, secret vault, policy-signing service, dashboards, compliance support, and further templates P3 as pilot demand requires | `M5.1`, `M4` outcomes | Hosted services deployed and verified against the boundary below; templates P3 remain thin core profile layers and are ordered by actual pilot needs | [roadmap § Deferred](roadmap.md#deferred--future-roadmap); [business plan](business-plan.md); [product plan P3](product-plan.md#product-ideas) | separate service repo (+ core nod for P3 profile layers) |

M5 ordering is determined by what pilots actually needed; do not build
tenancy before it is needed (pilots run on isolated instances). Boundaries
that remain binding:

- Core stays complete and self-hosted; **no tenant, billing or SaaS logic in
  core** ([ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md)).
- The customer's Git repository remains canonical; service databases hold only
  drafts and caches that can be exported.
- Customer-held signing stays authoritative ([ADR-091](../adr/091-customer-held-deployment-authorization.md));
  the hosted UI is not sufficient deployment authority.
- Shared hosted builders are not offered now ([ADR-100](../adr/100-trusted-builder-operation-and-build-location.md));
  Phase 2 shared multi-tenant builder starts only on the recorded trigger (at
  least two pilot customers without own builder/consultancy and a paid
  operating model) and requires an accepted spec/ADR update defining per-build
  ephemeral isolation (VM/microVM or equivalent) with no persistent state,
  isolated stores/caches, no secrets, restricted network, hard per-build and
  per-tenant quotas (CPU, RAM, wall time, disk, concurrency), per-customer or
  per-build builder keys and signed statements, provenance (builder identity,
  revision, evaluator/Nix version, closure digests, checks), audit/abuse
  controls and an external security review. Untrusted repository/block/agent
  code never executes in coordinator/signer/control plane.
- Exit/export from hosted to self-hosted must keep device identities and
  history in full, including signatures: signed audit-chain entries and
  rollout history must be exportable in a documented, versioned,
  self-verifying format and importable into self-hosted nod; customer-held
  signatures stay valid (no service re-signing); the service may store/serve
  but must not be the sole holder. Core owns the format and verifier; specify
  implementation-ready and implement before any self-hosted/exit claim (M4.3).
  Product commitment 2027-01-02 (see
  [user journeys](user-journeys.md#one-product-growing-depth) and
  [product plan § Product decisions](product-plan.md#product-decisions-2027-01-02)).

## 8. Parallel planning and validation track — Nix configuration layer / "Never write Nix"

ADR-095 revision 2 is **Accepted with conditions** (2026-12-31) after CFG-1
outcome "GO with conditions"; the specification is accepted and the full CFG-1
per-repo/risk record is in spec §11.3/§11.4. This track is separate from M1–M5
per the product plan: `CFG-1` needed nothing from M1–M3 and does not block the
device demo. **CFG-2 is implemented** (maintainer need recorded as trigger
2026-12-31): the read-only `config_check`/`config_explain` slice is implemented
off by default behind `.nod.toml [config_layer]` with typed proof levels,
tests, schemas and docs. **CFG-3 is implemented** (2027-01-01): the greenfield
intent compiler (`device-container` template, canonical loader v1, intent
domain/workspace, `config_propose`, `config_check --full`, CLI/catalog/schemas
and `vm-config-intents`) is off by default behind the same gate.
`CFG-4a` is **implemented off by default** (2027-01-01; trigger recorded as maintainer direction 2027-01-01 (own operations: existing nixfiles fleet)): the bounded existing-repository intent compiler slice (init/verify, evaluation-derived coverage, propose undo/evidence, local commit with optional branch and `--reprove`, undo, freeze, export; layout v1 and loader v1 unchanged) is specified in spec §19 B1–B23 and is landed with domain/application/infrastructure tests, pure Nix `checks.intent-existing-repo`, ignored real-Nix e2e and docs/matrix. `CFG-4b` is **implemented off by default** (2027-01-01; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet); no open CFG-1 evidence needed): spec §20 C1–C24 add intent schema v2 and one loader bump carrying exclude-module (`repo_path`/`modules_path`, module-graph proof, fallout confirmation), snapshot override/`freeze` acknowledgment and `remove`, stored all/tag/role selectors with refresh and drift, and the `package` value kind resolved from the system's own `pkgs`; v1 intents/loader v1 stay byte-identical and `config init --upgrade` migrates repositories with equal-drvPath proof. `CFG-4c` is **implemented off by default** (2027-01-01; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet); nixfiles use of adopt/release/detach or an apply gate unverified): spec §21 E1–E30 add derivation-diff attribution (`config_drv_diff`/ATerm reader) in check/propose and freeze/upgrade/handover equivalence gates, `config_gate` with deterministic git-common-dir records and four-evaluation I3, the plan-hash-bound apply gate (`[config_layer] apply_gate`, `GitOpsPlan.config_gate`, sync reconciler refusal), adopt claim, verified patch path with release/detach handover, and `config_export --intent`; v1/v2 intent bytes/loader/ProposalDigest/plan hashes (gate off) stay unchanged. `CFG-4d` (repo-own preference/in-scope diff) is **implemented off by default** (2027-01-02; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; CFG-1 R9 evidence (spec §11.3) shows the repo-feature bypass pattern in nixfiles; nixfiles use of brings/preference output is unverified): spec §22 F1–F18 + approved §22.4 F19–F30 replace the initial `OptionSnapshot` (measurement >60 s) with metadata-only `DefinitionIndex` + batched `OptionValues` (bisection, 24-call cap, 8 MiB), add declaration provenance, index-based brings diff, `--brings` on check/propose, explanation/propose preference findings and `--compare-alternatives`; "prefer" is reporting only with no stored state. Measurement accepted on `mob-nb-01`: fixture index warm 2.173 s / 486 entries / failed [] / 577 MB child RSS, values 256 paths 0.673 s; nixfiles scratch `cld-edge-01` warm 3.114 s failed [], `mob-nb-01` warm 3.821 s failed []. Proof: domain/app/infra tests, schema snapshots and ignored `config_cfg4d_e2e` (8.25 s warm); catalog counts and stored state/loader/policy unchanged. Limits: F27 coverage tokens (metadata-identical value-only and unfetched source coupling not listed; closure brings backstop), default-only options omitted, comparison out-of-scope effects not evaluated, no full workspace suite. `CFG-5`–`CFG-7` stay parked/on trigger.

| ID | Status | Outcome | Depends on | Proof / done when | Source | Owner |
|---|---|---|---|---|---|---|
| `CFG-0` | `Done/recent` | Deep design review + use cases/edge cases (`DEC-5` scope); rewrite spec; decide ADR-095 disposition | None; completed 2026-12-31 | CFG-0 design review recorded: ADR-095 revision 2 with D1–D8, rewritten spec with domain/ports, coexistence/single-truth model, U1–U5 use cases, full edge-case register, WP1–WP12 work packages, spike gates R1–R9; proposed amendments to ADR-016/051/063/071; no code claimed | [ADR-095](../adr/095-intent-compiled-configuration-overlays.md); [spec](../spec/nix-configuration-layer.spec.md); [ADR-094](../adr/094-intent-based-configuration-layer.md) | core nod |
| `CFG-1` | `Done/recent` | Phase 0 throwaway spike (no production code) against the nine evidence repositories (including `nixfiles`); per-repo report including failures (no averages); go/change/reject gate | `CFG-0` done; maintainer go-ahead; needs nothing from M1–M3 | Kill gates R1–R4 before implementation: R1 anchor/overlay works on every repo or design change; R2 zero false "proven" on ~20 trap cases vs hand ground truth; R3 source-coupling attribution for I3; R4 paired-eval p95 ≤ 10 s warm for ≤5 systems, ≤2 GB RSS (>30 s → model change). R5–R9 shape spec: loader vs generated Nix, metadata coverage/RSS, committed surfaces (inputs/HM/darwin/devshells/non-flake/flake outputs; completeness matrix §5.2), shadow-detection 100 %, repo-own PostgreSQL "brings". First experiment R1+R3 on `nixfiles` scratch copy: **passed 2026-12-31** (marker exact on 5/5; drvPaths identical 5/5 incl. no-op intent commit; full drvPath warm 12–29 s/host; IFD bootstrap finding). R2 trap cases **passed without false "proven"** (15 synthetic cases + exclude-module/F3 probes + nixfiles PostgreSQL/assertion/already-set cases; findings: explicit list order required, cross-system reference attribution, force-target conflict detection; log spec §11.3). R1/R3 all nine evidence repos complete: **R1 passed 9/9 with caveats** (anchor site per output builder/independently wired area — Mic92 HM second site, NixOS/infra four areas; hidden systems via project expression — jakehamilton 6 hidden NixOS; CppNix `pipe-operators` evaluator — mightyiam; overlay-repo mode not needed; standalone HM not wired in this pass), **R3 source coupling 4/9 repos** (Misterio77/Mic92/hlissner 100 %, jakehamilton 25 % of evaluable; 0 % in nixfiles/mightyiam/mitchellh/NixOS/infra/ryan4yin), closure-diff attribution + control commit separated every changed case → I3 must always attribute; partial cases (private inputs, cross-arch IFD, upstream errors) `not_evaluated`/`unprovable`. R2 ~21 cases no false "proven" incl. `apply` transformation case. R4 partial: nixfiles warm paired scope-5 = 7.26–7.28 s / ≤239 MB (within proposed interactive budget), scope-1 1.45–1.65 s; cross-repo warm query 0.61–1.13 s / 210–272 MB; full toplevel 12–29 s/host warm; `nod plan` comparison blocked by missing node identity key and other full-scope p95 open. R6 partial: 8 repos 16,292–17,670 option leaves, warm walk 0.83–1.14 s / 211–329 MB, structured coverage high (mightyiam 1,021 unspecified; nixfiles freeform ~100/17,670); jakehamilton hidden + `valueMeta` availability open. R9: nixfiles feature brings PostgreSQL+backup, drvPath=hand; upstream-only leaves backup false; resolver/ranking implementation open. R7 complete in scratch: darwin anchors/markers across 5 repos; non-flake project-expression adapter (raw non-flake `nixos-rebuild` bypass rule documented); nested HM per-user mount via static adapter handle (sharedModules only host-scoped); inputs literal edit+lock identical across Lix/CppNix, must use `--no-update-lock-file`, relative path inputs flavour-divergent, sub-flake overlay root works only via pinned non-relative base; flake outputs option-driven package + block formatter (apps/formatter/templates hand/block with output wiring); devshell block equal drvPath + byte-identical print-dev-env + working `nix develop`; `tryEval` missed missing-attribute errors. R8 hand-under-override detected via paired base eval. R9 upstream-only option leaves backup false vs repo feature brings PostgreSQL+backup; ranking implementation open. R5 loader matched hand/generated Nix across 15 R2 cases; D1 retained. **Spike outcome: GO with conditions (spec §11.4); ADR-095 revision 2 accepted with these conditions 2026-12-31 by maintainer direction; CFG-2 active.** Residuals tracked in CFG-2/spec: R4 `nod plan` comparison/remaining p95, R6 jakehamilton hidden/valueMeta, R7 policy choices, R9 resolver/ranking. Thresholds are maintainer proposals. | [ADR-095 § Delivery phases](../adr/095-intent-compiled-configuration-overlays.md); [spec § 11](../spec/nix-configuration-layer.spec.md#11-cfg-0--cfg-1-spike-risks-experiments-and-kill-gates) | core nod |
| `CFG-2` | `Done/recent` | Phase 1 read-only `config_check`/`config_explain`: structure-independent, no intent file; paired base/candidate evaluation; NixOS flake surface; off by default behind strict `.nod.toml [config_layer]` | `CFG-1` done; ADR-095 accepted 2026-12-31; trigger: maintainer need 2026-12-31 | Implemented slice: domain types/pure state derivation/proof aggregation/redaction; application use cases/fake-adapter tests; infrastructure Nix CLI typed evaluator, read-only source snapshots, NixOS surface adapter, local bounds/redaction; CLI `nod config check|explain`, catalog ops `config_check`/`config_explain` (ReadOnly, group Config, feature `config_layer`), policy v1 allow/deny with `require_approval` fail-closed, MCP tools only when enabled (default counts 60/59/30 preserved; enabled 62/61/32), four committed schema snapshots; docs/guidance/matrix updated; fake-nix contract tests plus bounded real-Nix fixture test. No NodeConfig/NixOS module change. | [ADR-095 Phase 1](../adr/095-intent-compiled-configuration-overlays.md); [spec §17](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-3` | `Done/recent` | Phase 2a greenfield intent compiler: profiles/templates/container systems (P2/P3/device entrance); same artifacts as CFG-4 (anchor + loader + intent data); first compiler slice before existing-repo overlays; must not block the demo | `CFG-2` or accepted plan; trigger rule | Implemented slice (2027-01-01, off by default): canonical loader v1 + byte-identical template copy, `templates/device-container/` and flake `templates.device-container`/`checks.intent-loader`; pure domain intent model/admissibility/gate/digest; typed `LoaderInfo`/`Admissibility`/`SystemClosure` queries, NixOS adapter base view (`base_view: true`, `highestPrio`), loader digest detection, renderer and Git intent workspace (flock, atomic write/fsync/rename, exact stage/restore, refusals); `config_check --full` levels 0–4 with three-way I3 attribution and level 4 toplevel/assertions/warnings; `config_propose` catalog op and CLI `nod config set|add|override|retract|propose` (state-changing, policy v1 fail-closed, no audit, all `config.*` codes), schema snapshots; `vm-config-intents` (intent-built toplevel `drvPath` equals hand equivalent; container serves env/port/volume/health; nod package absent; 21.64 s script, 180 s budget); docs/matrix. Plain builds work without nod via the template loader. | [ADR-095 Phase 2a](../adr/095-intent-compiled-configuration-overlays.md); [spec §18](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-4a` | `Done/recent` | Phase 2b bounded existing-repository intent compiler slice: `config_init`/`--verify` (anchor guidance, coverage), `config_propose` coverage/evidence/undo, `config_commit` (local Git CAS, optional branch, `--reprove`), `config undo`, `config_freeze`/`config_export` standalone Nix; layout v1/loader v1 unchanged; repo-own option preference (R9), adopt/detach/release, rollout and apply gate deferred | `CFG-3`, `CFG-1` evidence (R1–R4 killed); trigger: maintainer direction 2027-01-01 (own operations: existing nixfiles fleet) | Implemented slice (2027-01-01, off by default): domain workspace/commit/undo/equivalence types + tests; Git commit/CAS/restore/diff-tree (`GIT_TERMINAL_PROMPT=0`, `--` pathspec) and evidence store (0700/0600, newest 64) and frozen renderer; init/verify, commit/reprove, undo, freeze, export use cases with fake-service tests; catalog ops `config_init`/`config_commit`/`config_freeze` (StateChanging MCP no) and `config_export` (ReadOnly MCP yes), CLI and 8 new schema snapshots; `checks.intent-existing-repo`; ignored real-Nix e2e (15.6 s warm) with hand drvPath equality, undo, freeze/export equality and unchanged `flake.lock`; docs/matrix. Limits: freeze refuses source-coupled repos (4/9 evidence repos); `--verify` warning not attributed; no apply gate/push/PR/forge or audit; crash mid-write leaves staged drafts; CFG-4b/c/d deferred. | [ADR-095 § 2–6](../adr/095-intent-compiled-configuration-overlays.md); [spec § 19](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-4b` | `Done/recent` | Phase 2b2 intent schema v2 + loader v2: `exclude-module`, snapshot `override`/`remove` with `freeze` acknowledgment, role/tag/all selectors stored as written, package value kind, `init --upgrade` | `CFG-4a`; trigger: maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet); nixfiles need for tags/packages/exclusions not separately verified | Implemented slice (2027-01-01, off by default): spec §20 C1–C24 contract; loader v2 + template copy; base view specialArgs; schema v2 domain/ids/snapshots/drift/gate; exclude-module proof/fallout; snapshot remove/freeze; selector resolution/refresh/circular/drift; package value kind; `config_init --upgrade` equivalence; CLI/catalog/schemas; `checks.intent-loader-v2`, `checks.intent-existing-repo-v2`, ignored real-Nix v2 e2e; `vm-config-intents` re-run; docs/matrix | [ADR-095 § 2–6](../adr/095-intent-compiled-configuration-overlays.md); [spec § 20](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-4c` | `Done/recent` | Phase 2b3 hand boundary and rollout: adopt claim, release via verified patch path, detach, derivation-diff attribution, apply gate bound to plan hash | `CFG-4b`; trigger recorded 2027-01-01: maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not verified need; nixfiles use of adopt/release/detach or apply gate unverified | Implemented slice (2027-01-01, off by default): spec §21 E1–E30; ATerm derivation diff + bounds/redaction/check attribution; `HandChange`/`UnintendedEffect`; `config_gate` + gate record store + four-eval I3/drift; apply gate `.nod.toml [config_layer] apply_gate` + `GitOpsPlan.config_gate` (off byte-identical, off by default) and sync reconciler refusal; adopt claim; verified patch path; release/detach `config_handover`; export intent filter; catalog 78 enabled / 69 default / 70 MCP / 67 off / 38 read-only; schemas; docs/matrix/changelog | [ADR-095 § 2–6](../adr/095-intent-compiled-configuration-overlays.md); [spec § 21](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-4d` | `Done/recent` | Phase 2b4 repo-own option preference/brings (R9) and in-scope option diff (A18) | `CFG-4b`/`CFG-4c`; trigger recorded 2027-01-02: maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; CFG-1 R9 evidence (spec §11.3) shows the repo-feature bypass pattern in nixfiles; nixfiles use of brings/preference output is unverified | Implemented off by default (2027-01-02): spec §22 F1–F18 + approved §22.4 F19–F30 (DefinitionIndex + OptionValues fallback after original snapshot measurement gate >60 s); declaration provenance, index-based brings (check --full --brings, propose --brings), preference in propose/explain/check --brings, --compare-alternatives counterfactual, F27 limitations, reasons, CLI/schemas; measurement accepted (fixture index warm 2.173 s failed []; values 256 paths 0.673 s; nixfiles cld-edge-01 3.114 s, mob-nb-01 3.821 s failed []); ignored config_cfg4d_e2e 8.25 s; no new catalog op/count change/stored state/loader/policy change | [ADR-095 § 2–6](../adr/095-intent-compiled-configuration-overlays.md); [spec § 22](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-5a` | `Done/recent` | Phase 3a first bounded Policy v2 slice: v2 option-path/surface rules for config write operations, `config_commit` approvals bound to `ProposalDigest`, one signed config-commit audit entry; CFG-5b–5e deferred | `CFG-3`/`CFG-4`; trigger recorded 2027-01-02: maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals unverified; ADR-051 self-approval refused (single-maintainer caveat) | Implemented off by default (2027-01-02): spec §23 G1–G9 + A1–A6; `OptionPathPattern` parse/within/overlaps; PolicyDocument v2 fail-closed validation + signatures stable; ConfigPolicySubject (bounds 1,024 paths/256 systems) on propose/handover/freeze/commit with effect-dependent matching; `config_commit` approvals bound bare 64-hex `ProposalDigest`, agent approvers refused for `config_*` (`agent_not_allowed`), reprove fresh digest, v1 require_approval satisfiable; signed config audit entry under v2 with bounded ≤4 KiB redacted canonical detail and `config.audit_unavailable` receipt warning; CLI `commit --approval`/`approve --proposal-digest`; additive schemas; no new catalog op/state version; v1 byte-identical; docs/tests/e2e | [ADR-051 amendment](../adr/051-governance-policy-approvals-and-actor-audit.md); [ADR-095 § 7](../adr/095-intent-compiled-configuration-overlays.md); [spec § 23](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-5b-1` | `Done/recent` | Phase 3b bounded apply-side Policy v2 slice: `deploy_apply` subject from the plan-bound `config_gate` (delta or revision_full), one deploy approval bound to existing `GitOpsPlan.plan_hash`, global agent-approver ban, one signed v5 apply audit entry and CFG-5a gap fixes; CFG-5b-2/5c–5e deferred | `CFG-4c`/`CFG-5a`; trigger recorded 2027-01-02: maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals/apply gate unverified; maintainer continued autonomous execution 2027-01-02; ADR-051 self-approval caveat applies; no new ADR | Implemented off by default (2027-01-02): spec §23.2 F1–F6; `CONFIG_SUBJECT_CAPABILITIES` adds `deploy_apply`; `PolicySet::config_subject_required`; gate-backed apply subject derivation/verification (`get_gate`, `verify_digest`, base/revision intent reads, digest/delta-id evidence mismatch, revision_full fallback, inventory tags/roles); step-2 subject authorization + permit merge on `deploy_apply`; restricted-rule fail-closed on `deploy_apply`/`sync_apply` with gate-required and rollback exemptions; one plan-hash deploy approval unchanged store/protocol; global agent-approver ban for all capabilities and LocalAgent assertions; governed apply audit v5 entry with bounded redacted canonical detail; CFG-5a gap fixes (missing inventory fail closed, Completed-only rollout baseline, wildcard/combined restricted rules); no catalog/DTO/CLI/MCP/module/state/schema change; v1/gate-off byte-identical; tests + ignored real-Nix e2e | [ADR-051 amendment](../adr/051-governance-policy-approvals-and-actor-audit.md); [ADR-091 note](../adr/091-customer-held-deployment-authorization.md); [ADR-095 § 7](../adr/095-intent-compiled-configuration-overlays.md); [spec § 23.2](../spec/nix-configuration-layer.spec.md) | core nod |
| `CFG-5` | `Parked / on trigger` | Phase 3 forms/interfaces/policy/service integration: generated forms UI/CLI/MCP over typed operations; Policy v2 on resolved option paths/surfaces/systems; proposal/plan-hash approvals; secret references only; service tenant integration; customer Git canonical | `CFG-3`/`CFG-4`; accepted plan; trigger rule | Same typed proposal from all surfaces; policy v2/approval/audit tests; no secret values; service DB drafts/caches only; docs/schemas | [ADR-095 § 7](../adr/095-intent-compiled-configuration-overlays.md); [spec § 7.9/7.11](../spec/nix-configuration-layer.spec.md#79-policy-governance-security-and-signing-d8) | core nod + separate service repo |
| `CFG-6` | `Parked / on trigger` | Phase 4 building blocks: descriptor contract, conformance tests, versioned registry, provenance/signing, compatibility, curated trust | `CFG-4`; trigger rule | Block declares options as parameter interface; descriptor/version/conformance tests; registry/provenance/signing/compatibility/trust documented and tested | [ADR-095 § 7 / Phase 4](../adr/095-intent-compiled-configuration-overlays.md) | core nod |
| `CFG-7` | `Parked / on trigger` | Phase 5 agent path: agents create intents/patches through the same typed operations with the same proof/policy/approval/audit; agents never approve or sign; prompt-injection defense and action log | `CFG-5`/`CFG-6`; trigger rule | Agent proposal path reuses typed operations; tests prove no approval/sign authority; metadata treated untrusted; attribution/action log; no language model in deterministic core | [ADR-095 § 7](../adr/095-intent-compiled-configuration-overlays.md) | core nod |

`CFG-1` explicit constraints: throwaway tooling only in `/tmp/opencode` or a
scratch repository; report each repository individually including failures; no
average; must not block M1–M3; needs nothing from M1–M3; no production code
and no implementation until R1–R4 are killed and the ADR outcome is known;
thresholds are proposals for maintainers to fix before the spike starts; the
first experiment is R1+R3 on a `nixfiles` scratch copy.

CFG-2 resolution and residuals: the slice is landed on `develop` behind
`.nod.toml [config_layer] enabled = true` (off by default). It implements
`config_check`/`config_explain` over the NixOS flake surface with paired
base/candidate observations, read-only lock preflight (`--no-update-lock-file`,
`--no-write-lock-file`, pure/IFD-off), bounded timeouts/concurrency/raw output,
fail-closed redaction, policy v1 capability allow/deny (`require_approval`
fails closed, no approval/audit/state writes), CLI exit-code mapping, feature-
filtered catalog/MCP exposure and four committed schema snapshots (plus the
additive `config` group / two operation ids in
`capabilities_list.output.json`). Small documented additive API details:
`SurfaceAdapterPort::query_base_view`, `SourceFetchPort::scan_intents` and
optional `raw` fields on `Observation` option/value/inventory and
`SystemCheckReport` carry already-redacted raw detail without changing the
specified wire names. Deliberate CFG-2 residuals: the NixOS adapter
reported `base_view: false` in CFG-2 (CFG-3 A7 now reports `base_view: true`
and evaluates the anchor base view when `nod.intents.enable` exists); Nix
options do not expose per-definition priority metadata, so priorities/strength
are `null`/`unknown` unless metadata is present and conflict/shadow detection
relies on structured definition metadata plus the targeted value probe (CFG-3
A3 reads `highestPrio` where available); the minimal CFG-2 level-1 scan covers
`id`/`scope.systems` only (full schema/loader validation is implemented by
CFG-3 full check and writes); `OptionInventory` `include_values` is a hint and
no-path check queries each inventoried option under the operation budget
(large repositories can honestly hit `timeout`); opaque Nix errors are mapped
to `evaluation_failed` without parsing error text (structured
`impure`/`ifd_unavailable`/`evaluator_incompatible` remain available for
structured preconditions); I3 closure proof and level 4 full systems remain
deferred in the default interactive check (CFG-3 `--full` evaluates them).

CFG-3 resolution and residuals: the greenfield intent compiler landed on
`develop` (2027-01-01), off by default behind `.nod.toml [config_layer]
enabled = true`. It adds the canonical loader v1 and template copy
(`nix/intent-loader/v1.nix`, `templates/device-container/`), embedded
`device-container` template output, `checks.intent-loader` (pure loader
conformance including `_file` origins, per-system dispatch, base view and
template/hand `drvPath` equality), the domain intent model/admissibility/gate/
digest, additive typed surface queries (`LoaderInfo`, `Admissibility`,
`SystemClosure`, base-view wrapper), NixOS adapter implementation
(`base_view: true`, `highestPrio`), renderer preview, Git intent workspace
(flock on `<git-common-dir>/nod-config.lock`, atomic temp/fsync/0644/rename
writes, exact `git update-index` staging and byte/index restore, symlink/
ignored/dirty/concurrency refusals), full-depth `config_check --full`
(schema level 1 from the evaluated snapshot path, three-way I3 attribution
with `source_coupling`/`cross_system_reference`, level 4
`drvPath`/assertions/warnings with `closure_timeout_secs = 300`), and
state-changing `config_propose` (CLI `nod config set|add|override|retract|
propose`, levels 0–4, gate A17, dry-run/revert, `ProposalDigest`, catalog op
with `mcp_exposed: false`, policy v1 fail-closed, no audit). Catalog counts:
69 default (67 MCP, 35 read-only) unchanged; with the gate enabled at CFG-3
landing: 72 catalog operations, 69 MCP tools, 37 read-only tools
(`config_propose` is CLI/catalog only); CFG-4a then raises the enabled counts
to 76 catalog operations, 70 MCP tools and 38 read-only tools. Schemas: new
`config_propose.{input,output}.json`, extended
`config_check.{input,output}.json`/`config_explain.output.json` and additive
`capabilities_list.output.json`. Proof: workspace tests (domain/property,
application fake service covering outcomes/refusal codes/policy/feature gate,
infrastructure real-Git and ignored real-Nix fixture levels 0–4, CLI/MCP/
schema contracts), `checks.intent-loader`, `checks.module-eval`,
`vm-config-intents` and docs. Deliberate residuals: in-scope effects/brings
are deferred (`option_diff_deferred` coverage limitation), I3 dependency paths
are not computed (`cross_system_dependency_path_unavailable`), value kinds
other than `literal`, anchors in existing repositories, selectors/HM/darwin/
exclude-module belong to CFG-4+, writes stage working-tree drafts without
commit/branch/PR creation, and a crash mid-write leaves staged drafts (no
journal). `config_propose` requires layout v1 (`nod/intents`; otherwise
`config.layout_unsupported`), scans literal values for secrets, and documents
that literals are stored in the world-readable Nix store.
CFG-4a resolution and residuals (implemented 2027-01-01, off by default): trigger recorded as maintainer direction 2027-01-01 (own operations: existing nixfiles fleet); spec §19 B1–B23 is the normative contract (no new ADR; B12 frozen-module deviation recorded in ADR-095 status). Layout v1 and loader v1 unchanged; coverage is evaluation-derived and checked before every non-init write; `config_propose` records evidence only for clean-tree proposals and accepts `undo`; `config_commit` uses local Git compare-and-set/branch creation with `--reprove`; `config_freeze`/`config_export` share the frozen standalone renderer. Catalog counts: 69 default (67 MCP, 35 read-only) unchanged; gate enabled 76 catalog, 70 MCP, 38 read-only. Proof: domain unit tests, `config_existing_repo_service` 9/9, infra real-Git tests, `config_cli` 6/6, `mcp_server` 11/11, schema snapshots, pure Nix `checks.intent-existing-repo`, ignored real-Nix e2e (15.59 s warm on mob-nb-01, Lix 2.95.4), evaluated `intent-loader`/`module-eval` drvPaths. Deliberate limits: freeze fails on source-coupled repositories; `--verify` warning does not attribute source coupling versus plumbing; no apply gate/push/PR/forge; no nod audit record; crash mid-write leaves staged drafts; optional nixfiles 5-host timing not measured. CFG-4b (schema v2/loader v2) was implemented in the following slice; CFG-4c (hand boundary/rollout/apply gate) was implemented in the next slice; CFG-4d (repo-own preference/in-scope diff), plus CFG-5–CFG-7, remain parked/on trigger.

CFG-4c resolution and residuals (implemented 2027-01-01, off by default): trigger **maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet)** — recorded as maintainer direction, not as a verified need; nixfiles use of adopt/release/detach or an apply gate is unverified. Normative contract: spec §21 E1–E30 (no new ADR); lead accepts under ADR-095 D5/D6: optional `GitOpsPlan.config_gate` and `.nod.toml [config_layer] apply_gate`, D5 derivation-diff-before-build deviation (reusing resolve_closures' exact drv_path, no second build pipeline), §7.6 plan-hash-bound apply gate with sync refusal; ADR-076/095 notes updated. Aterm derivation graphs (`Derive([` on Lix 2.95.4 and CppNix 2.35.6), bounded 50k/8 MiB/64 roots/16 paths depth 64, redacted root causes; check full/attribution, freeze/upgrade SourceCouplingOnly acceptance, init verify source-coupling vs plumbing; direct `config_gate` four-evaluation I3/truth table/drift, deterministic digest record store 0700/0600 newest 64; apply gate checks after resolve_closures in GeneratePlanUseCase (fleet_plan/deploy_apply), resume by digest, sync refusal; adopt admission/equivalence; verified patch path `git apply --check --index -p1 --whitespace=nowarn` with 0600 temp under git-common-dir and byte/index-exact restore; release/detach handover gates and evidence `patch_digest`/trailers/undo refusal; export `--intent`; catalog 78/69/70/67/38; additive schemas with `UPDATE_SCHEMAS=1`. Proof: domain 520 tests + properties; app lib 537 + `config_existing_repo_service` 13 + `config_propose_service` 5; infra config_layer 37 + `toml_config` 16; ignored real-Nix `config_cfg4c_e2e` 16.63 s, CFG-4a/4b e2e 16.55/33.41 s, CFG-3 attribution 7.63 s; root `config_cli` 6, `mcp_server` 11, `cli_contract` 22, `state_compat` 13, schema snapshots 2 (private namespace); clippy all-targets `-D warnings` for changed crates and root; Nix checks on clean `846ea73` (Lix 2.95.4, online substituters; offline first failed on missing bootstrap outputs): `intent-existing-repo-v2`, `intent-loader-v2`, `module-eval` (release nod build 9m28s) all exit 0. Deliberate limits: no real deploy-refusal VM; plan-binding `base_unverified` is an additive field inside `config_gate`; package adopt unsupported (JSON only); policy v1 cannot distinguish release from detach; no audit/daemon/MCP writes; no full `cargo test --workspace`.

CFG-4b resolution and residuals (implemented 2027-01-01, off by default): trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet), not a verified nixfiles need for tags/packages/exclusions; spec §20 C1–C24 is the normative contract (no new ADR). v1 document bytes/ids/loader v1 are unchanged; schema v2 is written only when a v2 feature is used. Loader v2 accepts schema 1 (exact v1 rules) and schema 2, keeps the same `nod.intents.*` options and static dispatch, adds package resolution via `pkgs` and exclusions via `disabledModules` (base view uses reserved `specialArgs` `nodIntentsBaseView` plus `enable=false`). `config_init --upgrade` writes only `nod/loader.nix` with P/Q toplevel/assertion equivalence; fresh init writes v2; plain init on v1 reports `no_change` with `loader_upgrade_available`; a v1 loader refuses v2-producing proposals before locking. `config_propose` adds exclude-module (module graph pre-write, `exclusion_ineffective`/I2, fallout report and `--confirm-fallout`), snapshot remove/freeze (`--freeze`, base digest, `snapshot_unrepresentable`/`snapshot_base_diverges`/`snapshot_element_absent`), selectors (inventory via `operations::discover_hosts`, resolution in digest/evidence, circular refusal, refresh, drift) and package values (admission/level 2 drvPath proof, package-list override/remove deferred); `config_check --full` reports drift and exits 1 when non-empty; frozen/export renderer covers exclusions/packages/selectors. Catalog ids/counts are unchanged (69/67/35 default, 76/70/38 enabled); policy v1 unchanged; no NodeConfig/NixOS module/`.nod.toml` changes. Proof: spec §20 domain/property tests, application fake tests, infrastructure tests, pure Nix `checks.intent-loader-v2`/`checks.intent-existing-repo-v2`, ignored real-Nix e2e (`init --upgrade` equal drvPath, exclude fallout+confirm, snapshot remove, tag selector/refresh, package add equal hand, commit/nodless eval/freeze/export/lock unchanged; 36.48 s warm on mob-nb-01, Lix 2.95.4), existing `intent-loader`/`intent-existing-repo` re-run, `vm-config-intents` re-run, `module-eval.drvPath` evaluation, schema snapshots. Deliberate limits: upgrade refuses source-coupled repos; exclusion requires `evalModules.graph` and needs path-valued module list entries for `repo_path` path identity in tests (CppNix lazy-trees identity untested); module-key exclusion, package refs into flake inputs/outputs, package-list override/remove, name-glob/group/include-exclude selectors, secret/block/template/default kinds, HM/darwin, CFG-4c/4d and push/PR/forge/apply gate remain deferred; selector intents do not follow label changes until refresh (CI `check --full` shows drift); `config_cli`/`cli_contract`/`mcp_server` tests ran under a private user/mount namespace masking the host `/etc/nod`/`/var/lib/nod` state (`config_cli` 6/6, `cli_contract` 22/22, `mcp_server` 11/11; no test logic changed); full workspace test suite not completed on the constrained host (listed targeted suites passed).

CFG-5b-1 resolution and residuals (implemented 2027-01-02, off by default): trigger **maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet)** — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals/apply gate unverified. Maintainer continued autonomous execution on 2027-01-02. Honest caveat: ADR-051 refuses self-approval, so a single-maintainer fleet can only use `require_approval` with a second local identity. Normative contract: spec §23.2 F1–F6; CFG-5b-1 only (CFG-5b-2 structured audit v6/ADR-061 amendment and ADR-091 gate-digest wire field, CFG-5c, CFG-5d and CFG-5e stay deferred; no new ADR). Domain adds `deploy_apply` to `CONFIG_SUBJECT_CAPABILITIES`, `PolicySet::config_subject_required(actor, capability)` matching restricted v2 rules including `*`/combined globs, and a plan-hash sensitivity test for every `config_gate` field. Application `apply_subject` derives the apply subject from the plan-bound gate record (`get_gate`, `verify_digest`, base/revision intent reads, revision-set digest and delta changed-id verification with `config.evidence_mismatch`, delta vs `revision_full` fallback, plan targets + inventory tags/roles, bounded subject); `deploy_apply` evaluates step 2 after gate checks before `preflight_audit` and merges permits (approval OR, plan OR, max_hosts min, canary constraints), failing closed `config.policy_subject_unavailable` for restricted rules without a subject; `sync_apply` fails closed the same way while preserving `config.apply_gate_path_unsupported` and rollback exemptions; governed applies append one signed v5 `config` audit entry (`capability: deploy_apply`, outcome applied/failed, gate revision, approval id, deploy run_id, ≤4 KiB redacted canonical JSON detail) with `record_strict`. Global agent-approver ban covers every capability (ApprovalService, stored approvals, request approval, LocalAgent assertions in enforcement and remote validation) with reason `agent_not_allowed`; agents may request/consume. Gap fixes: missing inventory system fails closed; only Completed non-empty rollout revision verifies gate base; restricted-rule helper used. Proof: domain lib 545 + properties 7; application lib 555 (1 ignored), `config_cfg5b_service` 4/4, `config_propose_service` 7/7, `config_existing_repo_service` 18/18, `config_layer_service` 13/13; infrastructure lib 473 passed (2 ignored; an earlier parallel run hit two unrelated detached local-deployer tests with ETXTBSY/stale-probe timeouts that passed individually and in a full rerun), `config_layer_integration` 9 non-ignored/4 ignored; ignored real-Nix `config_cfg5b_e2e` 4.93 s warm (config gate + v2 require_approval deploy_apply → plan/apply refused approval_required → uid:1 plan-hash approval in private namespace → apply succeeds → signed v5 apply audit detail delta → replay used; Completed rollout gives base_unverified false); schema snapshots/root contracts unchanged; Nix checks on clean `76f34dc` (Lix 2.95.4; no `--offline`): `intent-loader`, `intent-loader-v2`, `intent-existing-repo`, `intent-existing-repo-v2` and `module-eval` all exit 0 (details in the verification matrix). Limits: apply-side subject requires the real config gate record/intents; `sync_apply` cannot derive a subject (gate-required remains unsupported); restricted rules apply only to actor+capability matches and rollback paths stay exempt; ADR-060/061 formats, catalog counts/MCP, `.nod.toml`, NixOS module, NodeConfig, state layout and schema snapshots unchanged; structured audit v6 and ADR-091 wire field deferred to CFG-5b-2; no full `cargo test --workspace`.

CFG-5a resolution and residuals (implemented 2027-01-02, off by default): trigger **maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet)** — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals is unverified. Honest caveat: ADR-051 refuses self-approval, so a single-maintainer fleet can only use `require_approval` with a second local identity, weakening the own-operations claim more than CFG-4 did. Normative contract: spec §23 G1–G9 + A1–A6; CFG-5a only (apply-side Policy v2/gate-digest/ADR-091 binding/structured audit v6/global agent ban, forms/descriptor metadata, `secret` value kind and service tenant integration stay CFG-5b–5e; no new ADR). Domain `OptionPathPattern` (same quoting as `display_dotted`, policy `*`-only glob, quoted literals, `**`/unquoted `?` rejected, `within`/`overlaps`), version 2 document validation (v1 fields rejected, present-empty lists rejected, 64 patterns/rule, 32 segments/256 bytes, subject-capability check), `ConfigPolicySubject` bounds and effect-dependent matching (allow every path within pattern/scope all systems; deny/require_approval any overlapping path or scoped system; absent subject never matches restricted dimensions; v1 ignores config and signing bytes/digest golden unchanged). Application: `authorize_config_subject`; subject builders in `config_support`; propose authorizes before lock/write/proof (explicit systems before evaluation), handover before patch, freeze before write, commit after head/tree/clean checks via touched intents with `config.evidence_mismatch` digest check; non-commit ops refuse `require_approval`; commit approvals bind bare 64-hex `ProposalDigest` (catalog plan-required, TTL/store v3 unchanged), reprove uses fresh digest, handover `--commit` hint, agent approver refusal `agent_not_allowed`, v1 require_approval commit satisfiable; v2 config commit writes one signed audit entry (`config`, committed/failed, capability+approval_id, revision, ≤4 KiB redacted canonical JSON detail) with `config.audit_unavailable` receipt warning and no rollback. CLI `config commit --approval`, `approve --proposal-digest` (`conflicts_with` alias); additive schemas; catalog counts 69/67/35 default 78/69/70/67/38 enabled unchanged; MCP unchanged. Proof: domain lib 543 + properties 7; application lib 543 (1 ignored), `config_propose_service` 7/7, `config_existing_repo_service` 18/18, `config_layer_service` 13/13; infrastructure lib 473 (2 ignored) + `config_layer_integration` 9 non-ignored/4 ignored; schema snapshots 2/2; root contracts under private namespace `config_cli` 6/6, `mcp_server` 11/11, `cli_contract` 22/22, `state_compat` 13/13; ignored real-Nix `config_cfg5a_e2e` 4.27 s warm (propose → commit refused `policy.approval_required` → second-uid uid:1 approval in private user namespace → commit succeeds with signed `config` audit entry → approval replay refused `used`), plus CFG-4a/4b/4c/4d e2e 20.21/36.86/15.81/11.18 s and real integration 4/4; Nix checks on clean `3022ea4` `intent-loader`, `intent-loader-v2`, `intent-existing-repo`, `intent-existing-repo-v2` and `module-eval` (release build 9m28s) all exit 0; details in the verification matrix. Limits: read-only config ops (`check`/`explain`/`export`/`gate`/`init`) carry no subject and path rules do not apply; `config_commit` authorizes before acquiring the workspace lock and rechecks head/index/clean state under the lock before commit (so policy/approval refusals take no lock); no latest-evidence digest fallback under `require_plan`; apply-side Policy v2 and structured audit v6 defer to CFG-5b; `prefer`/CFG-4d unaffected.

CFG-4d resolution and residuals (implemented 2027-01-02, off by default): trigger **maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet)** — recorded as maintainer direction, not as a verified need; CFG-1 R9 evidence (spec §11.3) shows the repo-feature bypass pattern in nixfiles; nixfiles use of brings/preference output is unverified. Normative contract: spec §22 F1–F18 + approved §22.4 F19–F30 (no new ADR); "prefer" is reporting only (non-blocking, no stored preference state); no new catalog operation, schema version, loader change or stored state. The original F7 `OptionSnapshot` exceeded the 60 s warm gate (62.867 s, failed services abort) and was replaced by metadata-only `DefinitionIndex` plus batched `OptionValues`; fallback measurement accepted on `mob-nb-01`/Lix 2.95.4 (fixture warm 2.173 s, 486 entries, failed [], 577,040 kB child RSS; OptionValues 256 paths 0.673 s, evaluations 1; nixfiles scratch cld-edge-01 3.114 s failed [], mob-nb-01 3.821 s failed []). Proof: domain 530 lib tests + property suites, application 540 lib tests (including F22/fake preference tests), infrastructure config_layer 43 lib + 9 non-ignored integration tests, schema snapshots 2/2, ignored real-Nix `config_cfg4d_e2e` 8.25 s warm. Limits: F27 coverage tokens (value-only changes without metadata changes and unfetched source coupling not listed; F9 closure brings backstop), default-only options omitted (`highestPrio < 1500`), preference target repo-declaration uses shared reference index + target values (no second RepoOptionIndex), comparison P base index per finding, out-of-scope comparison effects not evaluated, IFD/error hosts map to not_evaluated/unprovable, no full `cargo test --workspace`. Nix checks on clean tree (mob-nb-01, Lix 2.95.4, configured substituters): `intent-loader`, `intent-loader-v2`, `intent-existing-repo`, `intent-existing-repo-v2` exit 0 on HEAD `f615911`; `module-eval` exit 0 on `84da04d` (release nod build 10m49s; `f615911` adds only the CFG-3 test expectation line). Root contracts under private namespace: `config_cli` 6/6, `mcp_server` 11/11, `cli_contract` 22/22, `state_compat` 13/13, schema snapshots 2/2; CFG-2/3 real integration 4/4, CFG-4a/4b/4c e2e 20.78/74.03/15.36 s. `CFG-5`–`CFG-7` remain parked/on trigger.

### Post-spike feature ideas (candidates, not committed; `IDEA-*`)

Detail, contracts, acceptance and limits live in
[spec §16](../spec/nix-configuration-layer.spec.md#16-feature-ideas-and-extensions-post-cfg-0-candidates);
the agnostic/dynamic fixture matrix is
[spec §11.2](../spec/nix-configuration-layer.spec.md#112-agnosticism-and-dynamics-test-matrix).
None is active work; each starts only after CFG-1 kill gates, ADR/spec
acceptance and the trigger rule, and must reuse existing types, proof,
evidence, policy and rollout paths (no second truth, no agent-only path).

| ID | Candidate | One-line outcome |
|---|---|---|
| `IDEA-01` | Proof-review CI/PR bot | Read-only `nod check --base` comment with semantic diff, conflicts/shadowing, `brings`, policy and proof; works without intents |
| `IDEA-02` | Try-in-VM / pre-rollout simulation | Disposable VM from candidate with boot/health/conformance tests as evidence (AUG-11) |
| `IDEA-03` | Fleet service blueprints | Multi-host recipes compose blocks/roles with scoped intents, cross-host proof and data map |
| `IDEA-04` | `nod doctor` + explain waterfall/`blame`/diff | Read-only config lint with proven fix proposals; provenance waterfall, Git/PR/rollout blame, host-to-host diff |
| `IDEA-05` | Update and impact planner + staged promotion | Fleet semantic impact before updates; staged promotion with diff/proof/canary/checkpoint/rollback |
| `IDEA-06` | Coverage heatmap and adoption wizard | Classify intent/hand/block/unprovable coverage and propose gradual adopt/block/migration steps |
| `IDEA-07` | Living configuration docs and service/data map | Generated docs/diagrams of services, ports, data, secret refs, backups, provenance; attachable evidence |
| `IDEA-08` | Secrets and certificate impact map | Rotation/renewal impact and expiry checks using references only, never values |
| `IDEA-09` | Drift detection and repair proposals | Explain deployed vs intended divergence and propose proven, approval-gated repair |
| `IDEA-10` | Codemod/migration assistant | Proven patch migration/renames and hand-to-block conversion; reverse detach/export |
| `IDEA-11` | Community gallery, remix and policy packs | Provenance-carrying templates/blocks/policy packs on federated registries; no walled garden |
| `IDEA-12` | Resource and cost estimator | Measured vs estimated closure/build/storage/transfer impact in preview; service owns billing |
| `IDEA-13` | What-if and blast-radius analysis | Read-only role/host/port/block-change impact before proposing anything |
| `IDEA-14` | Policy sandbox / self-service portal | Self-service inside policy-approved blocks/options/scopes; typed refusal + approval request otherwise |

## 9. Parked / on-trigger — Nix-augmentation directions (planning only, not committed)

These nineteen [Nix augmentation](nix-augmentation.md) directions are
**Proposed — planning only; no implementation claimed**. They are not ordered
or committed here. Only graduation through the sequence above and an actual
trigger (maintainer need, two independent prospective users, or a pilot
blocker) promotes one into `Next`; do not start one merely because it appears
in this roadmap.

| ID | Direction | One-line outcome | Trigger / dependency note |
|---|---|---|---|
| `AUG-1` | [Supply-chain provenance](../spec/supply-chain-provenance.spec.md) | Portable signed provenance statements, offline/target verification and pluggable transparency-log contract | Policy/SBOM/federated-builder/provenance demand; feeds SBOM, builders, store policy, secrets |
| `AUG-2` | [Agent-native Nix operations](../spec/agent-operations.spec.md) | Declarative agent operation plans over typed operations with typed observe/explain/draft/plan/apply and plan-bound least privilege | Agent demand (P5); natural early candidate after demo if pull exists, no second execution path |
| `AUG-3` | [Store over Iroh and remote environments](../spec/store-over-iroh-and-remote-environments.spec.md) | Verified lazy NAR/tree streaming, lightweight client and remote-environment descriptors; optional non-core remote-store adapter | Remote-environment/large-closure demand; builds on store-path distribution; protocol risk |
| `AUG-4` | [Attested secrets and workload identity](../spec/attested-secrets-workload-identity.spec.md) | Workload identity plus short-lived secret release leases; values never in logs/argv/config | Secret-lease demand; depends on stable identity/evidence and trusted closure/generation identity |
| `AUG-5` | [Generation checkpoints and disaster recovery](../spec/generation-checkpoints-disaster-recovery.spec.md) | Signed full-stack checkpoints and declarative recovery plans with open snapshot/restore adapters | Recovery demand; depends on provenance/closure identity/integration reconciliation; highest blast radius |
| `AUG-6` | [Nix SBOM and impact analysis](../spec/nix-sbom-and-impact-analysis.spec.md) | Offline software inventory/dependency graph, canonical SBOM adapters, advisory ingest and impact preview | User/enterprise impact/compliance demand; read-only early candidate; extends P6 evidence report |
| `AUG-7` | [Elastic federated builders](../spec/elastic-federated-builders.spec.md) | Open builder provisioner/runtime descriptors, ephemeral builder provisioning and capacity hints/metering | Capacity/cost demand after federation/attestation; high protocol/Nix-compatibility risk |
| `AUG-8` | [Nix evolution adoption](../spec/nix-evolution-adoption.spec.md) | Runtime Nix flavour/feature detection, gated behaviour and CppNix/Lix compatibility fixture matrix | Upstream feature demand (CA/dynamic/lazy-tree/external-build); low-risk recommended foundation |
| `AUG-9` | [Deterministic shared evaluation cache](../spec/distributed-eval-cache.spec.md) | Canonical deterministic evaluation cache key, content-addressed entries and signed/verified serve | Evaluation-cost demand after feature profiles/input pinning; read-mostly, self-hosted |
| `AUG-10` | [Signed flake-input mirror and private registry](../spec/flake-input-mirror-and-registry.spec.md) | Lock-pinned signed source bundles, self-hosted mirror and private registry | Flake-input reliability/offline/private-registry demand; feeds eval cache, updates, offline |
| `AUG-11` | [Pre-rollout verification environments](../spec/pre-rollout-verification-environments.spec.md) | Declarative verification scenarios, ephemeral environments and evidence/gates before rollout | Pre-rollout test demand; reuses provisioner boundary; never mutates live hosts |
| `AUG-12` | [Fleet static analysis](../spec/fleet-static-analysis.spec.md) | Open fleet fact model, validated rule packs and explainable preflight findings | Fleet preflight/CI demand; read-only early candidate; feeds service graphs/updates |
| `AUG-13` | [Service-aware rolling upgrades](../spec/service-aware-rolling-upgrades.spec.md) | Workload/service dependency graph and workload-aware waves/cohorts over existing rollout primitives | Service-continuity demand after static/verification graphs; no second scheduler |
| `AUG-14` | [Fleet bisect and change attribution](../spec/fleet-bisect-and-change-attribution.spec.md) | Read-only attribution timeline and bounded bisect plans using isolated verification oracle | Incident/change attribution demand after evidence/SBOM/verification |
| `AUG-15` | [Capability-based zero-trust access](../spec/capability-zero-trust-access.spec.md) | Declared service descriptors and ephemeral capability sessions over existing Iroh; no shell/SSH/new listener | Remote-access demand; must keep no-shell/no-PTY/no-new-listener boundary |
| `AUG-16` | [Hardware and node attestation](../spec/hardware-node-attestation.spec.md) | Open attester/verifier descriptors, challenge/nonce evidence and attestation-bound identity/gates | Hardware-trust/enterprise gate demand; feeds provenance, secrets, builders, rollout gates |
| `AUG-17` | [Offline and air-gapped operations](../spec/offline-airgap-operations.spec.md) | Signed offline bundles, export/import over removable media/directories and offline-first reconciliation within authority | Air-gapped/offline-site demand; composes input mirror, store paths, checkpoints, permits; no CRDT merge |
| `AUG-18` | [Nix-aware update and security automation](../spec/nix-update-automation.spec.md) | Discover/propose/verify updates and advisory gates as reviewable deterministic proposals; never auto-deploy | Update/advisory workflow demand after evidence/verification; forge adapters non-core |
| `AUG-19` | [Trust domains and delegation](../spec/trust-domains-and-delegation.spec.md) | Explicit domain descriptors, isolated keys/policy/audit and scoped, expiring, revocable delegation grants | MSP/enterprise/multi-domain demand; precedes cross-organisation federation/offline delegation |

Overlaps and possible first candidates (not scheduled, no commitment): P5 agent
operations (`AUG-2`), P6 evidence report, pre-rollout verification (`AUG-11`),
SBOM/provenance (`AUG-6`/`AUG-1`) and static analysis (`AUG-12`) could be
natural first candidates after `M2`/the demo if pull exists, consistent with
the [recommended first bets](nix-augmentation.md#recommended-first-bets).
[dependency graph](nix-augmentation.md#dependency-graph-and-sequencing) applies
if any direction graduates.

Document-hygiene candidates with no active plan: the older Proposed ADRs
[029](../adr/029-post-activation-health-verdicts.md),
[030](../adr/030-provider-loading-and-protocol.md) and
[031](../adr/031-configuration-model.md) (see `DOC-1`), and the older planned
next features F5→F9 recorded in the
[architecture roadmap](roadmap.md#deferred--future-roadmap) as planned and not
started. Neither is committed work or an implementation claim; verify their
described capabilities against the roadmap/specs before changing any status.

## 10. Explicit deferred limits and non-goals

These are recorded limits, not active backlog. They are pulled in only through
a trigger and the graduation/decision rules; concise sources are linked rather
than duplicating every micro-limit from the
[architecture roadmap § Deferred / future roadmap](roadmap.md#deferred--future-roadmap)
and [cache positioning § Explicit limits](cache-positioning.md#explicit-limits-and-deferrals).

| ID | Category | Deferred limits / non-goals (summary) | Source |
|---|---|---|---|
| `LIM-1` | GitOps 2.0 follow-ups | Multi-writer consensus, leader election and shared rollout authority remain out of scope; no split of one atomic step and no Nix remote-store wire protocol; optional full `nod sync` remote-cycle/canary VM check not implemented (in-process cycle/gate tests exist); daemon permit/rollout/build counters are JSON+Prometheus while store-distribution counters are JSON-only in the snapshot | [roadmap § GitOps 2.0 follow-ups](roadmap.md#deferred--future-roadmap) |
| `LIM-2` | Distributed Build limits | CppNix CA/dynamic/impure fixtures not live-tested (Lix rejects them typed); no periodic/background campaign retention pruning (pruning only on new campaign creation, fail-closed); no Nix remote-store-over-Iroh adapter (possible future separate non-core adapter); no federated capacity policy beyond explicit per-coordinator grants/one-slot reservation (no consensus/global fair-share); no straggler speculation; GC-root release best-effort; unacked retained build results persist until final ack/restart validation/state bounds | [roadmap § Distributed Build follow-ups](roadmap.md#deferred--future-roadmap) |
| `LIM-3` | Store-path deferred items | CppNix not live-tested (Lix 2.95.4 tested; JSON shapes handled); optional >8 GiB heavy VM not in default gate; no WAN/public-relay benchmarks; historical per-stream-export benchmark not rerun after shared export cache; no automatic source rebuild on missing path; no Nix daemon remote-store protocol; no cross-node multi-writer state; no external discovery/availability registry for core (earlier-wave sources plan/rollout-derived); bounded in-memory membership/manifest/SCC state; root-keyed publication ownership without per-consumer refcount; some application modules use direct filesystem I/O; MCP pulls have no external cancel trigger; fixed exponential retry without jitter or source-advertised capacity negotiation; unacked retained results until ack/restart bounds; persistent import roots under `shared/store/roots/` need manual cleanup; live CLI Ctrl-C and MCP live-daemon routing not covered by `tests/store_path_cli.rs` | [roadmap § Store-path deferred](roadmap.md#deferred--future-roadmap) |
| `LIM-4` | Cache deferred items | No TLS/mTLS termination in core (use a reverse proxy); no xz/bzip2 codecs; no multi-writer S3 coordination beyond single-writer-per-namespace (schema v2; v1 rejected without migration); no real-cloud S3 integration tests; no cargo-fuzz workspace or long soak campaigns; no public discovery/DHT/mDNS; no WAN/public-relay benchmarks; no transparency/provenance log beyond signed manifests/audit; no fleet-wide replication | [roadmap § Cache deferred](roadmap.md#deferred--future-roadmap); [cache positioning](cache-positioning.md#explicit-limits-and-deferrals) |
| `LIM-5` | SaaS control-plane features | API/UI/OIDC/SSO/SCIM/RBAC, billing/quotas, hosted gateway/relay/build service, secret vault, policy-signing service, dashboards/compliance/support live in the separate service repository (`M4`/`M5`), not core; core has no tenant/vendor logic | [roadmap § Multi-tenant SaaS](roadmap.md#deferred--future-roadmap); [product plan](product-plan.md); [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md) |
| `LIM-6` | Network hardening benchmarks | No OS-level NAT rebinding/CGNAT/IPv6-only harnesses, WAN/public-relay benchmarks, long soak/leak testing or cargo-fuzz workspace; current tests cover loopback and local relay/TLS fixtures only | [roadmap § Network hardening](roadmap.md#deferred--future-roadmap) |
| `LIM-7` | Production TLS gateway/coordinator service | Current checks use the in-repo loopback `nod-test-harness` gateway; no production gateway/coordinator service is deployed (operational readiness is `M4.3`) | [roadmap § Production gateway](roadmap.md#deferred--future-roadmap) |
| `LIM-8` | Out-of-band lifecycle | Node runtime installation, enrollment-token delivery and rescue of unreachable machines remain external operator workflows; remote enrollment may move token issuance/consumption but ADR-092 must state which parts move from out-of-band | [roadmap § Out-of-band lifecycle](roadmap.md#deferred--future-roadmap); [remote enrollment spec](../spec/remote-enrollment.spec.md) |
| `LIM-9` | Product non-goals | Not the right choice for managing Windows or macOS, running containers across a cluster, or updating an application without managing the system below it | [product plan § Direction](product-plan.md#direction) |

## 11. Release, verification and docs gates (definition of done)

No item is `Done` until its proof is executed and recorded. Never claim a
check that was not run; record exact commands, method, counts and limits.

### Standard code gate

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --offline -- -D warnings`
- Isolated full workspace tests: `--offline --no-fail-fast` with modest
  parallelism (record the isolation method and exact passed/failed/ignored
  counts; 7.2.0 baseline: 1843 passed, 0 failed, 14 ignored)
- Schema snapshots: when contract DTOs change, run
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots` and commit
  `docs/reference/schemas/`; always confirm main and protocol snapshot suites
  pass with no unexpected diff
- `git diff --check`
- `nix build .#default` (`--no-link --print-out-paths` as needed) and verify
  `bin/nod --version`
- `.#checks.x86_64-linux.module-eval`
- Release commits also run the 13 VM checks plus `providers` where feasible,
  sequentially/bounded if a single-process `nix flake check` is not feasible
  (15 flake checks total: `providers`, `module-eval`, and `vm-daemon`,
  `vm-fleet`, `vm-gitops-build`, `vm-gitops-pull`, `vm-gitops-distributed`,
  `vm-gitops-federation`, `vm-store-path`, `vm-artifacts`, `vm-cache`,
  `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`, `vm-cache-fleet`).
  Record exact results and method; never claim a full single-process
  `nix flake check` when it is infeasible (for example host memory limits).

### Documentation and release gate

- Update as applicable: ADRs/specs, `CHANGELOG.md`, `README.md`, architecture
  roadmap, architecture overview, verification matrix, `docs/agent-guide.md`,
  `docs/reference/configuration.md` and committed schema snapshots.
- Version bump in root `Cargo.toml`, all eight workspace crates
  (`crates/nod-*`), `Cargo.lock` and `flake.nix`; CHANGELOG release section
  with no `Unreleased`; annotated tag; GitHub release; verify with
  `gh release view`.
- Do not use target product messages publicly before their missing parts are
  implemented and their DEC-6 gates are met (local signing usability,
  slow-link measurements, real failure classes, dated alternatives evaluation,
  security review; product decisions 2027-01-02).

### nixfiles gate

- `nix fmt`, `deadnix --fail`, `statix check`, `nix flake check` (29 checks,
  bounded flags); pin the release with `nix flake update nod`.
- Rollout state completed with no error; per-host checks: closure, nod
  version, daemon active, 0 failed units, `node.toml` range, mesh-only
  firewall rule, state `applied=verified`; `nod sync status --all --drift
  --json` exits 0 with empty stderr; record integrations snapshot, Authentik
  31/31, OpenChamber PID/start unchanged, swapfile/directives/nix defaults.
- Coordinator-first out-of-band upgrade whenever a release makes `NodeConfig`
  strict parsing reject new fields or introduces breaking changes.

### Architecture invariants (AGENTS.md and binding ADRs)

- Hexagonal four layers; domain is pure; no opaque `anyhow!` in core; typed
  `NodError`/stable error codes.
- `application/catalog.rs` is the single source of machine-facing operation
  metadata/schemas/annotations; change operations in
  `application/operations/`, never a second tool list; regenerate/commit
  schema snapshots when contract DTOs change.
- `docs/agent-guide.md` is embedded in the binary and served as `nod://guide`;
  keep it self-contained and accurate.
- Iroh (node protocol) is the only remote transport; no SSH, no hidden inbound
  TCP listener; MCP exposes no shell/exec/ssh/repl/dashboard tools.
- Verify machine-surface counts (currently 60 catalog operations, 59 MCP
  tools, 30 read-only, 18 streaming as of 7.2.0) whenever operations change;
  ADRs 047–050 remain binding for control-plane/agent-interface work.

### Maintenance

Update this document at every release and plan change; keep statuses honest;
move completed items to a short `Done/recent` note and let the architecture
roadmap/CHANGELOG carry the full record. The next review is at the next
release. Decisions belong in ADRs/specs, not here; this document only orders
and tracks their work.

## 12. Recently completed (context, not backlog)

| ID | Status | Item | Evidence / context |
|---|---|---|---|
| `DONE-1` | `Done/recent` | `nod` 7.2.0 release and rollout | Tag `v7.2.0` at commit `8da607d`; nixfiles integration commit `33fa4366`; 5 hosts healthy including `hom-wrk-01` catch-up; release gate recorded 1843 passed, 0 failed, 14 ignored; module-eval passed; 13 VM checks and `providers` were not rerun at the 7.2.0 release commit (documented in CHANGELOG/README/roadmap) |
| `DONE-2` | `Done/recent` | ADR-093 standalone serving endpoint port range with in-band tickets live | Released in 7.2.0 with graceful lazy one-shot CLI endpoint shutdown; 7.1.1 client-port/diagnostics fixes and earlier capabilities remain documented in [roadmap](roadmap.md)/[CHANGELOG](../../CHANGELOG.md) |
| `DONE-3` | `Done/recent` | ADR-095 documentation commit `1050551` (local) | Proposed intent-compiled configuration overlays; updates ADR-094, spec update note, product plan and roadmap; not yet on `origin/develop`, will be pushed with `REL-2` |
| `DONE-4` | `In progress` | 7.2.1 fix commits `62b1621`/`dba17b8` under revision | `dba17b8` range-ticket pull-permit e2e test accepted; `62b1621` transport change requires the `REL-1` revision before release |

Full implemented history stays in the [architecture roadmap](roadmap.md) and
[CHANGELOG](../../CHANGELOG.md).
