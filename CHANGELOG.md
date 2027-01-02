# Changelog

All notable changes to `nod` are documented here. Releases are tagged `v7.x`;
`v7.2.1` is the current release and `v4.0.0` is the first public tagged release.

> **Current machine surface (7.2.1):** 60 catalog operations, 59 MCP
> tools, 30 read-only tools, 18 streaming operations (unchanged from 7.1.x/7.0.0;
> 7.0.0 replaced the 6.0.4 surface of 58 catalog operations, 57 MCP tools,
> 29 read-only tools and 17 streaming operations). Counts cited in older
> release sections below are historical for those releases.

## Unreleased

- **Trusted-builder operation and build location (DEC-3, ADR-100; docs only,
  2027-01-02)**: accepts ADR-100 as a product decision under maintainer
  delegation (not a verified market/pilot need): nod core provides
  local/offline signing/verification and GitOps pull/health/rollback with no
  tenant/builder service and never runs customer builds in a hosted control
  plane; the hosted service never holds customer signing keys or signs or
  substitutes builder statements. Phase 1: every release is built by a
  customer-appointed trusted builder; customer-owned builder/CI is the default;
  a customer without one uses one dedicated single-customer builder per pilot
  (separate machine/VM, no shared Nix store/cache, no
  coordinator/signer/control-plane or customer application secrets on the
  builder, repository evaluation/imports/IFD treated as untrusted code under a
  dedicated unprivileged user/sandbox, outbound network restricted to declared
  inputs/substituters, CPU/RAM/wall-clock/disk bounds, builds only from a pinned
  Git revision and `flake.lock`, builder closure/digests and Ed25519-signed
  trusted-builder statement with customer-pinned `--builder-key`, service only
  stores/relays statement bytes; provenance and operator log retention; no
  reproducibility claim). An operated binary cache may serve public/store
  closures by digest without replacing builder trust. A shared multi-tenant
  operated builder is deferred (Phase 2 trigger: at least two pilot customers
  without own builder/consultancy and a paid operating model; requires an
  accepted spec/ADR update defining per-build ephemeral isolation, isolated
  stores/caches, no secrets, restricted network, hard quotas, per-customer or
  per-build builder keys and signed statements, provenance, audit/abuse
  controls and an external security review; untrusted code never executes in
  coordinator/signer/control plane). Trusted-builder statement contract, wire
  formats, schemas and existing code unchanged; `nod authority statement-sign`
  remains the local/test helper. ADR-091, customer-held spec, product plan,
  implementation roadmap, roadmap, overview, README and business plan updated.
- **Remaining DEC-6 product questions resolved (docs only, 2027-01-02)**:
  recorded as product decisions under maintainer delegation, not verified
  market/pilot needs, in product plan § Product decisions and implementation
  roadmap DEC-6: local signing stays mandatory/default for customer-held mode
  (no service-side signing of release authorizations and no hosted-key
  weakening; validate usability in M3.2/M4.1; improve local signer UX/key
  options additively if needed); public website leads with Entrance B (device
  makers/teams without Nix knowledge) and a clearly visible secondary Entrance
  A; history moves hosted → self-hosted in full including signatures
  (documented versioned self-verifying export/import owned by core, customer
  signatures stay valid without service re-signing, not implemented today,
  required before any self-hosted/exit claim in M4.3); readable Nix errors
  continue from real captured failures with typed findings plus raw detail
  fallback and no full-translation claim; slow-link measurement gate in M3.2
  (10 Mbit/s down, 2 Mbit/s up, 50 ms RTT plus ~5 Mbit/s; 15 min initial
  download and 5 min typical incremental update acceptance at 10 Mbit/s, else
  prioritize closure slimming/cache/delta; publish measured numbers, not
  guarantees); demand validated via ≥5 recorded M3.3 conversations and one
  paying pilot by 2027-06-30 (else reconsider target group before adding
  features; no assumed-demand feature investment beyond demo path); alternatives
  positioning baseline (NixFleet, Thymis, balena, Mender) with no feature/price
  comparison table before a dated verified M3.3 evaluation (revisit quarterly);
  external security review is a mandatory M4.2 gate before customer production
  (scope ADR-091/092/099, Policy v2/approvals/agent ban, ADR-100
  builder/trust/hosted-service boundary; findings fixed/re-reviewed; pilots
  before completion isolated with explicit customer consent; grant/setup
  revenue); reference hardware is one x86_64 UEFI fanless mini-PC (Intel
  N100/N305-class or equivalent AMD, 8 GB RAM, 128 GB SSD, dual GbE if
  available, standard UEFI/systemd-boot; exact model/purchase in M3.2; ARM/SD
  deferred); nod core owns configuration generation/validation via
  `nod.deviceProfile`, the canonical `device-container` template and typed
  intent/config compiler, with the M3.1 UI committing/rendering through core
  typed operations and no service second truth. No code, schemas, wire formats
  or contracts change; DEC-3 build location is in ADR-100 above; DEC-6 moves to
  `Done/recent` with validation evidence tracked as milestone gates.
- **Apply-side Policy v2 for `deploy_apply`, plan-hash deploy approval, global
  agent-approver ban and apply audit (CFG-5b-1, off by default)**: extends
  Policy v2 restricted rules to `deploy_apply` (added to
  `CONFIG_SUBJECT_CAPABILITIES`; `PolicySet::config_subject_required` matches
  restricted v2 rules by actor/capability globs including `*` and combined
  globs). Step-1 authorization is unchanged; when a version-2 document is
  loaded and the plan carries `GitOpsPlan.config_gate`, `deploy_apply` loads
  the gate record by digest (`verify_digest`), reads base/revision intents,
  verifies the revision intent-set digest and `intent_set_delta` ids
  (`config.evidence_mismatch` on mismatch), derives a bounded subject (surface,
  plan target hosts with inventory tags/roles, changed paths `delta` or all
  revision paths `revision_full` when the record/verified base is
  unavailable), authorizes with the config-subject API and merges permits
  (approval OR, plan OR, `max_hosts` min, canary constraints). Restricted
  rules matching `deploy_apply` without a subject (including wildcard/combined
  globs) fail closed `config.policy_subject_unavailable`; `sync_apply` fails
  closed the same way while keeping `config.apply_gate_path_unsupported`;
  rollback paths are exempt. One deploy approval stays bound to the existing
  `GitOpsPlan.plan_hash` (which covers `config_gate{gate_digest,base_revision,
  revision,base_unverified}`); no new approval field/store/TTL/protocol; the
  ADR-091 gate-digest convention is documented and its wire field deferred to
  CFG-5b-2. Global agent-approver ban: actors with an agent identity are
  refused for every capability with reason `agent_not_allowed` (direct
  approval, pending request, stored old approval use) and signed
  `ApprovalAssertion` with a LocalAgent approver is refused
  `policy.approval_invalid`; agents may request and consume approvals.
  Governed `deploy_apply` under v2 writes one signed v5 audit entry
  (`operation: config`, `outcome: applied|failed`, host `local`,
  `capability: deploy_apply`, gate revision, approval id, deploy `run_id`,
  ≤4 KiB redacted canonical JSON detail `{gate_digest, plan_hash,
  base_revision, revision, intent_set_digest, changed_ids[≤64], surface,
  systems[≤64], paths[≤64], subject_basis, truncated}`) with `record_strict`
  after `preflight_audit`; v1/no-subject applies write none. CFG-5a gap fixes:
  missing inventory systems fail closed, only Completed non-empty rollout
  revisions verify a gate base, and restricted-rule helper closes apply bypass.
  No catalog/DTO/CLI/MCP/module/`.nod.toml`/state/schema change; ADR-060/061
  unchanged; v1 behaviors/signing/plan bytes unchanged. Trigger recorded as
  maintainer direction 2027-01-01 (autonomous roadmap execution; own
  operations: existing nixfiles fleet) — recorded as maintainer direction, not
  as a verified need; nixfiles use of Policy v2/approvals/apply gate
  unverified; maintainer continued autonomous execution 2027-01-02; ADR-051
  self-approval caveat applies; no new ADR; CFG-5b-2/5c/5d/5e deferred.
  Proof: domain/application/infrastructure tests and ignored real-Nix
  `config_cfg5b_e2e` (4.93 s warm), root contracts and Nix checks recorded in
  the verification matrix. Contract: spec §23.2 F1–F6.
- **Policy v2 for configuration writes, `ProposalDigest`-bound commit
  approvals and config-commit audit (CFG-5a, off by default)**: adds policy
  document version 2 with optional rule `surfaces` (1..=64 byte ids/globs)
  and `option_paths` patterns using the same quoting as `OptionPath::
  display_dotted` (unquoted `*` matches one segment with policy glob
  semantics, quoted segments literal, `**` and unquoted `?` rejected; pure
  domain `OptionPathPattern` with `within`/`overlaps`). Validation fails
  closed (version 1 fields rejected "requires policy version 2",
  present-but-empty lists rejected, ≤64 patterns/rule, 1..=32 segments and
  ≤256 bytes per pattern, rules must match `config_propose`/`config_commit`/
  `config_handover`/`config_freeze`; older binaries reject version 2; v1
  signing bytes and `policy_digest` golden unchanged). Config subjects
  (`ConfigPolicySubject` surface/systems/paths, bounded 1,024 paths and 256
  systems, never truncated) come from compiled intents and resolved
  `scope.systems` for `config_propose` (authorized before lock/write/proof),
  `config_handover` (before patch), `config_freeze` (before write) and
  `config_commit` (after head/tree/clean checks, before commit; evidence
  digest mismatch `config.evidence_mismatch`); read-only `config_check`/
  `explain`/`export`/`gate`/`init` stay capability-only. Policy v2 matching is
  effect-dependent: `allow` requires every path `within` some pattern and
  every system in scope; `deny`/`require_approval` matches any overlapping
  path (either prefix of the other) or any scoped system; absent subjects
  never match restricted dimensions; v1 ignores `config` and stays
  byte-identical. `config_commit` catalog approval metadata becomes
  plan-required binding the bare 64-hex `ProposalDigest` in the unchanged v3
  approval store; CLI adds `nod config commit --approval ID` and `nod approve
  --proposal-digest <hex>` (`conflicts_with = "plan_hash"`); reprove binds
  approval to the fresh computed digest; `config_handover --commit` refuses
  `policy.approval_required` with the commit `--approval` hint; approver
  actors carrying an `agent` identity are refused for `config_*` capabilities
  (reason `agent_not_allowed`); v1 `require_approval` commits become
  satisfiable with a matching approval. Under a policy v2 document one signed
  audit entry (`operation: config`, outcome `committed` or `failed` if an
  approval was consumed but commit failed, capability `config_commit`,
  optional `approval_id`, revision commit id, ≤4 KiB redacted canonical JSON
  detail with `proposal_digest`/`intent_set_digest`/`lock_digest`/
  `loader_digest`/`environment_digest`/`surface`/`systems[≤64]`/`paths[≤64]`/
  `truncated`) is recorded after commit; audit failure adds receipt warning
  `config.audit_unavailable` without rollback; signed audit v5 format and
  approval v3 format unchanged. New config refusal codes
  `config.policy_subject_too_large`, `config.policy_subject_unavailable`,
  `config.evidence_mismatch` map refused/exit 3. Additive schemas
  (`config_commit.input`, `config_commit.output`/`config_handover.output`
  `CommitReceipt.warnings`, protocol `PolicyDocument` policy_update);
  catalog counts (69/67/35 default, 78/69/70/67/38 enabled), MCP, `.nod.toml`,
  NixOS module, NodeConfig and state layout unchanged. Contract: spec §23
  G1–G9 + A1–A6 (trigger recorded as maintainer direction 2027-01-01,
  nixfiles use of Policy v2/approvals unverified; ADR-051 self-approval
  caveat weakens own-operations claim; no new ADR; CFG-5b–5e deferred).
  Proof: domain/application/infrastructure/CLI tests, schema snapshots,
  ignored real-Nix `config_cfg5a_e2e` (propose → commit refused
  `policy.approval_required` → uid:1 approval in private user namespace →
  commit succeeds with config audit entry → approval replay refused `used`;
  3.62 s warm), root contracts and Nix checks recorded in the verification
  matrix.
- **Repo-own option preference, in-scope brings and counterfactual comparison
  (CFG-4d, off by default)**: derives declaration provenance (`declared_in`,
  `declaration_files`, `DeclarationOrigin`) from option declarations; adds the
  approved definition-index/batched-values fallback (`DefinitionIndex` +
  `OptionValues` with bisection, 24-call cap, 8 MiB output bound) after the
  original `OptionSnapshot` measurement exceeded 60 s; `nod config check
  --full --brings` and `nod config propose --brings` report in-scope option
  diffs (index candidates, fetched values, `definition_only`/`source_coupled`,
  attribution direct/intent/repo/external/unknown, `candidates_total`,
  `unclassified`, coverage `explicit_definition_changes`) and in-scope
  derivation root causes; repo-alternative findings (`RepoAlternative` with
  `same_file_declaration`/`repo_definition_only`, candidates, at most one
  `RepoOptionIndex` query + two `OptionValues` calls) appear on by default in
  propose and explain and in `check --full --brings`, never blocking status,
  gate or exit codes; `--compare-alternatives` runs up to two transient
  `set R = value_on_reference` counterfactuals via `rendered_extension` with
  `verified`/`common`/`bypassed`/`extra`; `DeclarationOrigin` provenance is
  additive on `OptionDescriptor` and `AdmissibilityObservation`; F27
  limitations (`brings_definition_bearing_only`,
  `option_diff_not_requested`, `brings_value_only_changes_not_listed`,
  `brings_source_coupling_fetched_only`,
  `alternative_out_of_scope_not_evaluated`) and F13/F28 proof reasons are
  added. No new catalog operation (counts stay 69/78, MCP 70/67, read-only
  38), no schema version/loader/stored state/NodeConfig/NixOS module/
  `.nod.toml` change, no audit record; policy v1 unchanged. Contract: spec §22
  F1–F18 + approved §22.4 F19–F30 (trigger recorded as maintainer direction
  2027-01-01, nixfiles use unverified; no new ADR; "prefer" is reporting
  only). Proof: domain/app/infrastructure tests, schema snapshots, ignored
  real-Nix `config_cfg4d_e2e` (8.25 s warm), F26 measurement accepted on
  `mob-nb-01` (fixture index warm 2.173 s, 486 entries, failed [], 577 MB;
  OptionValues 256 paths 0.673 s; nixfiles scratch `cld-edge-01` warm 3.114 s,
  `mob-nb-01` 3.821 s, failed []). Limits: value-only changes without metadata
  changes and unfetched source coupling are not listed (closure brings
  backstop), default-only options omitted, comparison out-of-scope effects not
  computed. Nix checks on the clean tree (mob-nb-01, Lix 2.95.4): `intent-loader`, `intent-loader-v2`, `intent-existing-repo`, `intent-existing-repo-v2` exit 0 on HEAD `f615911`; `module-eval` exit 0 on `84da04d` (release build 10m49s; HEAD differs only by the CFG-3 test expectation line); root contracts/schema snapshots under private namespace green.
- **Base/runtime update path and boot assessment (DEC-4, ADR-099)**: makes
  the customer-signed NixOS system closure the single update unit for nod,
  nixpkgs, kernel, initrd, systemd, systemd-boot and the device's contracts,
  using the existing pull permit, deployment lock and ADR-098 health/local
  rollback (no separate self-updater, A/B partitions, channel server or
  reflash-only path). Adds off-by-default `nod.bootAssessment` (enabled by
  default for `nod.deviceImage`): upstream systemd-boot boot counting
  (`tries`), `panic=<n>`/`boot.panic_on_fail`, optional
  `watchdog.runtimeSecs`, `rebootAfterBootChange` (default false),
  `/etc/nod/boot-assessment.json` (`nod-boot-assessment/v1`) and assertions
  requiring systemd-boot, GRUB disabled and nixpkgs with
  `boot.loader.systemd-boot.bootCounting`. `nod-boot-check.service` (before
  `boot-complete.target`) waits for required units to stay active with
  unchanged restart counters, blesses via upstream `systemd-bless-boot` on
  success and on failure reboots while tries remain or logs exhausted and
  exits 1; `nod-boot-recover.service` (`OnFailure=` of `nod-daemon`) reboots
  while tries remain or when an exhausted profile entry has a non-bad
  fallback, without looping on a blessed/no-fallback entry.
  `nod.deviceImage` writes `/etc/nod/device-layout.json` and pull activation
  refuses layout changes before activation (`gitops.pull_layout_incompatible`).
  On daemon start the reconciler classifies loader entries/booted/profile
  state: a fallback quarantines the failed closure in the existing
  `private/pull-local-rollback.json` (unchanged schema), appends a bounded
  `boot_fallback` outcome to the new private `private/boot-assessment.json`
  schema v1 (0600, fsync + `.bak`), emits event `boot_fallback`, audit
  `rollback` reason `boot_fallback`, metric `nod_boot_fallback_total`, and
  activates the booted closure with `exec.activate action=boot` to move the
  profile back. Bootspec comparison reports additive pull-status
  `boot_assessment { state, boot_change_pending, last_outcome }`;
  `rebootAfterBootChange` records `awaiting_reboot`, reboots through the
  deployer reboot port and records `boot_verified` or falls back; unreadable
  state fails closed with `gitops.boot_assessment_state_invalid`. Adds the
  binding compatibility promise (coordinator/signer N and N-1 with
  coordinator first, additive protocol changes, rollback-safe state enforced
  by committed 7.2.1 fixtures and `tests/state_compat.rs`, option renames via
  `mkRenamedOptionModule` for >=1 minor, pinned/bootCounting-capable nixpkgs
  assertion, layout v1 in place for life with layout v2 new installs only,
  per-release compatibility record and
  [docs/operations/upgrade-path.md](docs/operations/upgrade-path.md)). No new
  catalog operation, catalog count or `NodeConfig` field. Proof includes
  `boot-check-script`, module-eval fixtures/assertions, domain/application/
  infrastructure tests, `tests/state_compat.rs` and two-VM `vm-base-update`
  (boot counting with `canTouchEfiVariables=false`, first-boot bless, v2
  closure update with `boot_change_pending` and manual reboot, v3 initrd
  panic fallback with quarantine/event/audit/status/profile moved back,
  broken-nod live-switch recovery/fallback and v5 opt-in automatic reboot
  with `boot_verified`). Limits: QEMU `x86_64-linux` proof, injected panic,
  hardware watchdog/firmware quirks/ESP power-loss/broken systemd-boot update
  not proven (M3.2), N-1 binary skew covered by state fixtures rather than
  booting an old nod binary. Exact gate results are recorded in
  [docs/verification-matrix.md](docs/verification-matrix.md).
- **Greenfield intent compiler (CFG-3, off by default)**: adds experimental
  CFG-3 behind `.nod.toml [config_layer] enabled = true`: the built-in
  `device-container` template (`nod init --template device-container`, flake
  `templates.device-container`), canonical pure-Nix `nix/intent-loader/v1.nix`
  with a byte-identical template copy, schema v1 fail-closed intent loading
  over `nod/intents/<id>.json`, and loader options `nod.intents.{enable,
  applied,loaderVersion,system}`; a pure intent domain model (deterministic
  ids, canonical JSON, claims, admissibility, closure attribution, write gate,
  `ProposalDigest`); additive typed surface queries (`LoaderInfo`,
  `Admissibility`, `SystemClosure`) with NixOS base view (`base_view: true`)
  and `highestPrio`; Nix preview renderer; and a Git intent workspace (`flock`
  on `<git-common-dir>/nod-config.lock`, atomic temp/fsync/0644/rename writes,
  exact `git update-index` staging and byte/index restore, symlink, ignored,
  dirty and concurrency refusals). Adds state-changing catalog operation
  `config_propose` (Idempotent, open-world, long-running, scope `None`,
  `mcp_exposed: false`) and CLI `nod config set|add|override|retract|propose`
  (JSON or `--str`, `--on`, `--reason`, `--id`, `--order`, `--dry-run`,
  `--flake`, `--surface`) plus `config_check --full` (levels 0–4:
  snapshot-path schema/loader level 1, three-way I3 attribution, level 4
  toplevel/assertions/warnings with `closure_timeout_secs = 300`), full
  `config.*` error mapping and policy v1 fail-closed/feature checks before any
  write (no audit record, no commit; dry-run/gate-fail restores exactly).
  With the gate off all configuration commands return
  `config.feature_disabled` (exit 2) and counts stay 69 catalog/67 MCP/35
  read-only; with it on: 72 catalog/69 MCP/37 read-only, with `config_propose`
  CLI/catalog only. New/extended schema snapshots:
  `config_propose.{input,output}.json`, `config_check.{input,output}.json`,
  `config_explain.output.json` and additive `capabilities_list.output.json`.
  Proof includes pure loader `checks.intent-loader`, domain/application/
  infrastructure tests (including real-Git and ignored real-Nix fixtures for
  levels 0–4), CLI/MCP/schema contracts, CLI/application refusal and policy
  tests, and the offline `vm-config-intents` NixOS VM check (intent-built
  toplevel `drvPath` equals hand equivalent; container serves intent env,
  bound port, persistent volume and required health unit; no nod package in
  closure; 21.64 s test script under a 180 s budget). No NodeConfig option or
  `.nod.toml` key added; literal values land in the world-readable Nix store
  (secrets use runtime path fields and are refused in literals). Generated
  forms/UI, existing-repository overlays and selectors are deferred
  (CFG-4/CFG-5).
- **Existing-repository intent compiler slice (CFG-4a, off by default)**: adds
  the bounded CFG-4a slice behind the same `.nod.toml [config_layer]
  enabled = true` gate, with layout v1 and canonical loader v1 bytes/digest
  unchanged (spec §19 B1–B23; no new ADR; B12 frozen-module deviation recorded
  in ADR-095 status). `config_init` scaffolds only `nod/loader.nix` and
  `nod/intents/.gitkeep` (A13 write model) or verifies read-only anchor
  coverage/inert proof; evaluation-derived coverage (`anchored`/`missing`/
  `system_mismatch`/`loader_modified`/`unevaluated`, repo
  `unanchored`/`partial`/`complete`) is required before every non-init write;
  anchor guidance is returned, never inserted. `config_propose` adds coverage,
  clean-tree committability, evidence records (`<git-common-dir>/
  nod-config/evidence/`, 0700/0600, newest 64) and `undo: {commit}` with
  conflict/unsupported refusals. `config_commit` commits through local Git
  compare-and-set (`git commit-tree`, optional `-S` when `commit.gpgSign`,
  identity from Git config, no hooks/remote), optional branch creation
  (`nod/<12 hex digest>` default, create-only), exact touched-path restore,
  crash recovery and `--reprove` (`check --full` + write gate). `nod config
  undo` inverts a single-parent intent-only commit; `config_freeze` writes the
  frozen standalone module and deletes intent files only when every discovered
  system's drvPath/assertions match; `config_export` renders the same bytes
  read-only/redacted (`--out` refuses `nod/` and existing files without
  `--force`); `--commit [--branch]` shortcut runs propose then commit with two
  policy authorizations. New catalog operations (group Config, feature
  `config_layer`): `config_init`/`config_commit`/`config_freeze` (StateChanging,
  MCP no) and `config_export` (ReadOnly, MCP yes). Counts: default surface
  unchanged 69 catalog/67 MCP/35 read-only; gate enabled 76 catalog/70 MCP/38
  read-only. New schema snapshots `config_{init,commit,freeze,export}.
  {input,output}.json`, extended `config_propose.{input,output}.json` and
  `capabilities_list.output.json`. New `config.*` errors and proof reasons per
  spec §19 B20/B21; policy v1 empty-host authorization before any write, no nod
  audit record (Git trailers are the trail). Proof includes domain unit tests,
  application fake-service coverage/evidence/commit/undo/freeze/export/refusal
  tests, real-Git adapter tests (commit/CAS/signing gpg stub/restore/`-z`
  diff-tree/evidence permissions), pure Nix `checks.intent-existing-repo`,
  ignored real-Nix end-to-end (15.59 s warm: init → anchor edit → verify →
  refusals → propose → commit → hand drvPath equality with nod absent from
  PATH → undo+commit → freeze/export equality → unchanged `flake.lock`), CLI/
  MCP/schema contracts; evaluated `intent-loader` and `module-eval` checks.
  Limits: source-coupled repositories cannot freeze via nod in 4a (4/9 CFG-1
  evidence repos); `--verify` warning does not attribute source coupling;
  no apply gate/push/PR/forge; no audit record; crash mid-write leaves staged
  drafts; optional nixfiles 5-host timing not measured; CFG-4b (schema/loader
  v2), CFG-4c (hand boundary/rollout) and CFG-4d (repo-own preference/in-scope
  diff) remain parked/on trigger.
- **Intent schema v2, loader v2 and existing-repository changes (CFG-4b, off
  by default)**: adds one loader bump carrying `exclude-module` by `repo_path`
  or `modules_path` (module-graph proof, `exclusion_ineffective`/I2,
  removed modules/options fallout and `--confirm-fallout`), snapshot
  `override` with `freeze{base_digest,removed?}` acknowledgment and typed
  `remove` (`--freeze`, missing element refusal, drift), stored
  `all`/`tag`/`role` selectors resolved from fleet inventory (`.nod.toml`
  cascade) into `scope.systems`, circular-label refusal, `refresh` and
  `check --full` selector/snapshot drift, and the `package` value kind
  resolved from the system's own `pkgs` (`--package`, admission/level-2
  drvPath proof, frozen/preview `pkgs."seg"` rendering). v1 intents and loader
  v1 stay byte-identical; schema v2 is written only when a v2 feature is used;
  loader v2 accepts schema 1 and schema 2 with the same `nod.intents.*`
  options and static dispatch; the base view uses reserved `specialArgs`
  `nodIntentsBaseView` plus `enable=false`. `config_init --upgrade` writes
  only `nod/loader.nix` v2 bytes after P/Q drvPath/assertion equivalence
  (fresh init writes v2; plain init on v1 reports `no_change` with
  `loader_upgrade_available`); a v1 loader refuses v2-producing proposals
  before locking with `config.loader_upgrade_required`. New commands
  `nod config exclude-module`, `remove`, `refresh` and selector/freeze/package
  flags reuse the existing catalog operations without changing ids or counts
  (69/67/35 default, 76/70/38 enabled); policy v1 unchanged; no
  NodeConfig/NixOS module/`.nod.toml` changes. Contract: spec §20 C1–C24 (no
  ADR-100); ADR-095/ADR-063 status notes record v1/v2 coexistence and the
  selector/base-view refinements. Proof: domain/application/infrastructure/CLI
  tests, schema snapshots, pure Nix `intent-loader-v2`/`intent-existing-repo-v2`,
  ignored real-Nix v2 e2e, re-run `intent-loader`/`intent-existing-repo`/
  `vm-config-intents`, and `module-eval.drvPath` evaluation. Limits:
  upgrade refuses source-coupled repos, exclusion needs `evalModules.graph`,
  lazy-trees path-key identity is untested, package-list override/remove and
  module-key exclusion are deferred, selectors need `refresh` after label
  changes.
- **Hand boundary, derivation attribution and apply gate (CFG-4c, off by
  default)**: adds `config_gate` (StateChanging, MCP no) with committed
  head/base snapshots, levels 0–4, four-evaluation I3 (`B/C/V_B/V_C`),
  drift acceptance, deterministic `gate_digest` records under
  `<git-common-dir>/nod-config/gates/` (0700/0600, atomic, newest 64), and
  plan-hash-bound apply gate via `[config_layer] apply_gate = "off"|"required"`
  (optional `GitOpsPlan.config_gate`, omitted when off so existing plan hashes
  stay byte-identical; sync reconciler refuses
  `config.apply_gate_path_unsupported`). Adds local-store ATerm derivation
  graph reader and pure diff attribution (bounds 50k/8 MiB/64 roots/16 paths
  depth 64, redacted root causes/dependency paths, never env values),
  source-coupling-aware check/freeze/upgrade gates (`SourceCouplingOnly`
  accepted; `HandChange`/`UnintendedEffect`), `config_propose` adopt claim
  with `adopt_equivalent` gate, verified unified patch path (`git apply
  --check --index` with a 0600 common-dir temp file and byte/index-exact
  restore), `config_handover` release/detach ownership gates with
  `origin_unavailable`/unclaimed-system/refusal snippet handling, evidence
  `patch_digest` plus `Nod-Operation`/`Nod-Patch-Digest` trailers and undo
  refusal for patch commits, and `config_export --intent` filtering. New
  catalog operations `config_gate` and `config_handover` raise enabled counts
  from 76 to 78 (default 69; MCP stays 70/67; read-only 38). Contract: spec
  §21 E1–E30 (trigger recorded as maintainer direction 2027-01-01; nixfiles
  use unverified; no new ADR; ADR-076/095 notes updated). Proof: domain/
  application/infrastructure tests, ignored real-Nix CFG-4c e2e (16.63 s
  warm), existing CFG-4a/4b e2e, root CLI/MCP/contract tests and schema
  snapshots; Nix checks `intent-existing-repo-v2`, `intent-loader-v2` and
  `module-eval` passed on clean commit `846ea73` (online substituters after
  the offline attempt missed bootstrap outputs). Limits: no real
  deploy-refusal VM, package adopt unsupported, policy v1 cannot distinguish
  release from detach.
- **Customer-held deployment authority (ADR-091 core implementation,
  unreleased)**: adds opt-in `authority.kind = "customer_held"` separating
  coordinator scheduling from customer authorization. Strict node config and
  NixOS module options (`coordinator_node_id`, 2..=16 distinct
  `authorization_keys`, `max_validity_days` 1..=365 default 30,
  `gitops.pull.local_rollback` default true, coordinator-only
  `gitops.release_authorizations_dir`, discovery null handling) reject
  overlaps, non-pull targets, coordinator scopes, integrations, builders,
  remote store serving, rollback actions and policy trust anchors. Domain
  `ReleaseAuthorization`/`BuilderReleaseStatement` v1 canonical documents,
  golden signing vectors, BLAKE3 digests, strict two-stage parse/validation,
  release ordering/replay/downgrade/conflict rules and `authorization.*`
  errors are exposed through the optional `release-authorization-v1` feature
  and optional `GitOpsPermit.release_authorization` (omitted when absent so
  existing `gitops-permit-v2` bytes/signatures are unchanged; mixed-version
  permits fail before side effects). Targets verify permits and authorizations
  in order, persist private `private/release-authorizations.json` schema v1
  (0600, fsync atomic, `.bak` never auto-downgrades) before the stripped
  schema-v2 permit queue, re-attach/recheck queued permits before activation,
  and prune stale entries. The delivery/scheduling coordinator is admitted
  only as a non-anchor delivery peer (read-only requests need explicit policy;
  enrollment and all other paths refused), policy/trust/revocation updates
  accept only configured authorization-key signatures, desired state/leases
  record without activation, and an exhaustive closed-path gate runs before
  policy/limited/main message handling (build leases/messages, store serving,
  rotation/enrollment/config/heartbeat/unknown messages and every non-read-only
  capability refused with `authorization.remote_path_closed` or protocol
  error; read-only capabilities remain policy-gated). No rollback permit is
  accepted or sent to a customer-held target; a failing `Degraded` activation
  rolls back locally without coordinator contact. Coordinator rollouts select
  and attach a matching authorization document from the bounded directory and
  read the target-local rollback result instead of sending a rollback permit.
  Adds read-only catalog/MCP operations `release_authorization_status` and
  `release_authorization_verify` (default surface 69 catalog operations / 67
  MCP tools / 35 read-only; 71/69/37 with `[config_layer]`), local CLI-only
  `nod authority status|verify|keygen|sign|statement-sign` (private keys 0600,
  never printed/logged/persisted; trusted-builder statement pinning and
  confirmation; primary + offline backup key set); schema snapshots; events
  `release_authorization_accepted`/`release_authorization_rejected`, audit
  `authorization` and metrics `nod_release_authorizations_total{result}` /
  `nod_release_authorization_highest_release`. Proof includes domain/application/
  infrastructure/config/CLI tests, schema snapshots and the two-VM
  `vm-authority` check covering a compromised coordinator (unsigned/missing,
  wrong digest/target/action/signer, rollback, closed capabilities, build
  lease, unauthorized policy/trust/revocation, unknown message refused with no
  activation), an authorized release, offline local rollback while the
  control link is down, release ordering/replay/conflict/duplicate and
  private-key scans; exact gate results are recorded in the verification
  matrix. Existing modes/config/state/rollback behavior are unchanged; no new
  signing GUI, hosted UI/provisioning or operated trusted-builder path
  (DEC-3 was later resolved 2027-01-02 by ADR-100 without changing this
  contract); no version bump (unreleased).
- **Device health, automatic local rollback, readable errors and offline
  catch-up (M2.4, ADR-098)**: adds `/etc/nod/health.json` (`nod-health/v1`,
  health checks values plus profile `origins`) for daemon + pull-enabled hosts
  and loads it from the activation closure (missing file keeps default checks).
  `nod.deviceProfile.containers.<name>.health.{enable,http,tcpPort,startupSecs,
  startTimeoutSecs}` maps Podman units to `healthChecks.systemd.requiredUnits`,
  HTTP/TCP readiness probes (`health.http`/`health.tcpPort` require a published
  TCP port or `network = "host"`, refused with `"none"`), `settleSecs`
  (mkDefault max enabled `startupSecs`) and finite `TimeoutStartSec` at
  `mkOverride 90`; `health.http.path`/`expectedStatus` and `nod.healthChecks`
  `settleSecs`/`origins` are strict-mirrored in `HealthContract` and
  `DeviceProfileConfig`. The local deployer samples every 2 s during the settle
  window, fails early on a failed required unit or restart-counter rise,
  compares touched-unit counters against a post-switch sample and judges the
  final readiness sample; the pull worker uses the activation verdict instead
  of a second health call. `gitops.pull.local_rollback` (Nix default derived
  from `deviceProfile.enable`; runtime default false) captures the running
  closure and automatically restores it once under the deployment lock
  (`switch`, or `test` for `test`) after a `Degraded` activation performed in
  this execution, judged with the same settle window; triggers only that
  verdict, records structured `LocalRollbackOutcome`/`HealthFinding` in pull
  status, emits event `pull_local_rollback`, audit `rollback`, metrics
  `nod_pull_local_rollbacks_total{outcome}`/`nod_pull_health_verdicts_total{verdict}`
  without host/closure labels, stores durable stages
  `activating→observing→rolling_back→done` in
  `private/pull-local-rollback.json` (schema 1, 0600, fsynced atomic) while
  `pull-permits.json` stays v2, bounds outcomes 64/quarantine 16, refuses
  quarantined closures with `gitops.pull_closure_quarantined`, handles
  `no_previous_closure`, `rollback_unhealthy`, crash resume per stage and an
  already-running rollback permit no-op; `gitops.local_rollback_state_invalid`
  fails closed. Pure `nod_domain::nix_diagnostics::classify` extracts setting
  paths from `Failed assertions:` and upstream option errors; `ErrorBody` gains
  `setting` and `raw_detail` (last 16 KiB) and human CLI output prints the
  setting plus a `--json` raw-detail pointer. Module-eval proves health
  options/origins/health.json/negative fixtures; `vm-device-health-rollback`
  proves P1 healthy v1b, P2 crash-loop local rollback and findings/events/
  audit/status with volume data kept, P3 quarantine refusal, P4 HTTP-500
  readiness finding and rollback, and P5 offline v4/v5 (reconnect activates
  only head v5, Healthy, no non-loopback listener). Limits: `x86_64-linux`
  QEMU only, no Podman native `--health-cmd`/container logs, rollback does not
  restore application data, boot/kernel failures and boot counting remain
  M3+/DEC-4, physical hardware M3.2, hosted UI/config generation M3.1, and
  broken-build nod-binary replacement is covered by crash-resume unit tests
  rather than the VM.
- **Device profile NixOS module (M2.3, ADR-097)**: adds the off-by-default,
  pure NixOS `nod.deviceProfile` module (`modules/nixos/device-profile.nix`,
  imported by `modules/nixos/default.nix`) mapping one fully qualified image
  plus environment/ports/volumes/restart/limits to upstream
  `virtualisation.oci-containers` and `podman-<name>.service` without nod
  tools. Pulled images require `image.digest = "sha256:<64 hex>"` (assertion
  hint uses `skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>`) and
  render `name@sha256:<digest>` with `pull = "missing"` (never `tag@digest`);
  opt-in archive mode (`image.archive`, `image.tag` required) loads an
  in-store OCI/docker archive via `imageFile` with `pull = "never"` and
  `name:tag`; exactly one of digest/archive. Optional `registryAuth`
  (`registry` defaults to the image registry, `username`, runtime-string
  `passwordFile`) maps to upstream `login.*` only for pulled images and never
  enters the store/evaluation/logs; path literals are rejected as type errors
  and `/nix/store` paths are refused. Non-secret `environment` and runtime
  `environmentFiles` apply to every container. `containers.<name>` supports
  `command`, `entrypoint`, IPv4/loopback-default bridge-only `ports` (no
  firewall edits; unique address/host/protocol), named `volumes` under
  `stateDir` (default `/var/lib/nod-profile`, tmpfiles 0755 root dirs and 0750
  volume dirs owned by `user` or root; unique absolute paths), numeric `user`,
  `network` bridge/host/none, `restart` always/on-failure/never (`Restart=` at
  `mkOverride 90`; retries never give up with `RestartSec=2s`,
  `RestartSteps=6`, `RestartMaxDelaySec=60s`, `StartLimitIntervalSec=0`;
  `never` disables backoff) and `resources.memoryMiB` (`--memory=<n>m`).
  Assertions name each setting with hints; disabled hosts emit no settings and
  keep the module-disabled toplevel drv path (containers set while disabled
  fail). `NodConfig` gains a strict camelCase `DeviceProfileConfig` mirror
  shared with `tests/fixtures/device-profile.nod.json` (unknown fields/bad
  enums rejected, missing-field defaults). Proof: Rust config tests, expanded
  `module-eval` fixtures/assertions (exact rendered fields, archive mode,
  shared fixture equality, negative fixture per assertion, `builtins.tryEval`
  refusal of a `./pw` passwordFile path literal) and new offline two-VM
  `vm-device-profile` check (CNCF distribution registry with test CA
  TLS/runtime htpasswd and deterministic no-IFD OCI fixtures pushed via the
  registry API; device firewall on, ~1.5 GiB RAM, no nod daemon): boot without
  secrets fails login and retries without staying failed; runtime secrets
  start pinned v1 (uid 1000, 64 MiB memory limit, 1000:1000 volume files);
  another node reaches 0.0.0.0:8081 but not loopback 8080; `podman kill`
  restarts with persistent counter; moving tag v1 to v2 and removing the
  local image still pulls v1 by digest; v2 specialization updates while
  keeping data; registry stopped + switch back to booted v1 starts offline;
  archive specialization loads the store archive offline; random secrets are
  absent from journal/`systemctl show`/`/etc`, `/run/containers/0/auth.json`
  is root-only 0600 and the nod package is not in the closure (all phases
  passed in 190.61 s test-script time); isolated full workspace tests 1976
  passed/0 failed/15 ignored (87 sections), schema snapshots unchanged. No
  CLI, catalog, MCP, daemon, protocol or schema changes; `DEC-3` does not gate
  M2.3. Limits: `x86_64-linux` proof, rootful Podman only (no Docker/
  rootless/compose), no IPv6 bind addresses, arbitrary host paths/devices/
  privileges or image pruning, no nod-delivered credentials, no container
  health/rollback/readable errors/offline catch-up (M2.4), no configuration/
  profile generation or forms (CFG-3/M3.1; enrollment `profile` references
  remain opaque), no bit-for-bit reproducibility claim.
- **Remote device enrollment end to end (M2.2, ADR-092, DEC-6 screenless)**:
  adds the signed schema-v1 token/request/response model with domain
  separation, display code/label rules, registry state machine and limits;
  the coordinator `EnrollmentService` with in-memory per-node rate windows,
  bounded nonce guard, durable `private/enrollment-registry.json` store
  (flock, temp+fsync+rename, fail-closed corrupt/binding checks), audit
  `identity` transitions, secret-free events and persisted/metric metrics;
  seven catalog operations (default surface 67 operations / 65 MCP tools / 33
  read-only; 69/67/35 with `[config_layer]`), `nod coordinator enrollment
  status|token issue|list|revoke|device list|accept|reject` CLI, policy/
  approval enforcement, one-time credential return with exclusive 0600
  `--token-out` (`data.token = null`/`data.token_out`), `enrollment_token_issue`
  excluded from MCP and schema snapshots
  (`enrollment_*.json`, `protocol/enrollment_token.schema.json`, updated
  protocol/node-config/daemon metrics snapshots). The optional
  `remote-enrollment-v1` protocol feature carries boxed v1 payloads, admits
  active registry devices/anchors to full sessions, unknown/pending/rejected/
  expired keys to one-exchange limited sessions (any other message or missing
  feature refused `capability.version_mismatch`/`enrollment.session_limited`),
  refuses revoked keys at handshake, and (with the daemon handler/cleanup
  task/metrics) keeps full-session enrollment retry-only. Device mode
  (`[enrollment] remote = true`) validates sanitized token files (regular
  file, no symlink, <=16 KiB, category-only `io`/`json`/`schema` errors) and
  runs the background worker with frozen pending flow/display code reuse
  (10 s generation floor), 30 s pending poll cap, retryable/terminal backoff,
  `nod-enroll:` console/journal/status output (0644 secret-free status file),
  `enrollment_local_state` events, active identity-state persistence and
  re-enrollment acceptance/old-key revocation; token credentials/signatures/
  nonces never enter logs, audit, events, metrics, errors or list/status
  outputs. NixOS module options/assertions mirror `node.enrollment.*` and
  `node.coordinator.enrollment.*`; docs/agent guide/help/configuration
  reference/backup-restore runbook and roadmap M2.2 updated. Proof: domain/
  infrastructure/application/CLI/worker tests, loopback Iroh e2e, schema
  snapshots, module-eval, and the new two-VM relay-only `vm-enrollment` check
  (P0 legacy local token path, P1 immediate single-device activation with no
  token in journal, P2 batch pending code/label match and accept within 30 s,
  P3 single-token replay `token_exhausted`, P4 unknown-key heartbeat
  `session_limited` with unchanged registry bytes, P5 re-enrollment acceptance
  revokes old key and old handshake refused, P6 capability call refused by
  default-deny policy). Limits: dashboard/pairing UI lives in the separate
  service repository; configuration/profile assignment generation/resolution is
  CFG-3/M3.1 (the M2.3 profile module supplies host-side `nod.deviceProfile`
  options only; enrollment `profile` references stay opaque); hardware
  attestation and qcow2 seed delivery remain out of scope. The installer
  accepts an operator-delivered seed token at `/nod-seed/enrollment.token` on
  the medium ESP (using an existing ESP mount such as `/boot` or a temporary
  read-only mount; `schema_version = 1`, `kind = batch`, coordinator pin equal
  to the image enrollment pin, unexpired, else `seed-invalid` before writes),
  keeps the medium seed, and copies it after guard verification and before the
  installed marker rename to `/var/lib/nod/private/enrollment.token` (0600
  owner `nod`, parsing the target `nod` uid/gid); a pure `--validate-seed`
  check and seeded `vm-image-install` P1 prove it, with qcow2 seed delivery
  unsupported.
- **Self-installing device image (M2.1, ADR-096, layout v1)**: adds the
  off-by-default `nod.deviceImage` NixOS module
  (`modules/nixos/device-image.nix`, installer system in
  `modules/nixos/device-image/installer.nix`, shellcheck-clean
  `modules/nixos/device-image/nod-image-install.sh`). On `x86_64-linux` UEFI
  hosts it owns `system.build.raw` and `system.build.qcow` (single raw build
  source), producing `<baseName>.img`/`.qcow2` plus `nod-image.json` schema
  `nod-image/v1` and `SHA256SUMS`; output directories contain public trust
  material only (no private keys, SSH host keys, machine-id or reusable
  tokens). Options cover `baseName`, target selection/unattended/overwrite
  policy/after-install action/minimum disk size, and ESP/root labels and size;
  enabled payload hosts get by-label ext4/vfat mounts and systemd-boot with
  assertions (layout ownership, label uniqueness, no pinned node id, no secret
  paths in `/nix/store`, overwrite allow requires unattended). The minimal
  installer runs offline `nixos-install` from `/dev/disk/by-label/nod-installer`
  and reports
  `nod-install: result=<installed|already-installed|refused|failed> reason=<code> stage=<stage>`;
  installed-same never writes and powers off, busy refuses, non-empty requires
  `overwrite = "allow"`, interactive confirmation requires `erase <disk>` on
  tty1, and a failed install leaves `installing.json` for partial-same retry.
  `NodConfig` gains a strict camelCase plain-data `DeviceImageConfig` mirror;
  `nod iso` attaches a hint (`set nod.deviceImage.enable = true or provide your
  own image module`) when a `raw-efi`/`qcow2` build fails on a host without
  `deviceImage.enable`, without refusing before the build or changing `iso`.
  Proof: pure `device-image-plan` check, module-eval fixtures/assertions, Rust
  config/hint tests, and `tests/nixos/vm-image-install.nix` (raw P1, first/
  second target boot P2a/P2b, manifest/checksum/image scan, qcow2
  already-installed overlay P3, non-empty refusal P4, ambiguous target P5).
  Limits: no Disko, ARM/SD, ISO replacement, rollback/recovery or bit-for-bit
  reproducibility claim; enrollment is M2.2 (phase 3b). No schema snapshot
  change (NodConfig/NodeConfig DTO snapshots unchanged).

- **CFG-2 read-only configuration check/explain (off by default)**: adds the
  experimental `nod config check` and `nod config explain` subcommands and
  read-only catalog/MCP operations `config_check`/`config_explain` (group
  `config`, feature `config_layer`), gated strictly by `.nod.toml
  [config_layer] enabled = true` (default false; optional relative
  `intents_dir`, default `nod/intents`; unknown keys rejected). Paired
  base-revision/candidate working-tree evaluation on the NixOS flake surface
  (`--flake`, `--base`, `--on`, `--path`, `--surface`, `--raw`) with pure
  read-only evaluation (`--no-update-lock-file`, `--no-write-lock-file`, no
  IFD/impure, no lock writes/build/activation/daemon/state/audit), bounded
  timeouts/concurrency/raw detail, fail-closed redaction, exact option and
  `ValuePath` explanation with definitions/origins/priorities/reach, derived
  states (`effective_sole`/`effective_merged`/`effective_default`/
  `already_set`/`overrules_hand`/`shadowed`/`conflicting`/`invalid`/
  `unprovable`), proof levels 0/1/2 with explicit-scope I2 only and deferred
  I3/level 4, policy v1 allow/deny (`require_approval` fails closed, no
  approval/audit writes), feature-filtered catalog/MCP exposure (default
  counts remain 60 catalog operations/59 MCP tools/30 read-only; enabled adds
  two ops/tools: 62/61/32) and four committed schema snapshots
  (`config_check`/`config_explain` inputs/outputs; additive `config` group and
  operation ids in `capabilities_list.output.json`). `nod config` bare,
  `nod check`, existing 60-operation schemas, `NodeConfig`, the NixOS module
  and `EvaluatorPort::eval_expr` are unchanged. Residuals: NixOS adapter
  `base_view: false` (effective nod definitions unprovable
  `hand_under_override_unverified` until CFG-4), no per-definition priority
  metadata from Nix options, minimal level-1 `id`/`scope.systems` scan,
  no-path inventory bounded by the operation budget, and opaque evaluator
  errors mapped without text parsing. Documented in the spec §17 status note,
  roadmap CFG-2 resolution and verification matrix.

- **`nod iso --format` image building**: `LocalIsoBuilder` now honours the
  requested format instead of always building `isoImage`: strict lowercase
  `iso` builds `config.system.build.isoImage`, `raw-efi` builds
  `config.system.build.raw` and `qcow2` builds `config.system.build.qcow`
  (the `nixos-generators` attribute mapping). Unsupported `--format` values
  are rejected before Nix evaluation or build with a typed configuration
  error listing the supported formats (`iso`, `raw-efi`, `qcow2`), rather
  than reported as a generic build failure. CLI help and the day-0 spec
  document the mapping; unit and CLI tests cover each format mapping and the
  typed refusal. No configuration schema or machine-contract change.

### Compatibility promise (release N, DEC-4/ADR-099)

This unreleased release is prepared under the binding compatibility promise:

- **Skew:** devices are supported with coordinator and signer at release N and
  N-1; upgrade the coordinator first. Protocol additions are feature-gated;
  `NODE_PROTOCOL_VERSION` changes only on a major release with an overlap
  release that speaks both versions.
- **State:** release N never writes state N-1 cannot read. Existing
  `private/*.json` schemas did not gain fields or enum values; boot assessment
  adds a new `private/boot-assessment.json` schema v1 and reuses the existing
  quarantine field. Schema bumps take two releases; downgrade only one release
  at a time and fail closed on unreadable state. Committed 7.2.1 fixtures in
  `tests/fixtures/state-7.2.1/` are checked by `cargo test --test state_compat`.
- **Options:** NixOS option renames use `mkRenamedOptionModule` for at least
  one minor release.
- **nixpkgs:** supported trees provide
  `boot.loader.systemd-boot.bootCounting` and systemd-boot `preferred`
  (systemd-boot >= 260); the module asserts this at evaluation.
- **Layout:** layout v1 remains updateable in place for its lifetime; a
  closure changing layout version or ESP/root labels is refused with
  `gitops.pull_layout_incompatible`; layout v2 is for new installs only.
- **Image lifecycle and limits:** the image is a day-0 installer only;
  in-place updates and catch-up are normal, reflashing (which wipes state and
  identity) is last-resort recovery. Residual risks (broken systemd-boot
  update, ESP vfat power loss, all generations bad, hangs without a watchdog)
  are documented in [docs/operations/upgrade-path.md](docs/operations/upgrade-path.md).

## 7.2.1 — 2026-12-30

Patch release correcting the Iroh connection cache and adding real-Iroh
regression coverage for standalone range tickets; no configuration schema
change and the machine surface is unchanged (60 catalog operations, 59 MCP
tools, 30 read-only tools, 18 streaming operations).

- **Iroh connection cache keyed by canonical dial target**: live outbound
  connections are cached by node identity plus the canonical sorted/deduplicated
  address set, so a daemon fixed endpoint and a standalone serving runtime's
  range endpoint sharing one node identity keep separate connections routed to
  the right endpoint; identical tickets still reuse. Accepted inbound
  connections use a separate identity-only cache slot, count for
  `has_live_connection`/`evict_connection`/`active_connections`, and are not
  eligible for outbound ticket reuse.
- **Relay-safe direct-only bounded auxiliary endpoints**: when the primary
  serving endpoint cannot safely route a second direct target for the same
  identity, a lazy outbound-only endpoint is bound with relay mode disabled,
  no discovery, no accept loop, no mounted protocol handlers and no relay
  watcher, using the node identity only for explicit direct ticket addresses
  (max 32 live endpoints; last-lease close, targeted/all-target eviction and
  transport close cleanup; fresh endpoint after eviction). Conflicting
  relay-only targets return typed `Unavailable` requiring a direct address, or
  use the primary endpoint as a single-endpoint fallback when the identity is
  already relay-only; a `relay_only` transport rejects conflicting direct
  targets typed. The primary endpoint remains the only relay-registered
  endpoint. Documented limitation: two serving endpoints with one node
  identity cannot both be active on the same relay (Iroh keeps one active
  relay endpoint per identity).
- **Configured-relay tickets and mixed relay+direct routing**: in `configured`
  relay mode endpoint tickets advertise the configured relay URLs immediately,
  before the home relay connection is online, so source tickets captured at
  standalone runtime startup remain relay-reachable; an already committed
  primary route for an exact canonical target is not reclassified by extra
  learned paths, and a relay-capable mixed relay+direct ticket dialed after an
  inbound connection stays on the primary endpoint instead of a direct-only
  auxiliary endpoint. Regression coverage includes a transport unit test for
  inbound-then-outbound mixed tickets and a `iroh_transport` test for
  configured-relay ticket contents before online; relay-only `vm-fleet` passes
  again.
- **Target-specific liveness and eviction**: `has_live_connection_to` and
  `evict_connection_to` key reused-handshake retry and eviction decisions in
  the node-protocol and store-path clients by the exact dial target, leaving
  unrelated targets and accepted inbound connections live; identity-wide
  `has_live_connection`/`evict_connection` semantics remain.
- **GitOps pull-permit range-ticket e2e test**: real-Iroh end-to-end coverage
  for a signed pull permit whose `store_sources` carry the actual standalone
  range ticket through `ExecutionRouter` source preparation, permit issue and
  send, target `NodeProtocolServer`/`PullPermitRuntime`/`PullPermitWorker`
  execution, real `store.pull` over the range endpoint and local/self
  earlier-wave source exclusion, using a recording deployer (not the full
  `SyncReconciler` loop).
- **Documentation**: ADR-095 Proposed (intent-compiled configuration overlays;
  supersedes ADR-094's in-place writing model while retaining check/evidence
  direction), the living `docs/architecture/implementation-roadmap.md`,
  product plan P4/P4a and spec notes, overview/README documentation index
  fixes, and disposition of older Proposed ADRs 029/030/031 recorded as parked
  document hygiene.
- **Verification**: results for the exact 7.2.1 release commit, the 15 flake
  checks and the nixfiles rollout are recorded in
  `docs/verification-matrix.md` (updated after rollout).

## 7.2.0 — 2026-12-30

Feature release adding an optional bounded standalone serving port range with
in-band endpoint tickets
([ADR-093](docs/adr/093-standalone-serving-endpoint-port-range-and-in-band-ticket-addressing.md)),
plus graceful shutdown of the lazy one-shot CLI Iroh client endpoint (no
`Endpoint dropped without calling Endpoint::close` stderr message; no
configuration schema change outside the additive optional range field, and
the machine surface is unchanged).

- **CLI lazy-endpoint graceful close**: one-shot CLI commands using the lazy
  outbound client Iroh endpoint now explicitly close it through
  `Endpoint::close` before exit, draining Iroh connections and actors instead
  of emitting the ungraceful-drop error on stderr. Shared daemon and CLI
  serving-runtime endpoints remain owned and closed by their runtimes.
- **Standalone serving endpoint port range (ADR-093)**: new optional
  `transport.iroh.standalone_port_range` (TOML `{ start, end }`; NixOS
  `standalonePortRange`, camelCase JSON) lets short-lived one-shot CLI serving
  endpoints bind the first free UDP port in a bounded inclusive range (max 16
  ports, `start >= 1`, `end <= 65535`, `start <= end`, disjoint from a
  non-zero `port`). `IrohPortPolicy` distinguishes `Fixed` daemon endpoints
  (never fall back), `Ephemeral` lazy outbound clients, and
  `FirstFreeInRange` standalone serving runtimes (one shared
  `bind_standalone_serving_transport` helper used by artifact, store-path,
  node-protocol and cache standalone runtimes). The actual bound port is
  authoritative and propagated in-band through local/source tickets,
  `StoreClosureRef` and pull-permit sources; exhaustion returns typed
  `StandalonePortsExhausted { bind_address, range, tried }`. Default unset
  preserves the previous fixed-port behavior (typed `AddressInUse`, no silent
  fallback). Open the bounded range only over the trusted mesh to fleet peers
  (for example UDP 4101–4109 beside daemon port 4100).
- **Compatibility note**: `NodeConfig` and the Nix/TOML boundaries are strict
  and reject unknown fields, so older coordinators cannot parse a flake/module
  configuration that emits `standalonePortRange`/`standalone_port_range`.
  Upgrade the coordinator and host binaries before enabling the field in
  nixfiles or module config.
- **Standalone serving port range implementation details (ADR-093)**: new
  optional `transport.iroh.standalone_port_range` (TOML `{ start, end }`; NixOS
  `standalonePortRange`) lets short-lived one-shot CLI serving endpoints
  (artifact/store-path runtime, `nod store`, `nod cache serve`, build/artifact
  transfer) bind the first free UDP port in a bounded inclusive range
  (at most 16 ports, `start >= 1`, `end <= 65535`, no overlap with a non-zero
  `port`) instead of colliding with a running `nod-daemon`'s stable fixed
  port. The daemon always keeps the configured stable port and never falls
  back; outbound-only lazy clients keep their ephemeral port. A standalone
  runtime's actual bound endpoint ticket is authoritative and propagated
  in-band through artifact/store local tickets, source tickets and pull-permit
  sources; the endpoint uses the same identity/ALPN/trust/grant/auth model and
  only the bounded range UDP ports need to be opened to fleet peers over the
  mesh (open them only over the trusted mesh; e.g. 4101–4109 for a 4100
  daemon port). Binding retries only on address-in-use (non-conflict errors
  fail fast), binds dual-stack families atomically per candidate, leaves no
  socket/task leaks, and returns typed `StandalonePortsExhausted` with bind
  address, range and tried ports when every candidate is occupied. All
  standalone serving paths share one endpoint/helper per runtime with union
  ALPNs; default config omits the field and preserves the previous fixed-port
  behavior (typed actionable `AddressInUse`, no fallback). Because
  `NodeConfig` and the Nix/TOML boundaries are strict, upgrade coordinator and
  host binaries before enabling the new field in flake/module config. Schema
  snapshot updated for the additive field; earlier-wave local-node store
  sources no longer let configured `peerEndpoint` shadow the actual runtime
  ticket.
- **One-shot CLI Iroh client graceful shutdown**: one-shot CLI commands that
  open the lazily bound outbound client Iroh endpoint now close it explicitly
  through `Endpoint::close` before process exit, draining iroh connections and
  actors instead of dropping the endpoint and emitting iroh's
  `Endpoint dropped without calling Endpoint::close. Aborting ungracefully.`
  stderr error. Shared daemon and CLI serving-runtime endpoints remain owned
  and closed by their runtimes.

### Verification

Verified at the 7.2.0 release commit (2026-12-30) on Linux x86_64 (`mob-nb-01`);
the release commit changes package versions and release documentation after
the standalone-port-range and CLI-endpoint-shutdown work:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline --no-fail-fast`)
  — **1843 passed, 0 failed, 14 ignored**.
- `cargo test --offline --test schema_snapshots` — 2 passed against committed
  files with no diff (main and protocol suites).
- `git diff --check` — passed.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-7.2.0`; `bin/nod --version` reports `nod 7.2.0`.
- `nix build --offline .#checks.x86_64-linux.module-eval` — passed at the
  7.2.0 release commit. The 13 offline NixOS VM checks and the `providers`
  check were not rerun at the release commit; a single-process `nix flake check`
  was not run on `mob-nb-01` because it exceeds the host's memory limits, so
  no full single-process `nix flake check` pass is claimed for 7.2.0.

Logs: `/tmp/opencode/release-7.2.0-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval}.log`.

## 7.1.1 — 2026-12-30

Patch release fixing operator CLI and diagnostics issues: one-shot CLI Iroh
client endpoints now use an ephemeral port instead of colliding with a local
daemon's fixed serving port, serving-runtime port conflicts fail with an
actionable typed error, `nod sync status` surfaces per-host reachability
detail, and a missing `git` executable maps to a clear configuration error.
No configuration schema change. Detailed behavior notes: serving CLI runtimes
still cannot share a fixed port with a running daemon and now fail with the
typed address-in-use error (no silent fallback); existing configs and schema
snapshots outside the additive `detail` field remain compatible.

- **One-shot CLI Iroh client port fix**: outbound-only lazy Iroh client
  endpoints (`IrohRemoteNodePort::new`) now bind an ephemeral local UDP port
  (preserving the configured bind IP, IPv4/IPv6 family, relay mode, discovery
  and node identity) instead of the node config's fixed listener port. This
  fixes one-shot CLI remote operations such as `nod sync status --all --drift`
  reporting every remote host unreachable while a local `nod-daemon` owns the
  configured fixed port. Serving runtimes (daemon, standalone CLI artifact and
  store-path serving endpoints) still bind the configured fixed port so
  targets can reach the advertised endpoint; a port conflict now fails with a
  clear typed address-in-use error naming the configured address/port and
  hinting to use the daemon control/rollout path, stop the conflicting
  process, or change `transport.iroh.bind_addr`/`port`, with no silent
  fallback.
- **Sync status reachability detail**: `SyncHostStatus` gains a defaulted
  `detail: Option<String>` field populated from host reachability verdicts
  (`Reachability::Unreachable`, `Misconfigured`, and `Deferred` as
  `deferred: ...`) while `error` remains the declared-closure failure.
  `nod sync status --drift` renders the detail under each host and JSON
  remains backward compatible; the `--drift` help text now states that it
  never builds.
- **Git PATH error clarity**: the Git adapter maps a missing `git` executable
  (`ErrorKind::NotFound`) to a configuration error stating that `git` was not
  found on PATH and to install it or add it to PATH, instead of exposing a raw
  internal error. (The NixOS module PATH addition for `git` is prepared
  separately in the nixfiles repository.)

### Verification

Verified at the 7.1.1 release commit (2026-12-30) on Linux x86_64 (`mob-nb-01`);
the release commit changes package versions and release documentation after
the transport/sync-status/git diagnostics fixes:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline --no-fail-fast`)
  — **1818 passed, 0 failed, 14 ignored**.
- `cargo test --offline --test schema_snapshots` — 2 passed against committed
  files with no diff (main and protocol suites).
- `git diff --check` — passed.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-7.1.1`; `bin/nod --version` reports `nod 7.1.1`.
- `nix build --offline .#checks.x86_64-linux.module-eval` — passed at the
  7.1.1 release commit. The 13 offline NixOS VM checks and the `providers`
  check were not rerun at the release commit; a single-process `nix flake check`
  was not run on `mob-nb-01` because it exceeds the host's memory limits, so
  no full single-process `nix flake check` pass is claimed for 7.1.1.

Logs: `/tmp/opencode/release-7.1.1-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval}.log`.

## 7.1.0 — 2026-12-30

Feature and fix release: a node-protocol transport fix for long remote
operations on shared connections, and availability-aware GitOps fleet
verification with late intermittent-host convergence
([ADR-090](docs/adr/090-availability-aware-fleet-verification-and-late-host-convergence.md)).

- **Transport fix (shared-connection idle accounting)**: the node-protocol
  server accept loop only counted server-accepted streams, so on a shared
  bidirectional connection a long outbound coordinator operation (for example
  the first large `store.pull` transfer) could lose its stream after the 10 s
  connection-stream idle timeout when a target/store-path client reused the
  connection and timed out its handshake, closing with `peer closed the
  operation stream before a terminal result`. Active streams are now tracked
  in both directions on `ConnectionPort` (Iroh, UDS, in-process and TLS
  transports), the accept loop stays alive while any stream remains active,
  and completely idle connections are still reaped and explicitly closed.
- **Behavior change — availability profile and verification rule (ADR-090)**:
  `nod.availability` defaults to `always-on` (servers); hosts marked
  `intermittent` (NixOS `options.nod.availability = "intermittent"`, flake
  `config.nod.availability`, or `.nod.toml` `[hosts.<name>] availability`) are
  pending/absent when offline or missing probe memory, while an observed
  defect (misconfigured, reachable-but-stale/unhealthy) still blocks.
  `gone_after_secs` is retired as a verification and rollback-verification
  waiver and remains only a status label and probe-backoff memory. Late
  returning intermittent hosts catch up to head without a new rollout record,
  plan hash or authority epoch and without rewinding verified history; `nod
  sync status` exposes availability and pending/blocking state. **Compatibility
  note:** older coordinators reject `config.nod.availability` because strict
  `NodConfig` denies unknown fields — upgrade the coordinator/daemon before
  rolling out nixfiles using the new option. **Caveat:** for a pull-executed
  no-record catch-up, one subsequent normal rollout can be rejected once with
  `gitops.permit_stale_sequence`; the failed rollout state carries the
  watermark forward and the following retry succeeds (details in the bullets
  below).
- **Host availability profile**: new `HostAvailability` enum (`always-on`
  default, `intermittent`), exposed as `options.nod.availability` in the NixOS
  module (`lib.types.enum [ "always-on" "intermittent" ]`), `config.nod`
  camelCase metadata (`NodConfig.availability`, absent defaults to
  `always-on`) and optional `.nod.toml` `[hosts.<name>] availability`
  override; deliberately not a role/tag and not a `[fleet]` default.
- **Verification rule (excuse absence, never excuse an observed defect)**:
  `always-on` hosts must be reachable with a fresh `Healthy` verdict —
  offline (regardless of `gone_after_secs`), missing memory, misconfigured or
  stale/unhealthy blocks `last_verified_rev` and rollback verification.
  `intermittent` hosts offline or with missing memory are pending/absent and
  non-blocking; misconfigured or reachable-with-missing/stale/unhealthy
  verdict blocks. `gone_after_secs` is retired from verification and rollback
  verification and remains only a `nod sync status` label and probe backoff
  memory. The reconciler fast path still probes offline intermittent hosts on
  their backoff schedule and refreshes/advances the verified marker when due.
- **Fleet-settled semantics and late catch-up**: `applied`/settled treats an
  absent intermittent host as pending (not a false/blocking cycle), while an
  always-on unreachable/misconfigured host blocks applied and verification and
  prevents a completed rollout record; observed intermittent failures remain
  failed with existing per-host handling. A late returning intermittent host
  (unchanged revision, `last_verified_rev == head`, completed rollout record
  for `head`) catches up directly to head's declarations without re-running
  before/after-hosts integration phases, without a new rollout record, plan
  hash or authority epoch, and without rewinding `last_verified_rev`/
  `verified_history`; the completed rollout stays completed and only existing
  host entries/permits/sequence watermarks update (or no rollout record is
  created when no entry matches). Pull targets reuse the saved rollout permit
  context. Changed revisions and non-intermittent drift keep the normal
  rollout path.
- **Integration snapshot gate unchanged**: the daemon still loads integration
  declarations only from checkout `head == last_verified_rev`; because
  verified now advances without absent intermittent clients, sleeping clients
  no longer stall snapshot reloads (already-loaded snapshots keep running
  while an always-on outage blocks a new verified revision).
- **Status and schemas**: `SyncHostStatus` gains defaulted `availability` and
  `pending`; `HostStateEntry` gains optional `availability` and `pending`;
  `nod sync status` renders pending/absent intermittent hosts vs blocking
  always-on/misconfigured and failed hosts. Catalog/protocol schema snapshots
  regenerated; older JSON remains accepted via serde defaults. `SyncState`
  schema stays v3 (availability is read from the current host profile).
- **Recovery and cascade fixes**:
  - A failed late catch-up records failure/backoff and re-establishes the
    durable `state.in_progress` retry marker after `record_failure`, so once
    backoff expires the next cycle retries full reconciliation/catch-up instead
    of the fast path reporting `applied: true, verified: true`; the marker is
    cleared on success or a new head. `--fail-fast` pre-deployment failure at a
    verified head with drifted hosts preserves the same retry marker.
  - Fast-path verification no longer calls `record_deployed`/`record_success`
    when the fleet is unsettled (always-on outage/misconfigured observed
    defect); failure/backoff memory and `last_verification_at` behavior remain
    sensible. Catch-up success with another unsettled host makes no
    applied/verified claim, preserves the retry marker and does not reset
    failure/backoff state.
  - Selected hosts with no probe memory are treated as due in the fast path and
    probed for reachability before any health claim, so an offline missing-memory
    intermittent host becomes pending absence rather than a reachable
    `Unverified` blocker; stale non-reachable memory for unselected/retired
    hosts is pruned.
  - `.nod.toml` `[hosts.<name>] availability` and other host overrides are now
    applied through one shared discovery helper on sync/reconciler, rollback,
    `sync status --drift` and startup self-check paths, honoring the ADR-004
    cascade (CLI > `.nod.toml` > flake > defaults).
  - Pull-executed no-record catch-up caveat: no coordinator permit watermark is
    persisted for a host missing/mismatched in the saved rollout, so one
    subsequent normal rollout can be rejected once with
    `gitops.permit_stale_sequence` and its failed rollout state carries the
    watermark forward for the following retry (restored/persisted on the
    completed record never changes).
- **Compatibility**: older coordinators reject a nixfiles revision that sets
  `config.nod.availability` because `NodConfig` rejects unknown fields; upgrade
  the coordinator/daemon before rolling out nixfiles using the new option.

### Verification

Verified at the 7.1.0 release commit (2026-12-30) on Linux x86_64 (`mob-nb-01`);
the release commit changes package versions and release documentation after
the transport and availability work:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`cargo test --workspace --offline --no-fail-fast`) — **1807 passed,
  0 failed, 14 ignored**.
- `cargo test --offline --test schema_snapshots` — 2 passed against committed
  files with no diff (main and protocol suites).
- `git diff --check` — passed.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-7.1.0`; `bin/nod --version` reports `nod 7.1.0`.
- `nix build --offline .#checks.x86_64-linux.module-eval` — passed at the
  7.1.0 release commit. The 13 offline NixOS VM checks and the `providers`
  check were not rerun at the release commit; a single-process `nix flake check` was not run
  on `mob-nb-01` because it exceeds the host's memory limits, so no full
  single-process `nix flake check` pass is claimed for 7.1.0.

Logs: `/tmp/opencode/release-7.1.0-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval}.log`.

## 7.0.0 — 2026-12-29

Breaking release introducing the **Integration + Provider protocol v2** machine
and configuration surface ([ADR-088](docs/adr/088-integrations-and-provider-protocol-v2.md))
with rollout-coupled concurrent integration workers and revision-convergent
rollback ([ADR-089](docs/adr/089-integration-rollout-workers-and-revision-convergent-rollback.md)).
`services.nod.integrations` replaces `services.nod.providers`; `.nod.toml` and
the flake `nod` output use `integrations` and reject legacy `providers` keys
with an error naming `integrations`; node config separates
`[integrations] reconcile` from provider adapter runners (`[providers]`).
Provider protocol v2 (`PROTOCOL_VERSION = 2`) replaces `capabilities` with
`kinds` descriptors carrying attribute schemas and requires strict
manifest/handshake equality, kind-aware apply results and expected-state
conflict checks. Identity, ownership, rollback plans, locks and state are
keyed by integration name under `shared/integrations/` (legacy
`shared/providers/` is read and migrated on save), so existing plan/apply/
rollback approval hashes change and old plan state must be regenerated.
GitOps rollout state is schema 3 with integration node states, sync state is
schema 3 with bounded verified history (`nod sync rollback`), and the machine
surface is 60 catalog operations (59 MCP tools, 30 read-only, 18 streaming):
`provider_*` became `integration_*`, and `integration_check` and
`sync_rollback` were added. See ADR-088/089 and the detailed subsections below.

### Revision-convergent integration rollback and sync rollback (Phase B2, [ADR-089](docs/adr/089-integration-rollout-workers-and-revision-convergent-rollback.md))

- **Verified declaration history**: successful verified applied integration
  runs record bounded per-integration history at
  `<state_dir>/shared/integrations/<name>.revisions.json` (schema v1, atomic,
  shared `0660`, limit 20). Entries carry revision, verified timestamp and the
  declaration fields needed to re-run it; credential values and env-file
  contents are never stored. Same-revision runs update the newest entry; a new
  revision pushes.
- **Integration rollback convergence**: `nod integration rollback NAME` now
  converges to the newest non-active verified declaration with the current
  env-file contents, lock, ownership, audit and that snapshot's protect and
  max_deletions policy (never relaxed), reports from/to revision, plan hash
  and counts, and truncates history on verified success. Refusal/failure leaves
  history unchanged and is a typed error. The legacy inverse-plan fallback
  remains only when no revision history exists (pre-B2 state).
- **Rollout auto-rollback**: abort failures of rollout-coupled integration
  nodes with `auto_rollback = true` converge nodes applied in that run back to
  their previous verified declarations in reverse topological order; success
  records `rolled_back`, rollback failures record `failed` with detail, nodes
  outside the run or plan-only are untouched, and `auto_rollback = false`
  records that rollback was not attempted. The rollout stays failed.
- **Sync verified history and `nod sync rollback`**: `SyncState` schema 3 adds
  bounded `verified_history` (schema 2 loads, seeds from `last_verified_rev`
  when present and saves as 3); `nod sync status` exposes it. New catalog/MCP
  operation `sync_rollback` and CLI `nod sync rollback` (destructive, required
  scope, optional plan hash/approval/audit like `sync_apply`, `--dry-run`
  preview) converge hosts and rollout-coupled integrations to the previous
  verified revision from a Git-pinned target source snapshot, verify commit
  availability/signature policy, allow downgrade for the rollback, run the same
  before/after integration graph, and pop verified history on verified success;
  fewer than two verified revisions or an unavailable target refuse closed.
- **NixOS module and single-writer placement**: package providers resolve via
  `meta.mainProgram`, land on `nod-daemon`'s PATH, and file-backed desired and
  `environmentFiles` are checked in `preStart` with their store context in the
  unit closure. `runsOn` is honored by daemon workers and sync rollout nodes;
  one-shot CLI integration commands ignore it. The deployment migration uses
  `services.nod.integrations` with per-integration environment files and a
  single Authentik writer on the edge host (`runsOn = "cld-edge-01"`, persistent
  `/var/lib/nod` lock/state, 300 s timer, provider config generated from the
  fleet declaration).
- **Catalog and schemas**: `sync_rollback` added (60 catalog operations, 59 MCP
  tools, 30 read-only, 18 streaming); schema snapshots regenerated. State
  layout docs, ADR-088 §7 and ADR-089 updated.

### Integration rollout coupling and concurrent workers (Phase B1, [ADR-089](docs/adr/089-integration-rollout-workers-and-revision-convergent-rollback.md))

- **Declarations**: integrations accept `failure_policy` (`abort` default,
  `continue`) and `runs_on` host placement (TOML `failure_policy`/`runs_on`,
  Nix `failurePolicy`/`runsOn`). `depends_on` validation now also rejects
  independent integrations with or as dependencies and backward phase edges.
  Node config `[integrations].max_parallel` (Nix `maxParallel`) defaults to 2
  and is validated 1..=16.
- **Daemon workers**: integration runs no longer occupy the single active
  activity slot. A worker supervisor runs up to `max_parallel` integrations
  concurrently (including multiple instances of one adapter) alongside sweeps,
  gates and reloads; reload swaps snapshots atomically without cancelling
  in-flight runs, pause stops new starts, and drain/shutdown abort tasks within
  the bounded shutdown window and release locks. Snapshots carry revision,
  running state, running-since and last plan hash; events carry revision and
  plan hash.
- **Revision pinning**: GitOps daemons load integration declarations only from
  a checkout at the persisted verified revision and refresh the snapshot after
  a verified rollout (retrying safely until the checkout matches). Sync rollout
  nodes load declarations from the pinned source snapshot path at the rollout
  revision. Without GitOps the snapshot revision is a deterministic
  `local:<sha256 prefix>` declaration/desired digest. Rollback plans record the
  revision, and shared integration runs record revision and plan hash in audit
  and status.
- **Rollout coupling**: deterministic sorted before/after-host integration
  nodes (declaration digests exclude secret values and env-file contents) are
  included in GitOps plans and hashes, while independent integrations stay off
  the graph. Before-hosts nodes run topologically before host deployment;
  after-hosts nodes run after host success; `abort` failures stop/fail the
  rollout and `continue` failures remain visible. `apply=false` nodes fail if
  changes are planned. Rollout state schema bumps to 3 with per-node states
  (pending/running/succeeded/failed/skipped/rolled_back), phase, revision, plan
  hash, policy, detail, timestamps and counts; schema 2 loads with defaults
  and persists as 3. Dry-run previews mark nodes skipped without provider
  calls. `nod sync status` and daemon status include integration node states.

### Breaking changes — Integrations and Provider Protocol v2 ([ADR-088](docs/adr/088-integrations-and-provider-protocol-v2.md))

- **Integration and provider terminology**: the declared fleet instance is now
  an **integration**; **provider** means the executable adapter/plugin.
  `.nod.toml` and the flake `nod` output use `integrations` and reject the old
  `[providers.<name>]`/`providers` keys with an error naming `integrations`.
  The NixOS fleet module exposes `services.nod.integrations.<name>` with
  `provider` (package or path), `dependsOn` cycle/unknown validation at Nix
  eval and Rust loading, `environmentFiles`/`env_files`, automatic provider
  package PATH wiring and `preStart` file checks. Node config splits
  `[integrations] reconcile` from provider adapter plugin runners under
  `[providers]`; `providers.reconcile` is rejected. CLI is
  `nod integration status|plan|apply|rollback|adopt|check` (adapter commands
  stay `nod provider list|inspect|schema|test`); catalog/MCP operations are
  `integration_status|plan|apply|rollback|check` (then 59 catalog operations;
  now 60 with B2 `sync_rollback`, 59 MCP tools, 30 read-only, 18 streaming). Declaration/state/use-case types
  use `Integration*`.
- **Provider protocol v2**: `PROTOCOL_VERSION = 2`; `capabilities` is replaced
  by `kinds: Vec<KindDescriptor>` (`id`, `description`, `attributes_schema`,
  defaults empty/`{}`; empty kinds means an open provider). `nod provider test`
  enforces strict manifest/handshake equality (name, protocol, kinds with
  canonical schema, operations, required permissions, ownership); the
  capability-equality exception is removed and Authentik/Cloudflare/example/HTTP
  providers implement v2 with kind schemas and `kind` in applied/adopted
  entries. Core validates desired documents before observe/plan (duplicates,
  resources/absent contradictions, declared kinds, path-qualified attribute
  schema errors, derived resources after `{member}` expansion). `Change` gains
  `expected`, annotated by the core for update/delete; providers check current
  state and report per-change `conflict` errors before mutating. Apply results
  are matched by `(kind, id)`. `nod integration check` validates
  declarations/handshake/settings/desired/env offline without observe or API
  writes.
- **Identity, state and credentials**: ownership records, rollback plans and
  locks are keyed by integration declaration name under
  `shared/integrations/` (legacy `shared/providers/` read and migrated on
  save; `provider` fields deserialize through aliases). Duplicate resource
  ownership across integrations is rejected naming both. Integrations support
  `env_files` with robust KEY=VALUE parsing for allowlisted child env names;
  missing declared variables fail before spawn naming the variable, and values
  are never logged. Existing plan/apply/rollback approval hashes change because
  the plan digest is integration-named.

### Verification

Verified at the 7.0.0 release commit (2026-12-29) on Linux x86_64 (`mob-nb-01`);
the release commit changes package versions and release documentation, with
product code matching `7a1114c`:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`cargo test --workspace --offline --no-fail-fast`) — **1774 passed,
  0 failed, 14 ignored**.
- `cargo test --offline --test schema_snapshots` — 2 passed against committed
  files with no diff (main and protocol suites).
- `git diff --check` — passed.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-7.0.0`; `bin/nod --version` reports `nod 7.0.0`.
- `.#checks.x86_64-linux.module-eval` and `.#checks.x86_64-linux.providers`
  built and passed at the 7.0.0 release commit. All 15 flake checks
  (`providers`, `module-eval` and 13 offline NixOS VM checks) were built and
  passed individually at `7a1114c` (same product code); the 13 VM checks were
  not rerun at the release commit. A single-process `nix flake check` was not
  run on `mob-nb-01`: it exceeds the host's 10 GiB memory cap and was
  OOM-killed, so no full single-process `nix flake check` pass is claimed for
  7.0.0.

Logs: `/tmp/opencode/release-7.0.0-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval,providers}.log`.

## 6.0.4 — 2026-12-28

Patch release fixing the additional issues surfaced by the real 6.0.3 fleet
rollout (ADR-087): long store-pull operations had no capability progress and
could idle-close the coordinator's Iroh stream; stopping `nod-daemon` during
its own self-activation deadlocked drain against the detached activation;
`/run/nod` was removed on daemon stop, losing the durable activation record;
and resumed/idempotent activations reported `Unverified` while resumed
rollouts left already-at-target hosts stale and delayed the fleet verified
marker. No catalog, MCP, protocol, rollout or permit schema changes; the
machine surface remains 58 catalog operations, 57 MCP tools, 29 read-only
tools and 17 streaming operations.

### Fixes

- **`store.pull` progress and default Iroh keepalive (ADR-087)**:
  `store_pull_with_progress` forwards validated `StorePathProgress` through
  the capability progress callback with `step = phase`, a concise bounded
  (<=256-character) message and an optional percent derived from path or byte
  counts (0..=100), while public `store_pull` CLI/MCP events/audit/results and
  operation schemas stay unchanged. `LocalCapabilityHandler` dispatch for
  `store.pull` uses the progress wrapper so the node protocol emits
  `OperationProgress` frames during long pulls. Iroh now derives a default QUIC
  keepalive when `keepalive_interval_secs` is unset:
  `max(1, effective_idle_timeout_secs / 3)` (default 60 s idle -> 20 s), while
  an explicit `keepalive_interval_secs` always wins (including values above the
  derived default), so quiet long operations do not hit the idle timeout.
- **Bounded service shutdown during self-activation (ADR-087)**:
  SIGTERM/SIGINT requests `RuntimeHandle::shutdown(5 s)` instead of unbounded
  drain: the runtime stops starting new activity, waits up to the grace for
  the active activity, then aborts that activity task (bounded join), resets
  the activity snapshot to idle, emits/flushes `daemon_stopped`, shuts down
  worker tasks, protocol server, artifacts/cache/store-path runtimes and
  transports, releases runtime/GitOps locks and exits 0 without writing a
  failed rollout or rolling back. A detached activation unit is independent
  and continues to completion; persisted rollout state plus the durable
  activation record let the restarted daemon resume and reconcile. Blocked
  startup shutdown is likewise bounded at the deadline. The `nod daemon drain`
  control command keeps its existing semantics (waits for the active activity
  without a deadline).
- **Persistent activation record across daemon restart (ADR-087)**:
  `modules/nixos/default.nix` sets `RuntimeDirectoryPreserve = "yes"` on
  `nod-daemon.service`, so `/run/nod` (`activation.json`, started/done/stdout/
  stderr files and the `deploy.lock` file) survives stop/restart while the
  `flock` is still released on process exit and tmpfs clears on reboot.
  LocalDeployer's existing stale-record handling for other closures/actions
  and matching failed records remains in place; `module-eval` asserts the
  setting and `vm-daemon` verifies a `/run/nod` marker survives a real service
  restart.
- **Fresh health probes for idempotent/resumed activation (ADR-087)**:
  `LocalDeployer` releases the activation lock and performs fresh health
  probes with `baseline = None` for idempotent and resumed activation: probes
  disabled -> `Unverified`, reboot marker -> `PendingReboot`, otherwise the
  real verdict (`Healthy` when clean, `Degraded` for existing problems since
  no baseline survived); normal in-process activation keeps baseline
  attribution and `DegradedPreExisting`.
- **Resumed rollout host reconciliation and immediate verified marker
  (ADR-087)**: on a matching incomplete-rollout resume every saved host whose
  fresh inspection observes its current closure equal to the target is settled
  (`Unchanged` preserved, otherwise `Deployed`) with target
  `current_closure`/`target_closure`, cleared detail and freshly probed
  health recorded in both `SyncState` and the rollout host entry, even when
  the host no longer appears in `changed_hosts` and in the
  `changed_hosts`-empty all-hosts-match completion path. Resume forces fresh
  fleet health verification even before `HEALTH_REFRESH_SECS` (900 s) elapses,
  so `last_verified_rev` is set immediately once every selected host is
  healthy without manual state repair.
- **Regression coverage**: capability `store.pull` progress forwarding with
  bounded message/percent, default keepalive derivation/clamp/override and real
  Iroh default-keepalive vs explicit-idle-timeout tests; runtime blocked
  activity bounded shutdown vs graceful drain tests asserting task abort,
  lock release, `daemon_stopped` flush/follower close and no leaked cleanup;
  LocalDeployer fresh-probe tests for healthy/degraded/disabled/pending-reboot
  idempotent and resumed activation; resumed rollout tests for a prepared host
  already at target plus one deploying host, an all-hosts-at-target resume
  settling stale entries, and immediate fresh-verification marker creation.

### Verification

Verified at the 6.0.4 release commit (2026-12-28) on Linux x86_64 (`hom-wrk-01`)
with the Nix development shell and optimized release package build:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`cargo test --workspace --offline --no-fail-fast`) — **1682 passed,
  0 failed, 14 ignored**.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files
  with no diff.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-6.0.4`; `bin/nod --version` reports `nod 6.0.4`.
- `nix flake check --offline -L` — all 15 checks passed: `providers`,
  `module-eval` and the 13 offline NixOS VM checks.

## 6.0.3 — 2026-12-28

Patch release making failed `store.pull` journal records retryable under the
same deterministic idempotency key, so a transient pull failure no longer
blocks GitOps, pull-permit or local retries for the 24-hour journal retention
window. No configuration, protocol, wire-format, catalog or MCP changes; the
machine surface remains 58 catalog operations, 57 MCP tools, 29 read-only
tools and 17 streaming operations.

### Fixes

- **Failed `store.pull` journal retry (ADR-086)**:
  `OperationJournal::restart_failed` (domain) transitions only
  `Failed -> InProgress`, clears recorded result/error, refreshes
  `recorded_at`/`expires_at` and preserves operation id, idempotency key,
  peer and capability without creating a duplicate entry; other states return
  typed errors. The inner pull journal
  (`StoreDistributionService::begin_pull`) reopens a failed duplicate under
  the existing journal lock, saves the journal, registers the active
  operation and returns to the existing pull body (staging resume/cleanup
  retained) instead of replaying the old error. The outer capability journal
  (`LocalCapabilityHandler::begin_journal`) reopens a failed duplicate only
  when both the recorded and requested capabilities are `store.pull` and then
  proceeds through normal `execute_inner` (capability advertisement,
  policy/authorization, trust and verification checks still run).
  Executor-local `store.pull` capability requests derive a deterministic
  operation id (`store_pull_local:<blake3>`) from the local request key,
  closure, digest and ordered sources so retries under the same key are
  journal duplicates rather than conflicting with a fresh random operation id.
  Completed
  `store.pull` records still replay (`idempotent_replay=true` on the pull
  report and recorded capability result with zero duration), cancelled pulls
  still replay `store.cancelled`/conflict, live `InProgress` remains busy and
  stale `InProgress` resumes; failed records for every other capability still
  replay `capability.idempotency_replay_failed`.
- **Regression coverage**: domain transition tests for error/result clearing,
  TTL refresh, preserved fields, no duplicates and rejection of
  Completed/Cancelled/InProgress/unknown records; store-path integration test
  with a deterministic `gitops-deploy:<host>:<path_token>:<digest16>:<sources>`
  disk-preflight failure followed by fixed free space and a successful retry
  under the same key (imports paths, no replayed error), completed replay
  without refetch, cancelled replay without refetch, stale resume and live
  busy behavior; infrastructure execution tests for failed `store.pull`
  capability reopen/re-execution, policy re-enforcement, completed replay and
  fail-closed failed replay for another capability; deployment-level tests
  proving the same deterministic `gitops-deploy:target:...` key is reused on
  retry after a failed pull and that executor-local retries reuse the same
  deterministic `store_pull_local:...` operation id and `...:local-request`
  idempotency key.

### Verification

Verified at the 6.0.3 release commit (2026-12-28) on Linux x86_64 (`hom-wrk-01`)
with the Nix development shell and optimized release package build:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`cargo test --workspace --offline --no-fail-fast`) — **1673 passed,
  0 failed, 14 ignored**.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files
  with no diff.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-6.0.3`; `bin/nod --version` reports `nod 6.0.3`.
- `nix flake check --offline -L` — all 15 checks passed: `providers`,
  `module-eval` and the 13 offline NixOS VM checks.

## 6.0.2 — 2026-12-28

Patch release fixing fleet upgrade and rollout convergence issues observed
during the nod 6.0.1 fleet rollout: capacity-busy store-path pulls, daemon
restart during activation/rollback, interrupted capability journal replay
after daemon restart, and stale terminal rollout state after recovery. No
configuration, protocol or wire-format changes; the NixOS module adds
`util-linux` to the daemon path for detached lock handling.

### Fixes

- **Store-path capacity retry with bounded backoff**: `store.busy`/
  `store.rate_limited` responses from serving concurrency caps now retry with
  bounded exponential backoff (100 ms base doubling to a 1 s cap) during
  closure-page, manifest and chunk-open requests. A path that still fails
  with a capacity error after the inline retry budget is requeued within its
  `path_timeout_secs` deadline after sibling paths in the batch finish and
  release serving capacity; successful sibling paths keep their imports and
  progress, retries never hold serving permits while sleeping or quarantine a
  merely busy source, and `retry_attempts` remains the bound.
- **Restart-safe local activation and rollback (ADR-085)**: root/systemd
  activation runs in a detached transient unit (`systemd-run --no-block
  --collect`) that owns `/run/nod/deploy.lock` for the whole switch and records
  its exit status in a durable `/run/nod/activation.json` record (wrapper
  started marker, done file, captured logs), forwarding the daemon's `PATH`/
  `HOME` (`--setenv`) so NixOS switch helpers keep their tool environment.
  Stopping/restarting `nod-daemon`
  during its own upgrade no longer kills the waiter or causes a false failure,
  rollback or duplicate activation: a new daemon/caller waits for a matching
  running record, treats a matching succeeded record as idempotent when live
  links are consistent, repairs a profile/current split by pinning the profile
  when `/run/current-system` already matches, and reports recorded failures
  typed (`host.busy` for lock contention). Real NixOS `switch` success
  requires both profile and `/run/current-system` consistency (`boot` checks
  the profile); generic/test closures retain exit-status semantics. Resumed or
  idempotent activation reports health `Unverified` because no pre-activation
  baseline survived. Rollback uses the same detached record/lock flow, resolves
  the previous generation numerically (handling duplicate target paths and
  profile/current splits by selecting the older observed generation), and is
  idempotent on replay. `exec.status` kind `activation` exposes the local
  record and link consistency.
- **Interrupted capability journal recovery**: daemon startup drops orphaned
  `InProgress` capability journal records left by the previous process (under
  the single runtime lock) before workers start, so a pending pull permit can
  replay `store.pull`/`exec.activate`/`exec.rollback` after a daemon restart;
  durable activation/rollback records and the deploy lock keep replay
  idempotent. Completed/failed journal records keep existing semantics
  (failed `store.pull` retry is added in 6.0.3/ADR-086).
- **Remote activation reconciliation**: a remote `exec.activate` transport
  loss/timeout/unknown outcome is reconciled by polling `exec.status` kind
  `activation`: wait on running records, verify target consistency on success,
  report recorded failures as deployment errors, reissue activation only when
  a new target explicitly reports `state: none`, and return `Unverified` for
  unobservable post-success health. Typed activation refusals are never
  reconciled; older targets without activation records fall back to checking
  `current_closure` for `switch`/`test`.
- **Stale terminal rollout state**: a successful no-change GitOps
  reconciliation where every host is settled replaces a stale terminal
  `failed`/`aborted` `gitops-rollout.json` with a valid `completed` state for
  the current deterministic plan (fresh completed host states, next authority
  epoch, preserved per-host permit sequence watermarks, no `last_error`).
  Stale terminal state now forces full evaluation so the unchanged fast path
  cannot retain it; incomplete rollouts keep semantic resume and are not
  replaced, unsettled/failed cycles leave state untouched, and previews still
  write nothing.

### Verification

Verified at the 6.0.2 release commit (2026-12-28) on Linux x86_64 (`hom-wrk-01`)
with the Nix development shell and optimized release package build:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` with capabilities dropped
  (`cargo test --workspace --offline --no-fail-fast`) — **1667 passed,
  0 failed, 14 ignored**.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files
  with no diff.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-6.0.2`; `bin/nod --version` reports `nod 6.0.2`.
- `nix flake check --offline -L` — all 15 checks passed: `providers`,
  `module-eval` and the 13 offline NixOS VM checks.

## 6.0.1 — 2026-12-28

Patch release fixing store-path distribution local closure verification when
the local Nix store DB records optional deriver metadata differently from the
verified closure entry (for example `unknown-deriver` on substituted paths or a
different recorded `.drv` path for the same content-addressed output). No
configuration, protocol or wire-format changes.

### Fixes

- **Ignore deriver provenance in local closure checks**: final local closure
  verification for store-path pulls (and the public local-closure helper) now
  compares each path's NAR hash/size, references and CA metadata while treating
  `deriver` as optional provenance rather than local Nix store DB equality.
  Manifest/serving metadata matching and post-import metadata checks likewise
  no longer require local `deriver` equality. Deriver remains in manifests,
  closure entries and closure digests for wire compatibility and provenance.
  Real local NAR hash/size, reference or CA conflicts remain fail-closed as
  `store.path.conflict`; no local store path is overwritten.
- Added regression coverage for `unknown-deriver`/different derivers accepted
  on the pull-finalize and local-verification paths, rejection of NAR hash/size,
  reference and CA mismatches, and manifest local-metadata matching.

### Verification

Verified at the 6.0.1 release commit (2026-12-28) on Linux x86_64 (`hom-wrk-01`)
with the Nix development shell and optimized release package build:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` (`cargo test --workspace --offline --no-fail-fast`) —
  **1644 passed, 0 failed, 14 ignored**.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files
  with no diff.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-6.0.1`; `bin/nod --version` reports `nod 6.0.1`.
- `nix flake check --offline -L` — all 15 checks passed: `providers`,
  `module-eval` and the 13 offline NixOS VM checks.

## 6.0.0 — 2026-12-27

Core store-path distribution (`store-path-v1`, ADR-084) replaces whole-closure
artifact transfer across deployments, GitOps, pull permits and distributed
build. This is a breaking protocol/config/CLI/state change with no backward
compatibility shims.

### Highlights

- **Core store-path distribution**: signed paginated closure graphs, signed
  per-path `StorePathManifest`s (shared with cache), FastCDC/BLAKE3 NAR
  chunks, delta pulls that skip locally valid paths, deterministic Kosaraju
  SCC cycle ordering with parallel scheduling for unlocked dependents,
  batched path classification, bounded parallel paths/chunks, disk-backed
  closure planning bounded by `max_closure_spool_bytes` (256 MiB) and
  `max_plan_metadata_bytes` (512 MiB), strict byte-oriented NAR validation,
  strict CA syntax/derivation/NAR-hash/content-proof validation, trust/Nix-
  signature/revocation checks and source identity-lifecycle checks, persistent
  staging with quotas/refcounts/TTL resume and non-destructive dead-pid/TTL
  cleanup, GC-root leases/roots, cross-process locks including
  `published.lock`/staging `.lock`, disk preflight on both store and staging
  filesystems, hashed idempotency journal ids, CLI Ctrl-C cancellation and
  typed `store.*` errors (`ENOSPC` → `store.disk_space`; metadata/spool/plan
  caps → `store.limit`). `max_chunks` defaults to 2,532,409 (effective
  `min(max_chunks, max_manifest_bytes / 106)`). `store.pull` and `store.serve`
  keep their capability ids with descriptor version `2`
  (`nix`/`network`/Iroh requirements, no artifacts/cache feature gate);
  enabling `store.pull`, builder roles, `build.execute` nodes and GitOps pull
  targets requires identity + enabled Iroh. No whole-closure artifact and no
  closure-wide byte cap. `nod store serve`/MCP `store_serve` route to a
  running local daemon through capability `store.serve` with one-shot
  fallback; a running daemon reloads `published.json` at startup and periodic
  maintenance (`staging.cleanup_interval_secs`). Serving uses a shared
  per-path export cache keyed `(path, nar_hash, nar_size)` and 30-second stream
  write timeouts; Iroh tickets are public addressing metadata omitted from
  reports/events/audit/metrics.
- **Generic artifact plane**: `[artifacts]`/`iroh-blobs` now carries only
  opaque content (build graph documents, non-Nix adapter payloads,
  metadata/evidence blobs). `ArtifactManifest` and the artifact service no
  longer carry Nix metadata, closure kinds, `export_store_path`, Nix store
  trust/limits or `serve_store_paths`; `cache_serve` remains the generic
  artifact-cache allowlist operation.
- **Protocol/capability**: new optional `nod-node/1` feature `store-path-v1`
  replaces `cache-peer-v1` and the cache manifest/chunk wire messages;
  `gitops-permit-v2` replaces `gitops-permit-v1` (`StoreClosureSource`,
  `store_sources`, `expected_closure_digest`); `build-graph-v2` replaces
  `build-graph-v1` with schema version 2 messages/leases/results/evidence.
  `capabilities-v1` remains required; mixed-version peers fail typed before
  transfer with no fallback. Store-path stream writes time out after 30
  seconds; the Iroh accept loop keeps connections with active streams, and a
  client hitting handshake failure on a stale reused connection evicts and
  retries once. Iroh endpoint tickets are documented as public addressing
  metadata (node id + addresses/relay), not secret keys.
- **GitOps and build**: `GitOpsPlan` schema version `2` distribution source
  kinds (`builder_store`, `executor_pull_from_builder`, `executor_serve`,
  `earlier_wave_store`) use store closures/`[store.trust]` instead of
  artifacts; pinned source provisioning, builder results and pull permits use
  `StoreClosureRef`/closure digests. `GitOpsHostRollout` persists/carries
  `current_closure_digest`/`current_store_sources` provenance (also in sync
  status) so rollback permits are populated from stored provenance; old state
  without provenance leaves them empty and skips the optional preflight.
  `BuildContentRef` carries `StoreClosure(StoreClosureRef)` for native Nix
  inputs/outputs/external inputs and `Artifact(ArtifactRef)` for opaque
  adapter payloads; builders require `store.serve` + `[store.serve].enabled` +
  identity/Iroh instead of `[artifacts]`. `BuildStepResultAck.retain_outputs`
  keeps accepted outputs leased/served through retained `RebuildVerify`
  acknowledgements until final ack; rejected/unservable outputs release
  publication. Cached output reuse verifies signed `BuildOutputEvidence`
  against plan trust/local identity and rebuilds legacy unsigned records;
  local/self closure verification requires a bound store-distribution service
  (`capability.precondition` otherwise). Cross-node distributed graph builds
  still require `[artifacts] enabled = true` for graph documents/opaque
  adapter content and fail typed `artifact.unavailable` during remote
  dispatch/graph transfer before lease when disabled (local-only dispatch
  remains possible).
- **Configuration and module**: new strict core `[store]` section
  (`nix_store_root`, `state_dir`, `[store.serve]`, `[store.trust]`,
  `[store.limits]`, `[store.transfer]`, `[store.staging]`, `[store.cleanup]`),
  peer grants `[peers.<name>].store_serve = true`, cache-only Tier 0
  allowlist `[cache.peer].allow_store_paths`, and NixOS module mirrors
  `nod.node.store.*`, `nod.node.peers.<name>.storeServe`, and
  `nod.node.cache.peer.allowStorePaths`. `[store.limits]` adds
  `max_closure_spool_bytes` (268,435,456) and `max_plan_metadata_bytes`
  (536,870,912) and lowers default `max_chunks` to 2,532,409 (with
  `max_manifest_bytes / 106` effective clamping); cache limits default
  `max_chunks` to 633,102 (cache quota `max_chunks` remains 1,000,000).
  Cleanup TTLs distinguish `staging.ttl_secs`, `cleanup.temp_ttl_secs`,
  `cleanup.stale_lease_ttl_secs` and `cleanup.published_root_ttl_secs`
  (static `serve_paths` never expire; accepted build outputs stay until TTL).
  Peer `max_bytes_per_sec` applies to core and cache serving. The NixOS module
  asserts identity/Iroh for `store.pull`, target pulls, builders and
  `build.execute` nodes. Cache Tier 0 uses `[store.serve]`, peer `namespaces`
  grants and `cache.peer.allow_store_paths`; `[store.serve]` no longer accepts
  `namespaces`/`allow_store_paths`.
- **Cache**: shared `StorePathManifest` (namespace external), shared FastCDC/
  NAR/staging/GC and strict CA/revocation-aware Nix signature verification,
  `store-path-v1` cache scope, cache index schema version 2; cache-only
  storage/HTTP/S3/Tier 2 retention/build-through/key lifecycle/scrub features
  stay cache-only.

### Breaking changes and migration

- **Protocol**: upgrade all nodes together; peers advertising only
  `cache-peer-v1`/`gitops-permit-v1`/`build-graph-v1` cannot exchange store
  closures, permits or build refs with new nodes and fail typed. Old
  cache/artifact protocol messages and schemas are removed.
- **Config/module**: strict config rejects removed fields
  `[artifacts].nix_store_root`, `max_closure_paths`, `require_nix_signatures`,
  `trusted_nix_public_keys`, `serve_store_paths`, and `[store.serve].namespaces`/
  `allow_store_paths`. Move Nix trust/limits/serve settings to `[store]`/
  `[store.trust]`/`[store.serve].serve_paths`, grants to
  `[peers.*].store_serve`, and cache Tier 0 allowlisting to
  `[cache.peer].allow_store_paths`; NixOS module options are renamed
  accordingly and old options fail evaluation. Pull targets and builders no
  longer require `[artifacts]`, but `store.pull`, builder roles,
  `build.execute` nodes and GitOps pull targets now require node identity and
  enabled Iroh (module-asserted). Publication/cleanup TTLs and limits change as
  described above.
- **CLI/catalog/MCP/schemas**: regenerate/commit schema snapshots. `nod store
  pull --root <store-path> --source <node-id>=<ticket> [--closure-digest HEX]
  [--idempotency-key KEY] [--approval-id ID]` and `nod store serve --root
  <store-path> [--root ...] [--approval-id ID]` replace the closure-artifact
  `store` inputs/outputs (old `manifest_hash`/closure artifact flags and
  `--artifact-id`/manifest flags on store commands are removed). `nod store
  serve` and MCP `store_serve` now probe/route through a running local daemon
  (`capability.execute` `store.serve`) with one-shot fallback; direct one-shot
  `store serve` publishes then returns. Idempotency keys reject `/`, `\`, `|`
  and journal ids use `store_pull:<blake3(key\0digest)>`; CLI pull binds Ctrl-C
  cancellation while MCP pulls have no external cancel trigger. Operation
  counts remain 58 catalog operations, 57 MCP tools, 29 read-only, 17
  streaming.
- **GitOps approvals**: `GitOpsPlan` schema v2 changes every plan hash; old
  hashes/approvals fail `plan.mismatch` until re-planned/re-approved. Pull
  permits use `gitops-permit-v2` with `expected_closure_digest` (required for
  activation, optional for rollback) and ordered `store_sources` (max 8);
  rollback permits are now populated from stored
  `GitOpsHostRollout.current_closure_digest`/`current_store_sources`
  provenance and preflight that closure when present. Older rollout state
  without provenance leaves them empty and skips the optional preflight until
  the next successful deployment records provenance.
- **State**: cache index schema v2 rejects v1 `metadata.redb` and old v1
  manifest objects (`cache.index_version`/strict parse) — purge/clear old
  cache state and repush/refetch (no migration). Target pull-permit state
  schema v2 rejects old state (`gitops.pull_state_invalid`); reissue permits.
  Rollout state schema v2, build campaign and builder state schema v2
  (finish/abort old in-flight campaigns before upgrade; old state is refused/
  resume impossible). Old artifact closure operation-journal entries are
  invalid/rejected; old whole-closure artifact cache blobs and allowlist
  entries may be deleted. Cleanup is non-destructive on startup by dead pid/
  TTL, retaining verified staged chunks until `staging.ttl_secs` and
  persistent GC roots until explicitly removed; unacked retained build results
  persist until final ack/restart validation/state bounds.
- **Rollout order**: deploy the upgraded binary/config/module to all nodes
  together (or in a maintenance window), configure `[store.trust]`,
  `[store.serve].serve_paths` and peer `store_serve`/cache `namespaces` grants, verify
  `store.serve`/`store.pull` descriptor version `2` and `store-path-v1`
  negotiation, then create fresh plans/deployments/permits. Verify
  `gitops-permit-v2` and `build-graph-v2` before dependent GitOps/build runs.

### Verification and limits

Verified at the 6.0.0 release commit (2026-12-27) on Linux x86_64 (`hom-wrk-01`)
with the Nix development shell and optimized release package build:

- `nix develop --offline --command cargo fmt --all -- --check` — passed.
- `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` — passed.
- Full workspace tests isolated in a mount namespace masking `/etc/nod` and
  `/var/lib/nod` (`cargo test --workspace --offline --no-fail-fast`) —
  **1640 passed, 0 failed, 14 ignored**.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files
  with no diff.
- `nix build --offline --no-link --print-out-paths .#default` — produced
  `...-nod-6.0.0`; `bin/nod --version` reports `nod 6.0.0`.
- `nix flake check --offline -L` — all 15 checks passed: `providers`,
  `module-eval` and the 13 offline NixOS VM checks.

Store-path evidence and limits (pre-release code commits):
- Store-path evidence is recorded in
  [docs/verification-matrix.md](docs/verification-matrix.md): slice 9 and
  security/review follow-up runs — 1622-test workspace run, 13 targeted VMs,
  module-eval and schema snapshots at `50391d6`; full 15-check gate with all
  13 VMs, full workspace tests and schema snapshots at `c1cbcf8`;
  fmt/clippy/module-eval/node-config/schema checks at `b42675c` — plus release
  store-path benchmark in
  [docs/performance/store-path-benchmark.md](docs/performance/store-path-benchmark.md),
  migrated/added VM checks, and optional manual 9 GiB
  `legacyPackages.<system>.vm-store-path-heavy` pass. The final post-doc full
  gate ran on exact code commit `bc721a0` (`hom-wrk-01`): fmt/clippy passed,
  isolated full workspace tests passed **1640 / 0 failed / 14 ignored**
  across 74 test-result sections, schema snapshots passed with no diff,
  `nix build --offline --no-link .#default` produced
  `/nix/store/ainy71sj7nqq3cdkflbgws0jchi26nsy-nod-5.0.3`, and
  `nix flake check --offline -L` passed all 15 checks in 10m42s with no
  retries/flakes. The final evidence commit is docs-only after that gate; the
  historical store-path evidence remains recorded in the verification matrix
  for per-VM timings and logs, while the 6.0.0 release commit records its own
  full gate above.
- CppNix is not live-tested (Lix 2.95.4 tested; JSON shapes for newer Nix
  formats handled). The >8 GiB heavy VM check is optional/tagged and not part
  of the default `nix flake check`. `[cache]` and `[artifacts]` remain
  disabled by default and are not required for closures; distributed graph
  documents/opaque adapter content still require `[artifacts]` and fail
  typed `artifact.unavailable` during remote dispatch/graph transfer before
  lease when disabled (local-only dispatch remains possible). Serving shares
  a per-path export cache; the historical benchmark measured per-stream NAR
  export before that cache existed and was not re-run. Residual limits:
  published membership/manifest materialization/SCC adjacency remain in memory
  within configured bounds; publication ownership is root-keyed without
  per-consumer refcount; some application modules still perform direct
  filesystem I/O; MCP pulls have no external cancel trigger; retries have no
  backoff; existing rollout state without provenance skips optional rollback
  preflight until the next successful deployment; unacked retained results
  persist until final ack/restart validation/state bounds;
  `tests/store_path_cli.rs` covers daemon reload/daemon-routed serve/pull/
  replay/leaks/one-shot CLI mount but live CLI Ctrl-C and MCP live-daemon
  routing lack live end-to-end tests. There is no WAN/public-relay benchmark,
  no automatic source rebuild on missing path, no Nix daemon remote-store
  protocol and no cross-node multi-writer state.

## 5.0.3 — 2026-12-26

Patch release fixing GitOps source resolution under CppNix/Nix 2.35.6. No
configuration, API or configuration-surface changes.

### Fixes

- **Materialize Nix flake source snapshots**: `nix flake metadata --json`
  under CppNix/Nix 2.35.6 reports the computed `/nix/store/...-source` path
  without materializing it in the store, while Lix 2.95.4 materializes it.
  `NixCliEvaluator::resolve_source_snapshot` now checks whether a pinned
  metadata source path exists; when it is missing it runs
  `nix flake prefetch --json <canonical>`, parses `storePath` (falling back
  to `path`), verifies the path exists, and uses that materialized path in the
  snapshot. Existing Lix paths skip prefetch; prefetch failure or a missing
  result falls back to the checkout snapshot instead of returning a missing
  pinned path. This is a generic Nix/Lix compatibility fix.
- Added unit coverage for prefetch output parsing (`storePath` with `path`
  fallback), existing-vs-missing metadata path behavior, and applying a
  materialized prefetch result to a pinned snapshot.

### Verification

Verified at the 5.0.3 release commit (2026-12-26) on Linux x86_64 with the Nix
development shell and optimized release package build:

- `nix develop -c cargo fmt --all -- --check` — passed.
- `nix develop -c cargo clippy --all-targets --offline -- -D warnings` — passed.
- `nix develop -c cargo test --no-fail-fast --offline` — **1468 passed, 0 failed, 13 ignored** (including the two new source-snapshot materialization tests).
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files.
- `nix build .#default --no-link --print-out-paths` — produced `...-nod-5.0.3`;
  `bin/nod --version` reports `nod 5.0.3`.
- `nix flake check` — all 14 checks passed: `providers`, `module-eval` and the
  12 offline NixOS VM checks.
- `nix build .#default --override-input nixpkgs-unstable
  github:NixOS/nixpkgs/1e69be93f90631933f1b6cb823bc985c152d2575 --no-link
  --print-out-paths` — produced `...-nod-5.0.3` (`bin/nod --version` reports
  `nod 5.0.3`), confirming the package builds with the consumer
  `nixpkgs-unstable` pin.
- Direct CppNix 2.35.6 fresh-git-flake proof — a metadata-reported source path
  missing from the store was materialized via `nix flake prefetch --json` and
  `resolve_source_snapshot` returned an existing pinned source path.

## 5.0.2 — 2026-12-26

Patch release fixing NixOS-module host discovery for `nod daemon` ownership
preflight. No runtime behavior, configuration behavior or API changes beyond
accepting the module's actual JSON metadata encoding.

### Fixes

- **NixOS-module `nod.node` metadata parses cleanly**: the module emits
  `config.nod.node` with camelCase keys and JSON `null` for unset optional
  submodules such as `build`. `NodConfig.node` now normalizes camelCase module
  keys to `NodeConfig`'s strict snake_case schema (preserving user-keyed maps)
  and a present JSON `null` for `build` deserializes as `BuildConfig::default()`
  instead of failing the whole flake metadata parse. TOML node config parsing,
  serialization and unknown-field rejection remain unchanged.
- Added regression coverage for JSON null `build`, TOML parity, camelCase
  node-config normalization and the captured NixOS-module host metadata shape
  (`crates/nod-infrastructure/tests/fixtures/nod-module-host-metadata.json`).

### Verification

Verified at the 5.0.2 release commit (2026-12-26) on Linux x86_64 with the Nix
development shell and optimized release package build:

- `nix develop -c cargo fmt --all -- --check` — passed.
- `nix develop -c cargo clippy --all-targets --offline -- -D warnings` — passed.
- `nix develop -c cargo test --no-fail-fast --offline` — **1466 passed, 0 failed, 13 ignored** (including the four new node-config/flake-metadata regression tests).
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files.
- `nix build .#default --no-link --print-out-paths` — produced `...-nod-5.0.2`;
  `bin/nod --version` reports `nod 5.0.2`.
- `nix flake check` — all 14 checks passed: `providers`, `module-eval` and the
  12 offline NixOS VM checks.
- `nix build .#default --override-input nixpkgs-unstable
  github:NixOS/nixpkgs/1e69be93f90631933f1b6cb823bc985c152d2575 --no-link
  --print-out-paths` — produced `...-nod-5.0.2` (`bin/nod --version` reports
  `nod 5.0.2`), confirming the package builds with the consumer
  `nixpkgs-unstable` pin.

## 5.0.1 — 2026-12-26

Packaging-only patch release. No runtime, behavior, configuration or API
changes.

### Fixes

- **Default package links system zstd**: `packages.default` now includes
  `pkgs.zstd` in `buildInputs`. Newer nixpkgs cargo setup hooks export
  `ZSTD_SYS_USE_PKG_CONFIG=1`, causing `zstd-sys` to require `libzstd` via
  pkg-config; without it, building the nod package against a newer
  `nixpkgs-unstable` failed with `Package libzstd was not found`. Provider
  packages are unchanged.

### Verification

Verified at the 5.0.1 release commit (2026-12-26) on Linux x86_64 with the Nix
development shell and optimized release package build:

- `nix develop -c cargo fmt --all -- --check` — passed.
- `nix develop -c cargo clippy --all-targets --offline -- -D warnings` — passed.
- `nix develop -c cargo test --no-fail-fast --offline` — **1462 passed, 0 failed, 13 ignored**.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files.
- `nix build .#default --no-link --print-out-paths` — produced `...-nod-5.0.1`;
  `bin/nod --version` reports `nod 5.0.1`.
- `nix flake check` — all 14 checks passed: `providers`, `module-eval` and the
  12 offline NixOS VM checks.
- `nix build .#default --override-input nixpkgs-unstable
  github:NixOS/nixpkgs/1e69be93f90631933f1b6cb823bc985c152d2575 --no-link
  --print-out-paths` — produced `...-nod-5.0.1` (`bin/nod --version` reports
  `nod 5.0.1`), confirming the package builds with the consumer
  `nixpkgs-unstable` pin.

## 5.0.0 — 2026-12-26

`nod` 5.0.0 releases GitOps 2.0 and the Distributed Build (D0–D4)
capability on the unified node runtime. Both are controlled through the
single `nod` CLI/catalog/MCP and node config/module; no new binaries,
transports or inbound listeners are added.

### GitOps 2.0

GitOps becomes an explicit, deterministic, capability-routed pipeline on the
unified node runtime: **revision/source -> plan -> build fan-out -> artifact
distribution -> rollout/authority -> local activation -> verification/report**.
No new binaries or transports are added; everything is controlled through the
single `nod` CLI/catalog/MCP.

#### Highlights

- **Node runtime default with optional workers**: `nod daemon` always starts
  the unified node runtime (control socket, events/audit, approvals, agent
  credentials, identity/transports, artifacts, cache, node protocol, provider
  runners). GitOps coordinator (`[gitops]` scope), provider reconciliation
  (`[providers].reconcile`/`--reconcile-providers`) and target pull execution
  (`[gitops.pull]`) are independently enabled. Runtime-only nodes need no
  flake path, checkout, scope, ownership preflight or GitOps writer lock;
  `shared/runtime.lock` and `shared/sync.lock` are separate. Provider loop
  fresh-create ownership records now carry the provider name (fixes
  `invalid provider name`).
- **Strict `[gitops]` config and module split**: complete `[gitops]` validation
  and normalization (scope `targets`/`all`/`tag`/`role`, `targets=["all"]`,
  all/targets rejection, build pool selectors, pull actions, `desired.gitops`,
  pull authority/artifact/capability requirements, empty-section rejection);
  `options.nod.daemon` is runtime-only, `options.nod.node.gitops` maps 1:1 to
  `NodeConfig.gitops`, provider loop is `options.nod.node.providers.reconcile`;
  the unit uses `--node-config /etc/nod/node.toml` with no GitOps sync flags
  and the module appends `desired.gitops` when `node.gitops` is set. Ownership
  derives from `node.gitops`; runtime-only hosts do not participate.
- **Deterministic GitOps plan and plan hash**: immutable source snapshot
  resolution (`nix flake metadata --json`; revision, pinned store path/digest,
  checkout fallback and deterministic `unpinned:<narHash|path>` for path
  flakes); serialized `GitOpsPlan` (source, normalized scope, target
  closures/drift/execution/wave/candidates, build groups, distribution/waves/
  authority); normalized canonical `sha256:` `plan_hash` over deterministic
  fields, bound to approvals and verified before build/activation; previews
  (`nod plan`, `nod sync --plan`/`--dry-run`) never build, activate or mutate
  rollout state; human output shows build groups/candidates, distribution and
  waves.
- **Builder pool, fan-out, source pinning and distribution**:
  `[gitops.build]` (`pool`, `allow_self_build`, `allow_local_fallback`,
  `max_parallel`); deterministic balanced round-robin across eligible builders
  (`exec.build` + artifacts + `store.serve`) with ordered fallbacks; batched
  `exec.build` fan-out bounded by `max_parallel`; pinned source provisioning to
  remote builders through the artifact plane with trust verification; builder
  artifact metadata/provenance export and output-path/identity/manifest
  verification; failed candidates retry only failed targets; trust-aware
  distribution before activation (direct trusted builder `store.pull` or
  executor pull+serve fallback; typed pre-activation refusal when no trust path
  exists); build/distribution failures never roll back.
- **Rollout state, authority, resume and federation**: durable
  `<state>/shared/gitops-rollout.json` (schema v1, phases/hosts/builds/pending
  permits/plan snapshot); matching interrupted rollouts resume after restart
  (completed hosts skipped, build results reused, epoch/permit-sequence
  watermarks carried forward, `RolloutResumed`); changed plans emit
  `RolloutReset`/`gitops.plan_changed`, mark state `aborted` and refuse to mix
  revisions; corrupt state emits `gitops.rollout_state_invalid` and resets
  (preview errors without mutating); per-target permit sequences monotonic
  across epochs; disjoint federated scopes enforced by ownership preflight;
  cross-scope/self `dependsOn` rejected with
  `gitops.cross_scope_dependency`; self-scope `[self]` worker preserved.
- **Signed pull permits (`gitops-permit-v1`)**: optional protocol feature and
  signed `GitOpsPermit`/`GitOpsPermitAck` messages; target `[gitops.pull]`
  worker verifies signature/authority/tenant/target/action/duplicate/epoch/
  sequence/expiry/nonce, persists private `pull-permits.json` (0600, schema v1,
  bounded history), pulls ordered trusted artifact sources, verifies the
  expected closure, activates under `/run/nod/deploy.lock`, verifies health and
  records result stages/events/audit under actor `node:<signer>`; coordinator
  prepares artifact sources, signs/sends permits, polls `exec.status
  gitops_pull`/`current_closure` and `exec.health`, sends rollback permits on
  activation/health failure with auto-rollback, and fails/retries offline
  targets with newer epoch/sequence; push targets keep the capability path.
- **Surface and observability**: new read-only `pull_status` catalog/CLI/MCP
  operation (`nod sync pull-status`); `sync_status` includes rollout/pull
  state; daemon status exposes optional worker/rollout/pull snapshots plus
  `workers`; daemon JSON and Prometheus metrics add permit/rollout counters
  (`nod_permits_*_total`, `nod_rollout_*_total`); events
  `gitops_permit_sent|accepted|rejected|executed` and
  `rollout_resumed|reset`; `nod sync`/`daemon`/`sync status`/`pull-status`
  accept `--node-config` and `sync`/`daemon` accept `--builder`; catalog was
  52 operations (51 MCP tools, 24 read-only; historical — after Distributed
  Build it is 58/57/29 with 17 streaming) with schema snapshots regenerated
  (including protocol `gitops_permit`/`gitops_permit_ack`).
- **Verification additions**: `vm-gitops-build` (five-VM pool fan-out,
  fallback, pinned source provisioning, direct artifact distribution and trust
  refusal) and `vm-gitops-pull` (two-VM signed permit delivery, target policy
  denial, offline retry with newer epoch/sequence, artifact verification,
  activation/health polling and persisted state); module-eval fixtures for
  runtime-only, GitOps, pull and provider-loop hosts; unit/integration/property
  tests for plan/hash determinism, placement/fallback, distribution, rollout
  resume/reset, federation/cross-scope, protocol messages, permit verification,
  pull worker and coordinator flows. See
  [docs/verification-matrix.md](docs/verification-matrix.md).

#### Breaking changes and migration

- **`nod daemon` is the node runtime**: starting `nod daemon` without a GitOps
  scope/config runs runtime-only; it no longer requires or automatically
  declares a GitOps scope. A GitOps worker requires a matching declared
  `node.gitops` scope and a flake path; a manual CLI scope without a declared
  scope fails `ownership.scope_mismatch`.
- **GitOps configuration moved to node config**: `options.nod.daemon` no
  longer carries GitOps/sync/selection fields, provider reconcile
  (`reconcileProviders`) or canary flags on the unit; use
  `options.nod.node.gitops` (including `build`/`pull`/canary), and
  `options.nod.node.providers.reconcile`. No legacy aliases are accepted.
- **Locks split**: runtime daemons hold `shared/runtime.lock`; GitOps
  writers/one-shot apply/sync hold `shared/sync.lock`. `DaemonEndpointConfig`
  carries only `enable`/`socket`; GitOps scope derives from `node.gitops`.
- **Strict GitOps validation**: empty `[gitops]`, `all`+`targets`, mixed
  `"all"` targets, invalid pool selectors/actions, missing `desired.gitops` or
  missing pull authority/artifacts/capabilities fail configuration instead of
  being ignored.
- **New state documents**: coordinator `shared/gitops-rollout.json` and target
  private `private/pull-permits.json` (schema v1) are written by new rollouts;
  no migration from pre-4.x/placeholder state is provided.

#### Known limits and deferrals

- **No consensus or multi-writer coordination**: single writer per
  `(repo, branch, scope)` is declared `node.gitops` scope + ownership preflight
  + GitOps lock/epochs; multiple controllers are supported only with disjoint
  normalized scopes (no leader election, CRDT or raft).
- **One Nix closure was not split across multiple builders in GitOps 2.0**:
  fan-out was across closures, build groups and builders (Nix parallelizes
  within a closure) and there was no Nix remote-store protocol over Iroh.
  *Amended by Distributed Build below*: a closure's derivation DAG can now be
  built across builders through the generic graph protocol; one atomic step
  is still not split and no Nix remote-store wire protocol is added.
- **Artifact plane only for GitOps**: closure/source distribution uses
  `store.serve`/`store.pull` and artifact trust/signatures; cache Tier-2
  integration is not part of GitOps artifact transfer.
- **Pull targets need config/capabilities**: `[authority]`, artifacts enabled,
  `desired.gitops`, action capabilities, and target-side policy grants for the
  permit signer; trust/source checks fail closed.
- **Verification limits**: daemon permit/rollout counters are exposed in JSON
  and Prometheus (`nod_*_total`) plus events; VM checks do not cover a full Git
  remote sync cycle or canary promotion gates (in-process tests) and remain
  offline/direct-Iroh without public relays or real cloud S3.
- **Nixfiles adaptation**: consuming Nixfiles migration to `nod.node.gitops`
  and runtime-only/worker module options is in progress as a consumer follow-up
  outside this repository.

### Distributed Build (D0–D4)

Distributed build turns one pinned closure into a deterministic,
build-system-agnostic `BuildGraph` and builds its independent steps across a
configured builder pool using signed leases/fencing, verified artifact
transfer, policy/trust/verification and crash-safe campaign state. No new
binaries, transports or inbound listeners are added; everything is controlled
through the single `nod` CLI/catalog/MCP and node config/module.

#### Highlights

- **Graph, plan and adapter SPI**: open `BuildSystemDescriptor`/adapter
  registry with `BuildPlannerPort`/`BuildStepExecutorPort`/
  `BuildStepVerifierPort`; content-addressed `BuildGraph`/steps/opaque action
  envelopes/evidence/canonical digests; deterministic `BuildPlan` and
  `sha256:` `plan_hash` over source/adapter/graph/targets/verification/pool/
  candidates/trust/authority/limits (excluding timestamps/live load/
  assignments); deterministic `off`/`auto`/`required` mode with typed fallback
  rules; Nix adapter planner (IFD detection with
  `allow-import-from-derivation=false` + `eval-cache=false`, pure-only
  evaluation, explicit CA/dynamic/impure/FOD/feature/multi-output
  classification), local sandbox executor (per-output artifacts/evidence,
  canonical NAR digests, explicit GC-root lease/release, leaves final closure
  in local store) and verifier. A second non-Nix test adapter proves the SPI
  and a vendor-isolation guard keeps Nix specifics out of
  `nod-domain`/`nod-application`.
- **Protocol, leases, fencing and workers**: optional node-protocol feature
  `build-graph-v1` with signed `BuildLease`/`BuildLeaseAck`, `BuildClaim`,
  `BuildProgress`, `BuildCancel`, `BuildStepResult`/`BuildStepResultAck`
  (distinct wire tags from legacy `build_request`/`build_result`), canonical
  bounds/schemas, typed `capability.version_mismatch` refusal and no silent
  downgrade. Coordinator campaign authority/epoch/sequence/fencing,
  deterministic scheduler/candidate selection/batching/cache presence/
  failover/retry/resume/epoch takeover; builder worker admission with slots,
  disk preflight, duplicate/replay/stale fencing/cancel handling, write-ahead
  private state and idempotent unacked result resend; outbound pull/claim
  mode without an inbound listener; atomic campaign state + per-campaign
  lock + private builder state.
- **Verification modes and `RebuildVerify`**: closed policy
  `TrustedBuilder`/`ContentAddressed`/`RebuildVerify` with policy strengthening
  only; explicit trusted builder ids/evidence/provenance; content-addressed
  expected identities (FOD on Lix; CA unsupported typed); `RebuildVerify`
  requires explicit adapter/step metadata (Nix `rebuild_verify_names` opt-in
  or fixed-output `ContentAddressed`; never inferred), an independent second
  eligible builder, remote payload/manifest verification and exact equality of
  canonical content/NAR digests (never timestamped `manifest_hash`); mismatch/
  tamper/missing metadata/builder fails typed and quarantines without
  activation; persisted rebuild state/resume validation.
- **Federation and shared builders**: explicit `[build].coordinator_quotas`
  grants/quotas with authoritative local admission, fail-closed unlisted
  coordinator, global slot ceiling, one-slot idle-coordinator fairness
  reservation, no double booking/oversubscription/consensus, shared capacity
  without rollout authority; disjoint deployment scopes unchanged.
- **GitOps integration**: `[gitops.build].distributed` (`off|auto|required`,
  default `off`) and `verification`; deterministic per-target
  `GitOpsDistributedBuild` embedded in `GitOpsPlan`/plan hash/approval binding;
  apply recomputes/verifies summary before build/transfer/activation; `auto`
  fallback limited to trusted-builder; verified outputs convert to G2/G3
  `RealizedClosure` distribution/pull-permit/rollout provenance; `off` omits
  the field and keeps existing plan hashes unchanged.
- **CLI, catalog, MCP and module**: `nod build` adds `--distributed`, `--plan`,
  `--status`, `--cancel`, `--campaign`, `--verification`, `--node-config`,
  `--adapter`, `--pool`, `--approval-id` and `--reason`; catalog/MCP adds
  `build_plan` (read-only streaming preview), `build_status`, `build_cancel`
  (destructive/open approval), `build_builders`, `build_queue`, `build_leases`
  (catalog 58 operations, 57 MCP tools, 29 read-only, 17 streaming); strict
  `[build]` node config and `nod.node.build` module mirror (distinct from the
  per-host flake `options.nod.build`) appending `build.execute`/`store.serve`/
  `store.pull` with assertions and module-eval fixtures; `nod build
  --node-config` and artifact CLI state-root binding fixed; daemon
  status/metrics/events expose build worker/campaign/slot/queue fields,
  lifecycle events, `nod_build_*` Prometheus counters/gauges and per-campaign/
  step/builder usage; signed audit operation `build`.
- **D4 hardening, proof and benchmarks**: failure-injection/crash-consistency
  matrices (corrupt/cross-schema state, coordinator crash/resume/takeover,
  builder restart/save-failure rollback, duplicate/lost results, cancel
  races, policy reload denial, input/output/verifier corruption, disk/quota/
  GC-root/transport failures, wrong-peer/wrong-target admission), campaign
  retention pruning on new campaign creation (terminal age/boundary,
  active/recent/missing-timestamp/future/locked retention, idempotent re-run
  and cleanup failure logged without blocking start), domain
  property/model tests, protocol codec/fuzz/feature-hardening tests, second
  non-Nix adapter proof, ignored release benchmark baseline
  (`docs/performance/distributed-build-benchmark.md`), and real-Nix VM checks
  `vm-gitops-distributed` and `vm-gitops-federation`.

#### Configuration, protocol and state additions

- `[build]`: `adapters`, `slots`, `lease_ttl_secs`,
  `lease_renew_interval_secs`, `max_parallel`, `max_retries`,
  `step_timeout_secs`, `min_free_bytes`, `campaign_retention_secs` (on new
  campaign creation, terminal campaigns whose `updated_at.or(started_at)` is
  strictly older than this window are pruned fail-closed; active/recent/
  boundary/missing/future/locked campaigns and the id being created are
  retained; no periodic background pruner), `pull_mode`,
  `default_verification`, `batching`, `coordinator_quotas`,
  `platforms`, `features`, `adapter_settings`; builder role validation requires
  `build.execute`, adapters, artifacts and `store.serve`.
- `[gitops.build]`: `distributed`, `verification`.
- State: `<state>/shared/build-campaigns/<campaign-id>.json` + lock (`0660`,
  schema v1), `<state>/private/build/state.json` (`0600`, schema v1),
  `<state>/shared/build-artifacts/{graphs,blobs}`; GC-root lease/release port.
- Protocol: optional `build-graph-v1` feature; new protocol schemas under
  `docs/reference/schemas/protocol/` and operation schemas under
  `docs/reference/schemas/`.

- **Campaign retention**: creating a new campaign in `start_campaign` prunes
  persisted terminal campaigns (`completed`/`failed`/`cancelled`) whose
  `updated_at.or(started_at)` is strictly older than `[build].campaign_retention_secs`
  using per-campaign locks where configured; active phases, recent/at-boundary
  terminal campaigns, missing/future timestamps, the campaign id being created
  and busy-locked campaigns are retained fail-closed; already-deleted
  documents are ignored; cleanup errors are logged via `warn` without blocking
  creation. No pruning runs on resume/load, status reads or every tick; there
  is no periodic background pruner.

#### Breaking changes and migration

- **New strict `[build]` node config**: old daemons reading a new `node.toml`
  containing `[build]` fail closed via `deny_unknown_fields`; upgrade/deploy
  the daemon and node config in a compatible order.
- **Default package `doCheck = false`**: `nix build .#default` builds the
  release binary only; run the full test suite via
  `cargo test --no-fail-fast --offline` and the VM checks via
  `nix flake check` (see verification matrix).
- **No silent verification downgrade**: `gitops.build.verification` non-default
  with `distributed = "off"` is rejected; `auto` fallback only for
  trusted-builder policy; unsupported adapter/verification combinations fail
  typed.
- **New state documents only**: build campaign/builder state and artifact
  graphs/blobs use the paths above with schema v1; no migration from legacy/
  placeholder state is provided. Existing `off` GitOps plans/hashes,
  single-builder builds and artifact formats are unchanged.
- **Expanded machine surface**: catalog 58 operations (57 MCP tools, 29
  read-only, 17 streaming); schema snapshots regenerated for both suites.

#### Known limits

- No splitting one atomic step/derivation across machines and no Nix
  remote-store/daemon wire protocol over Iroh; no straggler speculation (only
  intentional `RebuildVerify` second execution).
- No consensus/leader election/CRDT/global fair-share scheduler; one campaign
  authority, static builder grants/quotas and a local one-slot fairness
  reservation; shared builders never grant rollout authority.
- Lix 2.95.x rejects CA/dynamic/impure derivations; CppNix fixtures remain a
  CI/future constraint and unsupported shapes fail typed. `RebuildVerify`
  requires explicit adapter/step metadata and two distinct eligible builders.
- Campaign GC-root release is best-effort (logged failure; roots may remain
  for manual cleanup). `[build].campaign_retention_secs` pruning is enforced
  only when a new campaign is created: persisted terminal campaigns
  (`completed`/`failed`/`cancelled`) strictly older than the window are
  deleted under per-campaign locks; active/recent/at-boundary/missing-timestamp/
  future/locked campaigns and the id being created are retained fail-closed,
  already-deleted documents are ignored, and cleanup errors are logged without
  blocking creation. No pruning runs on resume/load, status reads or ticks,
  and there is no periodic background pruner. Release benchmarks are
  single-host loopback baselines using a mock/non-Nix
  campaign and trivial Nix fixtures; batched comparison used larger slot/
  max_parallel capacity as documented, so only lease counts isolate batching.
  No WAN/public relay, real cloud S3, production SaaS/gateway or public DHT
  is claimed.

### Verification

Coverage is tracked in [docs/verification-matrix.md](docs/verification-matrix.md).
GitOps 2.0 adds the GitOps rows, module-eval runtime/worker fixtures,
`vm-gitops-build`, `vm-gitops-pull`, catalog/CLI/MCP/daemon tests and
regenerated main/protocol schema snapshots; Distributed Build adds D4
hardening/property/fuzz/agnosticism/benchmarks and the real multi-node checks
`vm-gitops-distributed` and `vm-gitops-federation`. Verified at the 5.0.0
release commit (2026-12-26) on Linux x86_64 with the Nix development shell and
optimized release package build:

- `nix develop -c cargo fmt --all -- --check` — passed.
- `nix develop -c cargo clippy --all-targets --offline -- -D warnings` — passed.
- `nix develop -c cargo test --no-fail-fast --offline` — **1462 passed, 0 failed,
  13 ignored** (including the three campaign-retention tests); the 5 ignored
  release benchmarks (`cargo test --release -p nod-infrastructure --test
  build_benchmark -- --ignored --nocapture`) passed separately and are
  recorded in
  [distributed-build-benchmark.md](docs/performance/distributed-build-benchmark.md).
  The 13 ignored tests include the manual release/cache benchmarks and
  Nix/network-gated suites; their commands are documented in the benchmark and
  test files.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files.
- `nix build .#default --no-link --print-out-paths` — produced
  `...-nod-5.0.0` (release binary with `doCheck = false`); `bin/nod --version`
  reports `nod 5.0.0`.
- `nix flake check` — all 14 checks passed: `providers`, `module-eval` and the
  12 offline NixOS VM checks (`vm-daemon`, `vm-fleet`, `vm-gitops-build`,
  `vm-gitops-pull`, `vm-gitops-distributed`, `vm-gitops-federation`,
  `vm-artifacts`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
  `vm-cache-build`, `vm-cache-fleet`).

## 4.0.0 — 2026-12-24

`nod` 4.0.0 is the first public release of the universal Nix orchestration and
deployment engine. `nod` (I1–I10) is complete as a single Rust binary and
workspace: it evaluates and builds NixOS closures through capability-routed
nodes, transfers content-addressed artifacts and cache closures over Iroh,
deploys and rolls back fleets under a target-side lock, serves a standard Nix
binary-cache frontend and an Iroh-native peer mesh, and exposes one typed
operation catalog to the CLI, MCP server and daemon control socket.

The major version reflects the completed move to an Iroh-only node transport,
SSH-free execution, removal of legacy config/role/state modes and the strict
no-backward-compatibility contract for the 4.x line.

### Highlights

- **Iroh-native node protocol and transport**: `nod-node/1` canonical framing,
  version/feature negotiation, replay-protected Ed25519 handshake, bounded
  streams/in-flight limits, safe cancellation and idempotency journal, carried
  over Iroh QUIC (`nod-iroh:v1` tickets, NodeId identity, direct/LAN paths,
  configured/self-hosted relays with TLS roots and failover) plus an optional
  outbound mTLS/HTTP2 TLS fallback gateway. No public discovery/DHT/mDNS, no
  SSH, and no inbound TCP listener except the opt-in HTTP cache frontend.
- **SSH-free capability-routed execution**: node capabilities (`exec.eval`,
  `exec.build`, `exec.activate`, `exec.rollback`, `exec.health`, `exec.probe`,
  `exec.status`, `exec.generations`, `exec.store`, `exec.events`, `store.*`,
  `git.sync`, `source.import`, `provider.run`, optional argv-only
  `exec.command`, and `coordinate.*`) are advertised, policy-checked and routed
  through one catalog. Evaluate-once build semantics resolve closures without
  building, deployments realize only the drift set per builder group, and
  explicit build placement follows `--builder` > `.nod.toml` `build_host` >
  flake `config.nod.build.buildHost` > target `exec.build` > local.
- **Fleet lifecycle and governance**: `switch`, `test`, `boot`, `build`, `plan`,
  `diff`, `drift`, `rollback`, canary/batch rollouts, DAG dependency waves,
  canary gates, maintenance windows and health verdicts, serialized on the
  target by `/run/nod/deploy.lock`. Ed25519 identity/enrollment/rotation/
  revocation, trust anchors and tenant/trust-domain binding, signed requests/
  delegation grants/approval assertions, single-use daemon-mediated approvals,
  policy composition (system + local + signed platform layers) with atomic
  fail-closed reload, per-agent credentials (`nod agent ...`, `agent:` actors,
  `NOD_AGENT_TOKEN`), signed Ed25519 SHA-256 hash-chained audit with head
  anchor, and bounded acknowledged audit forwarding (`[audit.forward]`).
- **Coordinator worker library and harness**: node registry/presence, offline
  desired-state queue, lease/conflict tracking, fleet capability routing,
  audit collection, artifact/secret test ports, persisted snapshots observed
  through `nod coordinator status|nodes|queue|leases`, and an in-repo
  Iroh/TLS harness for direct and customer-gateway topologies.
- **Open capability model and hexagonal workspace**: pure `nod-domain`,
  `nod-application`, `nod-infrastructure`, `nod-protocol`, `nod-node`,
  `nod-engine`, `nod-coordinator` and `nod-testkit` crates behind the single
  `nod` binary. Open validated taxonomies for capabilities, roles/labels/tags,
  secret backends, providers, formats, templates and artifact kinds/transports;
  generic provider protocol with JSON Schema settings validation and HTTP
  provider package outputs (`nod-provider-http`, `nod-provider-cloudflare`,
  `nod-provider-authentik`, `nod-provider-example` at 0.1.0).
- **Machine interface**: one catalog of 51 operations, one JSON envelope
  contract with deterministic exit codes 0–4 and committed JSON Schema
  snapshots; MCP exposes 50 tools (all except `capabilities_list`) and 23
  read-only tools under `--read-only`; resources `nod://guide` and
  `nod://capabilities`; streaming events/metrics; durable event journal and
  notification hook; optional TUI Daemon pane.
- **Artifacts and store**: canonical signed manifests, BLAKE3 content-addressed
  chunking, `iroh-blobs` transfer with bounded parallel pulls, resume after
  partial failure, Nix store export/import adapters, Nix-signature and closure
  verification, disk-space preflight, GC roots and explicit serving
  allowlists.
- **Self-hosted namespace cache and peer mesh (I10)**: FastCDC/BLAKE3 chunk
  store with embedded rebuildable redb index, canonical manifests and Nix
  narinfo, zstd/none variants, local sharded storage and optional
  S3-compatible object storage (conditional writes, ETag/size checks, retries,
  multipart, read-your-writes checks, typed errors), opt-in Nix-compatible
  HTTP binary-cache read/write frontend, trust/conflict/proof-of-possession
  policy, signing-key rotation/retirement/revocation, pins, closure-aware GC,
  export/delete/index rebuild. Peer tiers: Tier 0 on-demand local-store serving
  under temporary GC-root leases (zero persistent copies), bounded Tier 1
  staging, optional bounded evictable Tier 1b peer cache (no pins), and
  retained Tier 2 cache nodes. Includes explicit peer grants, namespace
  scoping, source selection with fallback/quarantine, coordinator/configured
  TTL availability hints, earlier-wave/previous-generation seeding, explicit
  `cache prefetch`/`cache fetch`, policy-gated `exec.build` build-through with
  trusted builders, failure-injection/property/model/fuzz tests,
  non-destructive `cache scrub`, approval-gated `cache repair` with periodic
  daemon scrub, and cache/HTTP-vs-native/Iroh benchmarks.

### Breaking changes and migration

There are no compatibility shims, migration commands or legacy aliases in
4.x; deployments using earlier pre-release/private configurations must rewrite
them to the current strict schemas and state layout.

- **SSH transport removed**: there is no SSH deployer/health/store adapter,
  remote shell, `nod ssh`/`nod repl`, `nix copy --to ssh://`, `ssh://` or
  `git+ssh://` store URI, or `nod bootstrap`/`nixos-anywhere`/`disko`
  provisioning path. Remote communication is the nod node protocol over Iroh
  with an optional outbound TLS gateway fallback; restore/bootstrap/enrollment
  material delivery remains external/out-of-band.
- **Legacy execution/config modes removed**: agentless/remote-script execution,
  fixed host-role enums, legacy snake_case/alias config fields and `nod.toml`
  project files are rejected. Project configuration is `.nod.toml` only; node
  configuration TOML and the generated NixOS module options are strict and
  unknown fields fail. Host `roles` are open string metadata presets only and
  grant no capabilities.
- **Single current state layout**: the root state directory uses one current
  layout (`0750` root, `private/` `0700`/`0600` files including approval store
  v3, `agents.json` v1 and signed audit files, `shared/` `2770`/`0660`). Legacy
  root-level state/approval files are rejected, not imported.
- **Build/evaluate semantics**: inspection resolves declared closures without
  building and deployment realizes only drift; batched `exec.build` request/
  response and evaluate-once routing expect compatible `nod` binary versions
  across deployment nodes. Plan coordinated upgrades rather than relying on
  cross-version compatibility shims.
- **HTTP cache listener**: the Nix binary-cache frontend (`[cache.http]`) is
  plain HTTP, disabled by default and the only opt-in inbound TCP listener;
  put it behind a TLS-terminating reverse proxy for remote use. Cache
  TLS/mTLS termination and xz/bzip2 codecs are not built in.
- **Reference documentation**: start with the [README Installation section](README.md#installation),
  [agent guide](docs/agent-guide.md), [configuration reference](docs/reference/configuration.md)
  and [cache operations guide](docs/operations/cache.md).

### Verification

Verified at the 4.0.0 release commit (2026-12-24) on Linux x86_64 with the Nix
development shell and optimized release package build:

- `nix develop -c cargo fmt --all -- --check` — passed.
- `nix develop -c cargo clippy --all-targets --offline -- -D warnings` — passed.
- `nix develop -c cargo test --no-fail-fast --offline` — **1251 passed, 0 failed, 8 ignored** manual/performance benchmarks.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files.
- `nix build .#default --no-link --print-out-paths` — produced `...-nod-4.0.0`;
  `bin/nod --version` reports `nod 4.0.0`.
- `nix flake check` — all checks passed: `providers`, `module-eval`, and eight
  offline NixOS VM checks (`vm-daemon`, `vm-fleet`, `vm-artifacts`,
  `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`,
  `vm-cache-fleet`).

The ignored release benchmark harnesses and recorded loopback baselines are
documented in [docs/performance/iroh-baseline.md](docs/performance/iroh-baseline.md)
and [docs/performance/cache-benchmark.md](docs/performance/cache-benchmark.md).
Verification coverage and explicit gaps are tracked in
[docs/verification-matrix.md](docs/verification-matrix.md).

### Known limits and deferrals

- **Cache transport/codecs**: no built-in cache TLS/mTLS termination (use a
  reverse proxy); compression supports `zstd` and `none` only (no xz/bzip2).
- **Storage semantics**: optional S3-compatible storage is conformance-tested
  against a deterministic offline S3 test server, not real cloud services. The
  namespace index is single-writer per namespace and rebuildable from stored
  objects; no multi-writer S3 coordination/linearizability is claimed.
- **Peer/discovery scope**: explicit peers/relays only; no public discovery,
  DHT or mDNS, no fleet-wide replication (only explicit prefetch/fetch/
  transfer), and no WAN/public-relay benchmarks in the gate.
- **Testing scope**: no cargo-fuzz workspace or long soak/leak campaign in the
  normal gate; deterministic property/model/fuzz harnesses and ignored manual
  benchmarks cover those entry points instead.
- **Operational scope**: TLS fallback and coordinator/gateway checks use the
  in-repo `nod-test-harness` loopback gateway, not a production gateway
  service; runtime installation, enrollment-token delivery and rescue of
  unreachable machines remain external operator workflows.
- **Product scope**: no hosted multi-tenant SaaS control plane (API/UI/OIDC/
  SSO/SCIM/RBAC, billing/quotas, hosted gateway/relay, hosted artifact/build
  service, secret vault, policy-signing service or databases) is included;
  core remains vendor- and SaaS-agnostic and exposes generic ports/worker
  libraries for future separate services.

### Installation

See [README.md](README.md#installation) for `nix run`, `nix profile install`,
`nix build`, the flake input/NixOS module snippet and separate provider package
outputs. Releases are tagged `v4.x` and published from the
`fleischerdesign/nod` repository.
