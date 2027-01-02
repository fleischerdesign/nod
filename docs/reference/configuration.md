# nod — Configuration and Contract Reference

This reference summarizes the current configuration schemas, on-disk state,
operation surfaces and schema snapshots. The Rust types and generated JSON
Schema snapshots are authoritative; the operational contract for agents is
[`docs/agent-guide.md`](../agent-guide.md).

## Schema snapshots

| File | Source type |
|---|---|
| `docs/reference/schemas/node-config.schema.json` | `nod_domain::node_config::NodeConfig` (strict node TOML) |
| `docs/reference/schemas/node-descriptor.schema.json` | `nod_domain::capability::NodeDescriptor` |
| `docs/reference/schemas/node-capability-descriptor.schema.json` | `nod_domain::capability::CapabilityDescriptor` |
| `docs/reference/schemas/<operation>_{input,output}.json` | catalog operation DTOs and `Envelope<Output>` (including `build_plan`, `build_status`, `build_cancel`, `build_builders`, `build_queue`, `build_leases`) |
| `docs/reference/schemas/protocol/` | `nod-protocol` message/envelope schemas (including `build_lease`, `build_lease_ack`, `build_claim`, `build_progress`, `build_cancel`, `build_step_result`, `build_step_result_ack`) |

Regenerate after DTO changes with:

```bash
UPDATE_SCHEMAS=1 cargo test --test schema_snapshots
```

The schema snapshot test fails if a committed file differs from the generated
schema. CFG-2 added committed snapshots for `config_check` and
`config_explain` inputs/outputs; CFG-3 adds
`config_propose.{input,output}.json`, extends `config_check` schemas
(`depth`, per-system `attribution`/`full_system`, `closure_timeout_secs`) and
`config_explain.output.json`; `capabilities_list.output.json` gains the
additive `config` group and the operation ids when the gate is enabled.
CFG-4a adds `config_init.{input,output}.json`,
`config_commit.{input,output}.json`, `config_freeze.{input,output}.json`,
`config_export.{input,output}.json`, adds `undo` to
`config_propose.input.json` and `evidence`/`undo_of` to
`config_propose.output.json`, and updates `capabilities_list.output.json`;
all other existing operation schemas stay unchanged. CFG-4b updates
`config_propose.{input,output}.json` (module/elements/keys/selector/freeze/
confirm_fallout/refresh, fallout/drift/selector_resolutions),
`config_init.input.json` (`upgrade`), `config_check.output.json` (`drift`) and
`config_propose.output.json` (v2 loader versions/package/exclusion fields);
catalog ids, counts and `capabilities_list.output.json` stay unchanged.

## Project configuration (`.nod.toml`)

Only `.nod.toml` is discovered, bottom-up from the invocation/flake root. The
TOML schema is strict (`deny_unknown_fields`); legacy `nod.toml`, `[nod]`
sections, SSH fields and snake_case aliases for the camelCase Nix `NodConfig`
are not accepted.

| Section | Fields |
|---|---|
| `[defaults]` | optional `flake` and `policy` paths (relative to the config file directory) |
| `[fleet]` | optional `description`, `build`, `rollout`, `health_checks`, `hooks` defaults |
| `[hosts.<name>]` | optional `peer_endpoint`, `node_id`, `expected_capabilities`, `description`, `roles`, `tags`, `availability` (`always-on` default or `intermittent`; ADR-090), `build`, `rollout`, `health_checks`, `hooks` |
| `[integrations.<name>]` | required `command` (provider adapter executable); optional `settings`, `desired`, `apply`, `interval_secs`, `timeout_secs`, `order`, `env`, `env_files`, `policy`, `depends_on`, `failure_policy` (`abort` default or `continue`), `runs_on` (hostname placement); retired `[providers.<name>]` is rejected naming `integrations` |
| `[secrets.backends.<id>]` | optional `detection_paths`, `secret_globs`, `check_command`, `rekey_command`, `env`, `settings` |
| `[runtime]` | optional `flake`, `state_dir`, `log`, `json` |
| `[config_layer]` | Configuration-layer gate (CFG-2/CFG-3/CFG-4): `enabled` (default `false`), optional `intents_dir` (relative path, default `nod/intents`; absolute paths, `..` and dot-only paths are rejected; unknown keys are config errors), optional `apply_gate` (`"off"` default, `"required"`; CFG-4c plan-hash-bound apply gate; never written by nod). This is the only contract gate; there is no NodeConfig or NixOS module option that enables it. CFG-3 writes require layout v1 `intents_dir = "nod/intents"`. |

Granular `build`/`rollout`/`health_checks`/`hooks` keys mirror the NixOS
`options.nod.*` surface (camelCase in flake `config.nod` metadata and
snake_case in `.nod.toml`), including `buildHost`/`substituters`/
`trustedPublicKeys`/`evalFlags`/`showTrace`/`impure`, `rollout.priority`/
`action`/`autoRollback`/`reboot`/`magicRollback`/
`magicRollbackTimeoutSecs`/`dependsOn`, health systemd/TCP/HTTP/custom probes,
and pre/post switch hooks. `roles` is an open list of validated strings;
`dependsOn` is camelCase in `NodConfig` and `depends_on` in the `.nod.toml`
adapter, without aliases. `availability` is a closed host-profile enum
(`always-on` default for servers, `intermittent` for laptops/desktops that
sleep); the config store applies `[hosts.<name>]` overrides (including
`availability`) on sync/reconciler, rollback, `sync status --drift` and
startup self-check discovery through one shared helper. Verification excuses
absence only for `intermittent` hosts; always-on offline/missing/stale hosts
and any observed defect block verification and rollback verification (ADR-090).
`gone_after_secs` remains only a status label and probe-memory threshold.

### Configuration layer (`[config_layer]`, CFG-2 read-only, CFG-3 greenfield intents, CFG-4a/4b/4c/4d existing-repository intents)

CFG-2 adds two read-only operations, `config_check` and `config_explain`,
CFG-3 adds the state-changing `config_propose` operation and full-depth
`config_check --full`, and CFG-4a adds `config_init`, `config_commit`,
`config_freeze` (state-changing) and `config_export` (read-only), CFG-4b
extends the same commands with schema v2/loader v2 changes, and CFG-4c adds
`config_gate` and `config_handover` plus adopt/release/detach/gate CLI and
`export --intent`, all gated off by default behind the strict `.nod.toml`
section:

```toml
[config_layer]
enabled = true                  # default false
intents_dir = "nod/intents"     # optional; relative, non-empty, no `..`
apply_gate = "off"              # optional: "off" (default) or "required"
```

`intents_dir` is the ownership prefix used to classify definitions as nod-owned
against hand-written Nix; no path is hardcoded in domain or application code.
With the flag off, `nod config check`/`explain` and the CFG-3 commands return
`config.feature_disabled` (exit 2) before any evaluation or write, and the
catalog/MCP surface omits the configuration operations (default surface is 69
catalog operations, 67 MCP tools and 35 read-only tools; enabling adds
`config_check`, `config_explain` and `config_export` as read-only MCP tools
plus `config_propose`, `config_init`, `config_commit` and `config_freeze` as
state-changing CLI/catalog-only operations; CFG-4c adds `config_gate` and
`config_handover` as state-changing CLI/catalog-only operations: 78 catalog
operations, 70 MCP tools and 38 read-only tools). `nod config` bare and `nod check` (the
repository quality gate) are unchanged. There is no CLI flag, environment variable, JSON
input field or NixOS module/NodeConfig key that enables the configuration
layer.

CLI (under the existing `nod config` command):

```text
nod config check [--flake PATH] [--base REV] [--on SYSTEM] [--path OPTION]...
                 [--surface ID] [--raw] [--full [--brings]
                 [--compare-alternatives]]
nod config explain <OPTION> [--flake PATH] [--base REV] [--on SYSTEM]
                  [--surface ID] [--raw]
nod config set|add|override <OPTION> <JSON|--str VALUE> --on SYSTEM...
                  --reason TEXT [--id ID] [--order N] [--dry-run]
                  [--flake PATH] [--surface ID]
nod config retract <ID> --reason TEXT [--dry-run] [--flake PATH]
                  [--surface ID]
nod config propose --file FILE [--dry-run] [--flake PATH] [--surface ID]
nod config set|add|override ... --commit [--branch [NAME]]
nod config retract <ID> --reason TEXT [--commit [--branch [NAME]]]
nod config propose --file FILE [--commit [--branch [NAME]]]
nod config init [--verify] [--base REV] [--dry-run] [--flake PATH]
nod config commit [--proposal DIGEST] [--branch [NAME]] [--message TEXT]
                  [--reprove] [--flake PATH]
nod config undo [REV] --reason TEXT [--dry-run] [--flake PATH]
nod config export [--system SYSTEM] [--intent ID...] [--out PATH] [--force]
                  [--flake PATH]
nod config freeze --reason TEXT [--dry-run] [--flake PATH]
nod config adopt <OPTION> (--on SYSTEM... | --all | --tag TAG | --role ROLE)
                  --reason TEXT [--dry-run] [--commit [--branch [NAME]]]
                  [--flake PATH] [--surface ID]
nod config release <ID>... --patch FILE --reason TEXT [--dry-run] [--commit]
                  [--flake PATH]
nod config detach <ID>... [--patch FILE] --reason TEXT [--dry-run] [--commit]
                  [--flake PATH]
nod config gate --base REV [--revision REV] [--accept-cross-system SYSTEM...]
                  [--accept-drift] [--flake PATH]
```

`--commit [--branch]` on `set|add|override|retract|propose` runs the proposal
and then `config_commit` as two operations with two independent policy
authorizations; `--commit` is invalid with `--dry-run` and `--branch` requires
`--commit`. The omitted `--branch` value creates `nod/<12 hex proposal
digest>`; omitting `--branch` commits to the current branch.

`nod init --template device-container` (or `nix flake init -t
<nod>#device-container`) creates a greenfield layout-v1 repository with an
anchor in `flake.nix`, the canonical loader at `nod/loader.nix`,
`nod/intents/.gitkeep`, a starter host and `.nod.toml [config_layer] enabled =
true`.

`config_check` compares the base Git commit (default `HEAD`, resolved with
`<rev>^{commit}`, no implicit merge-base, no fetch) with the candidate working
tree (tracked/staged edits only; untracked files are counted but never
included) on the NixOS flake surface. A clean tree at the same commit as
`--base` returns `status: no_changes` without evaluating options. The input
carries `depth` (`interactive` default preserves CFG-2 behavior; `full` runs
the CFG-3 proof levels below). Base snapshots
must be pinned/materializable through the read-only snapshot path; failures
are `config.base_unavailable` (exit 2), never a fallback to evaluating the
checkout as base. Every Nix invocation passes `--no-update-lock-file`,
`--no-write-lock-file`, pure evaluation and `allow-import-from-derivation
false`; `--impure` and `--accept-flake-config` are never passed, lock files
are never written/repaired, no build/activation/daemon/state/cache/audit side
effect occurs, and per-query/per-operation timeouts (120 s/600 s), concurrency
2, and a 16,384-byte raw detail cap are recorded in the report limits.

`config_explain` explains one exact option path (dot-separated CLI segments
with optional JSON-quoted segments, or a JSON segment array) or a value path
below a freeform/`attrsOf` leaf (longest declared prefix with
`value_paths_allowed = true`), showing descriptor metadata, effective value,
definitions/priorities/origins waterfall, reach across all discovered systems
(`defined_on`, `effective_on`, `not_evaluated`), and optional paired states
only when `--base` is supplied. Unknown exact paths return
`config.option_not_found` (exit 2) with `{path, system?}` details; there are no
fuzzy suggestions and `config.ambiguous_option` is reserved/never emitted.
Unsupported surfaces (`home-manager`, `nix-darwin`, non-flake expressions,
flake outputs/devshells, hidden systems) return `config.unsupported_surface`
(exit 3) or are listed as coverage limitations; only the `nixos` flake adapter
is registered in CFG-2. Every discovered system is reported, including systems
that fail evaluation (`not_evaluated`), and missing origin metadata produces
`origin_unavailable` instead of guessed files/priorities.

Proof levels in CFG-2: level 0 schema/syntax + read-only lock preflight; level
1 structural marker only when the surface supports it and the marker option is
present (absent → `not_evaluated(no_anchor)`; unreadable minimal intent scan →
`not_evaluated(intent_schema_deferred)`); level 2 paired base/candidate values
and definition metadata (`effective_sole`, `effective_merged`,
`effective_default`, `already_set`, `overrules_hand`, `shadowed`,
`conflicting`, `invalid`, `unprovable`); I2 target-path isolation only with an
explicit `--on` scope (`not_evaluated(no_explicit_scope)` otherwise);
I3 closure proof and level 4 full systems are `not_evaluated` with deferred
reasons and excluded from the overall status in interactive (default) mode;
`--full` evaluates them for CFG-3. Base-view capability is part of the port
contract; the NixOS adapter reports `base_view: true` (CFG-3 A7) and disables
the loader through `extendModules` when the anchor exposes
`nod.intents.enable` (otherwise the base view falls back to the candidate),
retiring the CFG-2 `hand_under_override_unverified` residual on anchors with
the loader option. A paired base evaluation failure keeps candidate
observations visible and marks paired states
`unprovable(base_evaluation_failed)`. Raw detail is
opt-in (`--raw`) and redacted before leaving infrastructure (configured
`[secrets.backends.<id>].secret_globs` plus conservative credential/token/
private-key/password/URL-userinfo patterns); redaction failure fails closed
(`config.secret_redaction_failed`, exit 3 for explain) and never emits bytes.

Policy v1 allow/deny applies by catalog capability (`config_check`,
`config_explain`, `config_propose`) with an empty host list (host-scoped rules
never match); `require_approval` fails closed with `policy.approval_required`
(exit 3) and consumes no approval. No audit entries, events, approval records
or evidence are written. Exit codes: check 0 for `proven`/`no_changes`, 1 for
report `failed`/`unprovable`/`not_evaluated` (the success envelope still
prints), 2 invalid/config/not found/feature disabled, 3 refused/unsupported
policy or surface, 4 unavailable/timeout/incompatibility; explain 0 when a
report is returned (including per-system `unprovable`), 2/3/4 as above, 1
when no report can be returned. `--json-stream` is rejected with
`invalid_input` (exit 2) because these operations do not declare streaming
events.

### Greenfield intent compiler (CFG-3)

CFG-3 covers greenfield repositories whose anchor and loader were written by
nod. Layout v1 is fixed: `nod/loader.nix` (canonical loader v1 byte-identical
to `nix/intent-loader/v1.nix`), `nod/intents/<id>.json` and
`nod/intents/.gitkeep`; writes require `intents_dir = "nod/intents"`
(otherwise `config.layout_unsupported`, exit 3). The loader is pure Nix (no
nod flake input), validates schema v1 fail-closed (exact fields, non-empty
sorted unique `scope.systems`, `surface = "nixos"`, literal values, reason
1–500 nonblank bytes, add-only `order` 0..10000, `provenance.template`,
reserved `nod.intents.*` path refusal, lowercase id file names; dot entries
are ignored, other entries/subdirectories throw), declares read-only options
`nod.intents.{applied,loaderVersion,system}` plus `nod.intents.enable`
(default true; base view forces it false through `extendModules` when the
anchor exposes the option), and emits one module per applicable intent with
`_file = "nod/intents/<file>"`. A missing loader is `config.anchor_missing`
(exit 3); a modified/different loader is `config.loader_unrecognized`
(`unprovable(loader_modified)` in full checks).

Operations: `set` is a plain definition at priority 100 for scalars and
submodule records; `add` is `mkOrder` (default 1500, optional `order`) on
lists with equal-order ties sorted by id, or a plain definition on `attrsOf`;
`override` is `mkForce` at priority 50; `retract` deletes the intent file.
`set` on a list or `attrsOf` collection and `add` on a scalar or submodule
record are refused (`config.op_mismatch`). At most one `set`/`override` per
(surface, path, system) is allowed; multiple `add`s are allowed
(`config.duplicate_claim`). Default ids are deterministic
`<op>-<slug(path)>-<8 hex>`.

`config_propose` input is strict `{changes:[{op,path,value?,systems,id?,
order?}], reason, dry_run, surface?}` (`deny_unknown_fields`); values are
literal `{kind:"literal", data}` (`config.value_kind_unsupported` otherwise),
and each change's systems are explicit, non-empty, sorted and unique. The CLI
sorts/deduplicates repeated `--on` values; JSON proposal files must already
be canonical. Output is a `ProposeReport` with `schema_version`, `outcome`
(`kept`/`dry_run`/`reverted`/`no_change`), per-change id/op/path/systems/
file/file_action/digest, `intent_set_digest`, `proposal_digest`,
`loader{version,digest}`, full `check`, `preview{nix,redacted}`,
`gate{required,satisfied,blocking}` and `index{staged,restored}`.

`config_propose` is a state-changing, idempotent, open-world, long-running
catalog operation in group `config`, visible in the catalog and CLI but not on
MCP (`mcp_exposed: false`). It authorizes by capability with an empty host
list like CFG-2; host-scoped rules and `require_approval` fail closed
(`policy.denied`/`policy.approval_required`, exit 3) before any write. No nod
audit record is written in CFG-3: Git history plus intent `actor`/`reason` are
the trail.

Write model: take `flock` on `<git-common-dir>/nod-config.lock` (mode 0600);
pre-write refusals run on the pre-write evaluation P: highest priority ≤ 50
for `set`/`override` → `config.locked_by_hand`, `< 100` for `set` →
`config.shadowed_by_hand`, undeclared path → `config.option_not_found`, failed
type check → `config.value_type_mismatch`, reserved path →
`config.reserved_path`, literal values matching secret patterns →
`config.secret_value_refused`, target path with unstaged edits
`config.intent_dirty`, gitignored path `config.intents_ignored`, missing repo
adapter `config.repository_unsupported`. Writes are atomic temporary files in
the same directory (fsync, chmod 0644, rename; symlinks and paths outside the
repository refused), exactly the touched paths are staged with
`git update-index --add --remove`, then the post-write candidate Q is checked
and the write gate decides kept/reverted. `dry_run` and gate failure restore
each path's prior bytes and index entry (or force-remove new paths); write or
restore failures report `config.write_failed`/`config.restore_failed` (naming
exact paths/blobs) and concurrent edits to other workspace paths report
`config.concurrent_modification`. No commit is created. Literal values are
rendered into the preview and land in the world-readable Nix store; secrets
must use runtime paths (`passwordFile` etc.) and are refused in literal
values.

Proof levels (CFG-3 `config_check --full` and every `config_propose`):
level 0 schema/claims validation of intents read from the evaluated snapshot
path, loader detection (`loaderVersion == "1"` + embedded digest;
`loader_modified` otherwise), read-only lock preflight, admissibility on P and
secret scan; level 1 marker on Q equals the expected ids and
`nod.intents.system` equals the system name while base-view V reports `[]`
(`anchor_system_mismatch` on mismatch); level 2 paired P/Q/V states with
`add` base-element preservation (`add_dropped_base_elements`); I2 target
paths unchanged P→Q on out-of-scope systems (`no_out_of_scope_systems` when
none); I3 three-way B(P)/C(Q)/V `drvPath` attribution per out-of-scope system
(`source_coupling`, `cross_system_reference`, `unchanged`,
`closure_evaluation_failed` unprovable; dependency paths are not computed and
reported as the `cross_system_dependency_path_unavailable` coverage
limitation); level 4 evaluates Q toplevel `drvPath` for every discovered
system and lists failed assertions/warnings (`assertion_failed` fails,
`closure_evaluation_failed` is unprovable). The CFG-3 write gate requires
levels 0, 1, 2 proven, I2 proven or vacuous (`no_out_of_scope_systems`/
`no_explicit_scope`), and level 4 proven on in-scope systems; out-of-scope I3
attribution is reported and not blocking until CFG-4 apply. Any failed,
unprovable or timed-out required check reverts; in-scope option
diffs/effects/brings are deferred as the `option_diff_deferred` coverage
limitation.

Outcomes and exit codes: `kept`/`dry_run`/`no_change` exit 0 (the report is
the success envelope); `reverted` exits 1 with the success envelope and
report; invalid input/not found/config errors (schema/claims/path/value/type/
duplicate/op mismatch/missing intent, unsupported repository, gitignored path)
exit 2; refused/policy errors (missing anchor, unrecognized loader, layout,
hand shadow, secret literal, dirty path, system selection) exit 3; evaluation
timeout (retryable), workspace lock busy (retryable) and concurrent
modification (retryable) exit 4; write/restore internal failure exits 1.
`EvalLimits.closure_timeout_secs` defaults to 300 s and the proposal total
timeout is 900 s. New `config.*` codes: `anchor_missing`,
`loader_unrecognized`, `intent_invalid`, `intent_not_found`,
`duplicate_claim`, `op_mismatch`, `value_kind_unsupported`,
`value_type_mismatch`, `locked_by_hand`, `shadowed_by_hand`, `reserved_path`,
`secret_value_refused`, `intent_dirty`, `intents_ignored`,
`layout_unsupported`, `repository_unsupported`, `concurrent_modification`,
`workspace_locked`, `write_failed`, `restore_failed`.

### Existing-repository intent compiler (CFG-4a)

CFG-4a adopts an existing NixOS flake repo without changing layout v1 or
loader v1: nod writes only its own files (`nod/loader.nix`,
`nod/intents/.gitkeep`, `nod/intents/<id>.json`) and never writes `.nod.toml`
or inserts an anchor. The flake root must equal the Git toplevel
(`config.repository_unsupported`). The person places one anchor import per
builder (literal, builder argument such as a shared `mk-system.nix` hostname,
or an attr name from `genAttrs`/`mapAttrs`; an output-level `extendModules`
mapping is also allowed) — `(import <rel>/nod/loader.nix { system = <name>;
})`; `config_init` returns guidance text and never edits hand Nix. Anchor
validity comes only from evaluation (`LoaderInfo` present, version `1` or `2`
matching the detected canonical loader file, canonical digest, matching system
name, base-view marker `[]`), yielding
per-system `anchored|missing|system_mismatch|loader_modified|unevaluated` and
repository coverage `unanchored|partial|complete`. Every non-init write
requires `complete` before writing (`config.anchor_incomplete`, exit 3).

`config_init` (`nod config init [--verify] [--upgrade] [--base REV] [--dry-run]`) writes
only `nod/loader.nix` (canonical loader v2 bytes; CFG-4b; `--upgrade` upgrades
v1 bytes after equivalence) and `nod/intents/.gitkeep`
with the A13 write model (flock, atomic write, exact staging, restore).
Refusals: modified loader `config.loader_unrecognized`; non-intent entries in
`nod/intents` `config.layout_unsupported`; canonical loader already present
`no_change`; frozen loader `config.layout_frozen`. Gate: level 0 and every
discovered system evaluates toplevel at Q with no new failed assertions versus
P; P-vs-Q drvPath differences are reported as `source_coupling` warnings and
do not block. `--verify` is read-only: base HEAD or `--base`, candidate
working tree; reports coverage and the inert proof per system (marker `[]` on
C and V, drvPath C == V); B != C adds the `anchor_edit_changed_closure`
warning with both drvPaths (4a cannot distinguish plumbing from source
coupling). Outcome exit codes: kept/dry_run/no_change/verified 0, reverted or
verify failed 1.

`config_propose` adds coverage on P before admissibility, clean-tree
committability (`P.tree == HEAD^{tree}`; otherwise `evidence {recorded:false,
committable:false, reason:"worktree_dirty_outside_touched"}` and no evidence
record), optional `undo: {commit}` exclusive with `changes`, and additive
report fields `evidence {recorded, committable, reason?}` and `undo_of?`
(schema_version stays 1). Kept clean proposals write an evidence record at
`<git-common-dir>/nod-config/evidence/<digest>.json` (directory 0700, file
0600, atomic temp/fsync/rename, newest 64 kept) containing schema_version 1,
proposal digest, operation, reason, head commit, `proven_tree` (`git
write-tree` after staging), touched paths, intent-set/loader/lock/environment
digests, gate result, reverts, actor and created time — no values or secrets.
Evidence is a cache, not desired state; it is deleted after a successful
commit.

`config_commit` (`nod config commit [--proposal DIGEST] [--branch [NAME]]
[--message TEXT] [--reprove]`) loads the evidence record (latest when
`--proposal` is omitted) or, with `--reprove` and no record, runs
`check --full` (base HEAD, candidate working tree, scope from the intent
diff) plus `write_gate` before committing (covers hand-edited intent JSON).
Steps: lock and load; HEAD must equal the record head (`config.head_moved`,
exit 4); index tree must equal `proven_tree`, touched paths must have no
unstaged edits and no tracked changes outside touched paths are allowed
(`config.commit_tree_mismatch`, exit 3); create the commit with
`git commit-tree <tree> -p <head>` (passing `-S` explicitly only when
`git config --bool commit.gpgSign` is true, `config.signing_failed` on
refusal; identity from Git config else `config.git_identity_missing`; no
hooks or remote); update ref compare-and-set — current branch
`update-ref refs/heads/<cur> <new> <head>` (detached HEAD
`config.head_detached`), `--branch` validates with `check-ref-format`
(`config.branch_invalid`), defaults to `nod/<12 hex proposal digest>`, and
creates only (`config.branch_exists`); then restore touched paths to HEAD so
the checkout is exactly as before. A crash after the ref update is recognized
on re-run (target tree == `proven_tree`) and the restore is repeated.
Messages have a subject ≤72 characters, the proposal reason as body and
trailers `Nod-Proposal-Digest`, `Nod-Intent-Set-Digest`, `Nod-Operation`,
`Nod-Actor` and (undo) `Nod-Reverts`; message and branch are secret-scanned.
`--reprove` enforces only touched intent-path changes and restores on failure.

Undo (`nod config undo [REV] --reason TEXT [--dry-run]`, through
`config_propose` with `undo`) requires a commit with exactly one parent whose
`git diff-tree -r --no-renames -z` touches only `nod/intents/*` (else
`config.undo_unsupported`; init/freeze commits use Git revert plus check) and
whose touched intent ids match the current state (else `config.undo_conflict`
naming ids). Inverse: added file → retract; deleted/modified file → upsert
the validated parent document; the result flows through the normal proposal
pipeline and records `operation: "undo"` with `reverts` and the
`Nod-Reverts` trailer. Config undo is separate from system-generation
rollback.

`config_freeze` (`nod config freeze --reason TEXT [--dry-run]`) writes the
frozen standalone module into `nod/loader.nix` and deletes intent files only
when every discovered system's toplevel drvPath and failed assertions at Q
equal P; a mismatch restores the write and reports `freeze_drv_mismatch`, plus
`source_coupling_suspected` when systems without intents also changed.
Source-coupled repositories cannot freeze via nod in 4a. The frozen format
keeps the loader call interface so anchors stay unchanged:

```nix
# nod frozen module v1 (generated by nod config freeze; hand-owned after freeze)
{ system, ... }:
{ lib, ... }:
let
  bySystem = { "<name>" = [ ({ lib, ... }: { config = { <path> = <value>; }; }) ]; };
in
{ imports = bySystem.${system} or [ ]; }
```

One module per intent in reverse sorted-id order, definitions rendered via
`render.rs`, no `mkIf enable`, no `nod.intents` options (B12 recorded
ADR-095 deviation: the anchor stays and points at the hand-owned frozen
file). After freeze the loader file is detected as `Frozen` by its exact
header `# nod frozen module v1`; every write (including init and freeze)
fails `config.layout_frozen` (re-adopt by moving frozen definitions into hand
Nix). `config_export` is read-only and renders the same bytes from the
snapshot intent set, redacted; `--system SYSTEM` renders one system, otherwise
discovered systems (equal to the freeze bytes); `--out PATH` writes the text
but refuses paths under `nod/` (`config.reserved_path`) and existing files
without `--force` (invalid input). Export never stages or commits.

New error codes: exit 1 `config.commit_failed`, `config.signing_failed`;
exit 2 `config.branch_invalid`, `config.git_identity_missing`; exit 3
`config.anchor_incomplete`, `config.head_detached`, `config.branch_exists`,
`config.commit_tree_mismatch`, `config.evidence_missing` (hint `--reprove`),
`config.undo_unsupported`, `config.undo_conflict`, `config.layout_frozen`;
exit 4 `config.head_moved`. New proof reasons: `anchor_missing_on_system`,
`anchor_edit_changed_closure`, `freeze_drv_mismatch`,
`source_coupling_suspected`, `worktree_dirty_outside_touched`. Policy v1
applies per capability (`config_init`, `config_commit`, `config_freeze`,
`config_export`, plus `config_propose` for undo) with an empty host list;
`require_approval` fails closed; MCP exposes only `config_export` read-only
and never state-changing config writes. No nod audit record is written in
4a (Git trailers are the trail); an intent commit is an ordinary commit for
the existing deploy/GitOps/ADR-091 flow (CI should run `nod config check
--full --base <deployed-rev>`; there is no apply gate in 4a). All Git calls
set `GIT_TERMINAL_PROMPT=0`, use `--` before pathspecs, and refuse branch
names starting with `-`. Honest limits: freeze refuses source-coupled repos
(4/9 CFG-1 evidence repos); `--verify` cannot attribute source coupling
versus plumbing; no apply gate/push/PR/forge; no audit record; a crash
mid-write leaves staged drafts; CFG-4b (schema/loader v2) is implemented
off by default below; CFG-4c (hand boundary/rollout) and CFG-4d (repo-own
preference/in-scope diff) are implemented off by default below.

### Intent schema v2, loader v2 and CFG-4b changes

CFG-4b is one slice with one loader bump (trigger: maintainer direction
2027-01-01, autonomous roadmap execution: own operations existing nixfiles
fleet; the fleet's need for tags/packages/exclusions was not separately
verified). The normative contract is
[spec §20](../spec/nix-configuration-layer.spec.md#20-cfg-4b-implementation-contract--intent-schema-v2-and-loader-v2);
no new ADR is created.

- **Schema v2 (superset of v1):** `schema_version: 2` is written only when a
  document uses `op:"exclude-module"`, `module`, `freeze`,
  `scope.selector` or `value.kind:"package"`; otherwise v1 bytes stay
  identical. Canonical JSON (sorted keys, 2-space indent, LF, trailing
  newline, mode 0644) and v1 ids are unchanged. Unknown fields fail closed in
  Rust and the loader. `scope.selector` stores as written
  `{"all":true}|{"tag":...}|{"role":...}|{"tag":...,"role":...}`; resolved
  sorted unique systems are stored in `scope.systems` and the loader
  validates selector shape only (static dispatch stays by
  `scope.systems`). A selector intent id hashes `{op,path|module,selector}`
  without systems, so resolution/refresh keeps it stable.
- **Loader v2:** `nix/intent-loader/v2.nix` (embedded digest; template
  `templates/device-container/nod/loader.nix` is byte-identical) accepts
  schema 1 under the exact v1 rules and schema 2; the option set is identical
  (`nod.intents.{enable,applied,loaderVersion="2",system}`). Definition
  modules keep `_file = "nod/intents/<file>"` ownership and static per-system
  dispatch; package modules request `pkgs` and resolve attr paths via explicit
  `hasAttr` + `lib.isDerivation` (missing/non-derivation throws naming file
  and attr). Exclusion modules emit
  `{ _file = "nod/intents/<file>"; disabledModules = [ … ]; }`: `repo_path`
  keys are `repoRoot + "/<path>"` path values (nonexistent paths fail closed;
  `nod/` prefix refused), `modules_path` keys are strings relative to
  `modulesPath`. `applied` is the sorted union of definition ids (when
  enabled) and exclusion ids when not in the base view; a hand
  `enable=false` still shows active exclusions. The base view is
  `cfg.extendModules { specialArgs = { nodIntentsBaseView = true; }; modules =
  [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ]; }` for both
  loader versions; `nodIntentsBaseView` is a reserved `specialArgs` name.
  Loader detection recognizes canonical v1 and v2 digests with the version;
  coverage requires evaluated `loaderVersion` to equal the detected file
  version.
- **Upgrade (`config_init {upgrade:true}` / `nod config init --upgrade`):**
  writes only `nod/loader.nix` v2 bytes using the A13 write model and gates
  on B14 equivalence: every discovered system's toplevel drvPath and failed
  assertions at Q equal P, else reverts with `upgrade_drv_mismatch` (plus
  `source_coupling_suspected` when a system has no intents). Modified loader
  `loader_unrecognized`, frozen `layout_frozen`, already v2 `no_change`;
  missing loader for `--upgrade` is `anchor_missing`. Fresh `init` writes v2.
  Plain `init` on canonical v1 returns `no_change` with warning
  `loader_upgrade_available`. Undo of an upgrade commit is
  `undo_unsupported` like init (use Git revert plus check).
- **Exclude-module:** change `{op:"exclude-module", module:{kind:"repo_path"|
  "modules_path", path}, scope}`; `module.path` segments match
  `[A-Za-z0-9._+-]+` joined by `/` with no `.`/`..`, no leading `/`, ≤255
  bytes; `repo_path` must not start `nod/` (`config.reserved_path`) and must
  be tracked in P (`path_tracked`), and the loader additionally requires the
  path to exist for `repo_path`. At most one exclusion per
  (surface,kind,path,system) (`config.duplicate_claim`). Pre-write on P base
  view: a missing/failed module graph is `config.module_graph_unavailable`
  (exit 3); a missing key on an in-scope system is
  `config.module_not_imported` (exit 3). Level 2 requires Q key
  `disabled=true`, V (base view) `false`, else
  `failed{exclusion_ineffective}`; I2 also compares out-of-scope key status
  P→Q. Fallout reports `removed_modules` (files under disabled nodes ≤256 +
  truncated flag) and `removed_options` (paths present on V and absent on Q
  ≤64 + total count); non-empty fallout (`removed_options_count > 0` or >1
  removed module) blocks as `fallout_unconfirmed` and reverts unless
  `confirm_fallout` (`--confirm-fallout`) is set. Fallout is not stored in
  the intent.
- **Snapshot override, `freeze` and `remove`:** a schema v2 `override` on a
  List/Attrs collection requires `freeze` unless it is an unchanged
  grandfathered v1 document: `{"base_digest":"<64 lowercase hex>","removed"?:
  [...]}`. `base_digest` is SHA-256 of canonical compact JSON of the base-view
  value at P; non-serializable base values give
  `config.snapshot_unrepresentable` (exit 3), differing digests across
  in-scope systems give `config.snapshot_base_diverges` (exit 3; split per
  system), and missing `freeze` on a new collection override gives
  `config.freeze_ack_required` (exit 3; `--freeze`). The loader only validates
  the field; output stays `mkForce data` at priority 50. `op:"remove"` takes
  `elements` (lists) or `keys` (attrsets) with `freeze:true`; nod computes
  `base minus removed` (lists drop every JSON-equal occurrence preserving
  order; attrsets delete keys), returns `config.snapshot_element_absent`
  (exit 2) for missing items, and stores an `override` with
  `freeze{base_digest,removed}`. `remove` on package lists is deferred and
  refused `config.value_kind_unsupported` (exit 3). `check --full` and
  proposals recompute snapshots and report `snapshot_stale` drift findings
  (`added[]`, `dropped_by_base[]`) without blocking writes; `check --full`
  exits 1 when drift is non-empty.
- **Selectors and refresh:** `scope.selector` shape `{all:true}|{tag}|{role}|
  {tag,role}` (AND per ADR-006); `all` cannot combine with tag/role; tag is
  non-empty without whitespace/control chars; role follows
  `validate_role_labels`. Resolution uses fleet inventory from
  `operations::discover_hosts(ctx)` (flake `config.nod` labels plus the
  `.nod.toml` cascade), `TargetSelection::select`, intersection with
  discovered config-layer systems. Empty result `config.selector_empty`
  (exit 2); a discovered system missing from inventory
  `config.selector_inventory_unavailable` (exit 4, retryable); inventory-only
  hosts add coverage limitation `selector_inventory_only_hosts`. Resolution
  is recorded in `ProposalDigest.resolved_scope`, proposal
  `selector_resolutions`, and evidence. While the resulting intent set
  contains any selector intent, any intent writing `nod.tags`, `nod.roles` or
  `nod.node.roles` is refused `config.selector_circular` (exit 3); writing a
  selector intent re-resolves on Q and blocks `selector_resolution_unstable`
  on difference. `config_propose` accepts `refresh:[ids]` (exclusive with
  `changes`/`undo`; `nod config refresh <ID>… --reason TEXT`), re-resolving
  selectors and recomputing remove snapshots; ids without selector or remove
  snapshot give `config.refresh_not_applicable` (exit 2). `check --full`
  reports `selector_drift` findings and exits 1 when drift is non-empty.
- **Package value kind:** `value:{kind:"package", data:{attr:[…]}|
  [{attr:[…]}…]}`; each attr has 1–16 segments matching
  `[A-Za-z_][A-Za-z0-9_'+-]*`, none starting `__`. `set`/`override` take one
  package, `add` a list. Admission resolves via `cfg._module.args.pkgs`:
  missing attr `config.package_not_found` (exit 2); drvPath throws/non-
  derivation `config.package_unavailable` (exit 3); then
  `type.check` on resolved derivation(s). `override`/`remove` on package
  lists is refused `config.value_kind_unsupported` (exit 3). The loader
  resolves packages from the system's own `pkgs` module argument only (no
  flake inputs/fetchers/IFD, no code stored). Level 2 compares drvPaths via
  `SurfaceQuery::PackageValue` (writes `.drv` files only, builds nothing):
  scalar equality, lists require every expected present and V multiset
  contained in Q, with proof reasons `package_mismatch` /
  `package_not_derivation`. Preview and frozen modules render
  `pkgs."seg"."seg"`; package modules in the frozen output request
  `({ lib, pkgs, ... }: …)`.
- **Frozen/export and drift:** frozen header stays `# nod frozen module v1`
  and the same call interface; exclusions render as
  `({ lib, ... }: { disabledModules = [ (../. + "/<p>") ]; })` for
  `repo_path` or `[ "<p>" ]` for `modules_path`; package values render
  `pkgs."seg"` with a module function requesting `pkgs`; selector intents
  render their stored `scope.systems` (snapshot semantics; preview adds a
  second selector comment line). Preview/excluded/frozen output follows
  these shapes; export and freeze continue to share one renderer. Drift
  findings (`snapshot_stale`, `selector_drift`) are reported but never block
  the write gate for touched intents.
- **Errors/exit codes:** new exit-2 codes `snapshot_element_absent`
  (`config.snapshot_element_absent`), `selector_empty`,
  `refresh_not_applicable`, `package_not_found`; new exit-3 codes
  `loader_upgrade_required` (hint `nod config init --upgrade`),
  `freeze_ack_required` (hint `--freeze`), `snapshot_base_diverges`,
  `snapshot_unrepresentable`, `selector_circular`, `module_not_imported`,
  `module_graph_unavailable`, `package_unavailable`; exit-4 retryable
  `selector_inventory_unavailable`. Proof reasons add `exclusion_ineffective`,
  `module_graph_unavailable`, `fallout_unconfirmed`,
  `selector_resolution_unstable`, `snapshot_stale`, `selector_drift`,
  `package_mismatch`, `package_not_derivation`, `upgrade_drv_mismatch`.
  `config_propose`/`config_init`/`config_check`/`config_export` catalog ids and
  counts are unchanged; a v1-loader repository refuses any change that would
  produce a v2 document before locking with `loader_upgrade_required`.
- **Policy and limits:** policy v1 is unchanged and has no exclude-module
  distinction; Git trailers and evidence remain the trail (no audit record).
  Honest limits: upgrade refuses source-coupled repositories (P/Q drvPath or
  assertion mismatch); exclusion requires `evalModules.graph`; `repo_path`
  path-key identity on CppNix lazy trees is unverified (pure check and real
  e2e use path-valued modules); module-key exclusion, package references into
  flake inputs/outputs, package-list override/remove, name-glob/group/
  include-exclude selectors, secret/block/template/default kinds, HM/darwin,
  push/PR/forge/apply gate (CFG-4c) and repo-own preference/in-scope diff
  (CFG-4d) are implemented off by default below; selector intents do not
  follow label changes until `refresh` but CI `check --full` reports selector
  drift.

### Repo-own option preference, in-scope brings and comparison (CFG-4d, experimental, off by default)

CFG-4d derives facts only: no stored preference data, no new catalog operation
or count change (69 default / 78 enabled / MCP 70/67 / read-only 38), no
loader or schema-version change, no NodeConfig/NixOS module/`.nod.toml`
change. The normative contract is spec §22 F1–F18 plus the approved §22.4
fallback F19–F30 (no new ADR). Trigger recorded as maintainer direction
2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles
fleet), not a verified need; R9 evidence spec §11.3; nixfiles use of
brings/preference output unverified.

- **Declaration provenance:** `OptionDescriptor` gains additive
  `declared_in` (`repo|external|mixed|nod|unknown`) and `declaration_files`
  (≤8 sorted normalized files); `option_lambda`, admissibility and
  `descriptorFor` return `declarations` without extra evaluation. Pure
  `declaration_origin` checks the existing `NodPath` allowlist; across systems
  an option counts as repo only when repo on every evaluated system.
- **Definition index + batched values fallback:** `SurfaceQuery::DefinitionIndex
  { counterfactual }` is metadata-only (never forces `.value`, apply or
  defaults; explicit definitions `highestPrio < 1500`; per-option `tryEval`
  with failed namespaces; one namespace retry on evaluator failure; 25k
  options/32 MiB/closure timeout; output >32 MiB maps to
  `definition_index_bound_exceeded`). `SurfaceQuery::OptionValues { paths
  (1..=256 sorted unique), bounds, counterfactual }` returns bounded/redacted
  values (depth 4, 64 items/level, >1 KiB strings hash markers, derivation
  name-only markers, 8 MiB output bound; bisection on uncatchable failures,
  24-call cap, aborted paths `value_query_aborted`). This replaced the
  original `OptionSnapshot` after its warm measurement exceeded 60 s.
- **`nod config check --full --brings`:** compares base vs candidate on S =
  union of scopes of changed intents (`intent_set_delta`) plus `--on`; empty S
  yields `not_evaluated(no_intent_change)`. Adds per-system `option_diff`
  (added/removed/modified, `definition_only`, `source_coupled`,
  `candidates_total`, `unclassified`, `coverage:
  explicit_definition_changes`, ≤256 listed) and `derivation_diff` reusing
  CFG-4c bounds/redaction; preference findings are included only with
  `--brings`. Timeouts become per-system `not_evaluated(timeout)` and never
  change check status/gate/exit codes. Limitations:
  `option_diff_not_requested` without brings; with brings
  `brings_definition_bearing_only`, `brings_value_only_changes_not_listed`,
  `brings_source_coupling_fetched_only`; with compare
  `alternative_out_of_scope_not_evaluated`.
- **Preference reporting (R9):** set/add/override/remove/adopt target declared
  external/mixed on in-scope systems; repo/nod-declared options never produce
  a finding; active repo module on target suppresses it (existing
  `overrules_hand`/`shadowed` apply). Queries T on P base view for target
  systems plus up to 16 other discovered systems; winning hand repo files form
  `reference_systems`/`reference_files`; one `RepoOptionIndex` query on the
  first reference system; two `OptionValues` calls (reference candidate view,
  target P base view, ≤4 candidates) guards scalar/bool, different values and
  secret patterns. `RepoAlternative` has `basis:
  same_file_declaration|repo_definition_only` and `candidates`; it is
  non-blocking and appears in `ProposeReport.preference` (on by default),
  `ExplainReport.preference` (reach data + at most one index query) and
  `CheckReport.brings.preference` (check --full --brings). Candidate values
  unavailable/aborted are dropped; non-serializable kept out
  (`alternative_value_unrepresentable`).
- **`--compare-alternatives` (requires `--brings`):** tries at most 2
  candidates; secret scan + admissibility of transient `set R =
  value_on_reference` on P base view (refusal drops candidate with
  `alternative_not_admissible`); `DefinitionIndex{counterfactual}` on P base
  view with frozen-renderer `extendModules` output; `OptionValues` with
  counterfactual; `index_candidates`/`classify_brings`; result
  `AlternativeComparison { verified, common, bypassed ≤64, extra ≤64,
  result, method: rendered_extension, limitations }`; out-of-scope effects
  not computed. Counterfactuals are never written, staged or locked.
- **Errors/reasons:** `config.brings_requires_full` and
  `config.compare_requires_brings` (exit 2 before evaluation). Proof reasons
  added: `definition_index_incomplete`, `definition_index_bound_exceeded`,
  `definition_index_unavailable`, `brings_value_budget_exceeded`,
  `option_values_incomplete`, `option_values_bound_exceeded`,
  `alternative_value_unavailable`, kept `no_intent_change`,
  `alternative_not_admissible`, `alternative_value_unrepresentable`.
  Schemas regenerated for `config_check.{input,output}`,
  `config_propose.{input,output}` and `config_explain.output`.
- **CLI:** `nod config check --full [--brings] [--compare-alternatives]`;
  `--brings`/`--compare-alternatives` on `set`, `add`, `override`,
  `exclude-module`, `remove`, `refresh`, `retract`, `adopt`, `undo` and
  `propose --file` (compare requires brings; both exit 2 otherwise).
- **Limits:** default-only options are omitted (`highestPrio < 1500`);
  metadata-identical value-only changes and source coupling of unfetched paths
  are not listed (F9 closure brings remains the backstop); preference target
  repo-declaration is checked via the shared repo index plus target values;
  IFD/error hosts surface `not_evaluated(definition_index_unavailable)` or
  `unprovable(definition_index_incomplete)`; measurement accepted on
  `mob-nb-01` (fixture index warm 2.173 s / 486 entries / failed [] / 577 MB
  child RSS; OptionValues 256 paths 0.673 s; nixfiles scratch `cld-edge-01`
  warm 3.114 s failed []; `mob-nb-01` warm 3.821 s failed []); ignored
  real-Nix e2e `config_cfg4d_e2e` 8.25 s warm. No audit record; policy v1
  unchanged (`require_approval` fails closed).

### GitOps runtime, plan, build placement and distribution

`nod daemon` always starts the node runtime; GitOps is an optional worker
enabled by a non-empty `[gitops]` scope (node config or CLI sync scope).
`[integrations].reconcile = true` (or `--reconcile-integrations`) enables the
independent integration loop and `[gitops.pull].enabled = true` enables the
target pull executor. Runtime-only, pull-only, builder and integration-only nodes
need no GitOps scope, flake path, ownership preflight or GitOps writer lock
(`shared/sync.lock` is GitOps-only; `shared/runtime.lock` is held by every
daemon runtime). CLI sync flags override `[gitops]` defaults per invocation;
unset flags fall back to node config then compiled defaults. `nod daemon` and
`nod sync` (including `status`/`pull-status`) accept `--node-config`; without
it, `NOD_NODE_CONFIG` or `/etc/nod/node.toml` when present is used.

`config.nod.build.buildHost` (flake) and `.nod.toml`
`[hosts.<name>.build].build_host` feed one placement policy used by `nod
build`, `switch`/`test`/`boot`, the TUI switch action, `sync` and the daemon:
`--builder` (where offered: `nod build`, `nod sync`/`daemon`, or the sync MCP
input `builder`) > `.nod.toml` `build_host` > flake `buildHost` >
`[gitops.build].pool` selectors (exact host, `tag:<tag>`, `role:<role>`,
`local`, `target`; remote pool builders must advertise `exec.build` and
`store.serve` with `[store.serve].enabled = true`, node identity and enabled
Iroh transport; artifacts/cache are not required) > the target's own
`exec.build` when advertised (`allow_self_build`,
default true) > local fallback (`allow_local_fallback`, default true). Pool
targets are balanced deterministically across eligible builders (sorted target
names, rotating primary); each group carries ordered fallback candidates and a
failed builder retries only its failed targets on the next candidate.
`max_parallel` (default 4) bounds concurrent builder groups. A configured
builder must be a discovered fleet host advertising `exec.build`; a bad
per-host builder fails only that target, while a bad explicit `--builder` fails
the `nod build` invocation.

Inspection resolves closures without building; `sync status --drift`,
`sync --dry-run`, `sync --plan` and `nod plan` never build, activate or mutate
rollout state. Preview returns a deterministic `GitOpsPlan` (source
revision/pinned path/digest, normalized scope, targets with declared/current
closures and execution kind, build groups and candidates, ordered
distribution sources and trust requirements, waves, authority and canonical
`plan_hash`); `nod plan` and `nod sync --plan` human output show build
groups/candidates, distribution and waves, and `--json` emits the full
structure. Approvals bind to the GitOps `plan_hash`, verified before
build/activation. A rollout pins one source snapshot (revision plus store
source path/digest from flake metadata; path flakes get a deterministic
`unpinned:<narHash|path>` revision and checkout-path fallback) and passes it
to builds; remote builders receive the pinned source closure through core store
serving/pull (`store.serve`/`store.pull`, `store-path-v1`; builder must trust
the executor node id in `[store.trust].trusted_nodes` and the executor must
grant `[peers.<builder>].store_serve = true`), and their result returns a
`StoreClosureRef` verified against builder identity, declared output path,
closure signer and closure digest. Distribution prefers a direct target
`store.pull` from a trusted builder store (`builder_store`), falls back to
executor pull + serve (`executor_pull_from_builder` + `executor_serve`) when
the executor trusts the builder and the target trusts the executor, may append
deterministic trusted `earlier_wave_store` candidates, and fails typed before
activation when no trust path exists. Policies on the executor/target must
grant catalog `store_pull` / `store_serve` (and node `store.pull` /
`store.serve`); `[store.trust].trusted_nodes` on each receiver must list the
serving node id and each server grants the receiver
`[peers.<name>].store_serve = true`. Cache and artifacts are not required.

Each real GitOps rollout persists `<state>/shared/gitops-rollout.json`
(schema version 3: plan hash, revision, scope, authority epoch, phase/wave,
build groups/results, per-host state/closures including
`current_closure_digest` and `current_store_sources` provenance exposed in
sync status, rollout-coupled integration node states, pending permits, last
error, plan snapshot; schema 2 loads with defaults and saves as 3). A matching interrupted rollout resumes after
restart (completed hosts skipped, successful build results reused, authority
epoch/permit-sequence watermarks carried forward); a changed plan emits
`RolloutReset` with
`gitops.plan_changed`, marks state `aborted` and refuses to mix revisions;
corrupt state emits `gitops.rollout_state_invalid` and resets (previews return
the error without mutating). A `dependsOn` host outside the selected GitOps
scope fails plan creation with `gitops.cross_scope_dependency`; multiple
controllers must declare disjoint normalized scopes (ownership preflight).

Pull-executed targets receive signed `GitOpsPermit` messages over the optional
`gitops-permit-v2` protocol feature instead of pushed activation requests; the
target worker verifies signature/tenant/authority/target/action/duplicate/
epoch/sequence/nonce, persists the private queue at
`<state>/private/pull-permits.json` (schema version 2), pulls ordered trusted
store sources via `store.pull` with `expected_closure_digest`, verifies the
expected closure, activates under `/run/nod/deploy.lock`, verifies health and
records results/events/audit. Target trust uses `[store.trust]`, not
`[artifacts]`; activation/rollback permissions do not require artifacts. The
coordinator polls target `exec.status` (`gitops_pull` and, for `switch`,
`current_closure`) and `exec.health`; pre-activation failures never roll back,
activation/health failures send a rollback permit when auto-rollback is
enabled. Rollback permits are populated from stored host provenance
(`current_closure_digest`/`current_store_sources`); when both are present the
target verifies/delta-pulls the previous closure before `exec.rollback`, while
older rollout state without provenance leaves them empty and skips the
optional preflight until the next successful deployment; a rollback permit
whose expected closure is already running completes as a no-op (ADR-098).
Offline targets fail explicitly and retry on a later cycle with the next
epoch/sequence, and returning intermittent hosts catch up directly to the
current head without activating intermediate revisions (ADR-090).

**Device-local health and rollback (M2.4, ADR-098).** With
`[gitops.pull].local_rollback = true` (the NixOS module derives the default
from `config.nod.deviceProfile.enable`) a pull target captures the running
closure before activation in `<state>/private/pull-local-rollback.json`
(schema 1, mode 0600, atomic temp+fsync+rename+fsync-directory). Only a
`Degraded` verdict returned by an activation this execution performed with
`switch` or `test` triggers rollback; `DegradedPreExisting`, `Unverified`,
`PendingReboot`, probe/activation failures, `boot` actions and already-active
skips never do. Rollback re-activates the captured closure (same `test` or
`switch`) with operation id `gitops-permit:<id>:local-rollback` under the
permit actor chain and plan hash, judged with the same settle window; the
permit result stays `failed` at stage `health` with `health` and structured
`local_rollback` outcome, readable `findings`, and event
`pull_local_rollback` plus audit operation `rollback`. Durable in-flight
stages are `activating`, `observing`, `rolling_back`, `done`; a crash or a
broken-build binary replacement resumes by stage. Outcomes are bounded to 64
and `rollback_unhealthy` stops without looping. A failed closure enters a
bounded quarantine (16 entries); a later permit for it fails
`gitops.pull_closure_quarantined` without activation. `skipped` with reason
`no_previous_closure` covers first boot. The device-loadable health contract
is `<closure>/etc/nod/health.json` (`nod-health/v1`) carrying the health
values and the profile problem-origin map; a missing file keeps the default
checks. Metrics `nod_pull_local_rollbacks_total{outcome}` and
`nod_pull_health_verdicts_total{verdict}` carry no host or closure labels, and
no container logs enter events, audit or state. Target policy example
(default deny; the permit signer actor is `node:<control-node-id>`):

```toml
version = 1
default = "deny"

[[rules]]
id = "gitops-controller"
actors = ["node:<control-node-id>"]
capabilities = [
  "store.pull", "store_pull",
  "exec.activate", "deploy_apply",
  "exec.rollback", "rollback_apply",
  "exec.health", "exec.status", "exec.probe", "fleet_status",
]
effect = "allow"
```

The actor may also be restricted with host scope rules; capability aliases
(`exec.activate`↔`deploy_apply`, `exec.rollback`↔`rollback_apply`,
`exec.health`/`exec.status`↔`fleet_status`) are matched by remote/local policy
evaluation. `nod sync pull-status` / catalog `pull_status` reads the local
target queue/latest result and exposes `local_rollback` (enabled, in-flight,
outcomes, quarantine) plus the latest result's `findings` and
`local_rollback` outcome. It also exposes the additive ADR-099
`boot_assessment { state, boot_change_pending, last_outcome }`: `state` is
`consistent`, `pending_bless`, `fallback` or `unknown`; `boot_change_pending`
compares the booted and current bootspec kernel/initrd/parameters; and
`last_outcome` is the latest durable `boot_fallback` or `boot_verified` record.

### Customer-held deployment authority (ADR-091)

`authority.kind = "customer_held"` makes a target require both the
coordinator-signed permit (scheduling) and a customer-signed
`ReleaseAuthorization` document (what may run). The opt-in node sets
`authority.coordinator_node_id` as the delivery/scheduling peer only,
`authority.authorization_keys` (2..=16 distinct Ed25519 public keys),
optional `authority.max_validity_days` (1..=365,
effective default 30), `[gitops.pull] enabled = true`, actions limited to
`switch`/`test`/`boot`, and the effective local rollback setting (default
true). The coordinator alias is never a trust anchor and cannot overlap keys,
identity, anchors or peers; customer-held targets reject local GitOps scopes,
integration reconciliation, builder configuration, remote store serving and
non-empty `[policy].trust_anchors`. A coordinator scope may set
`[gitops].release_authorizations_dir` (absolute path, at most 256 files, 1 MiB
each) to load authorization documents for attached permits.

The optional `release-authorization-v1` protocol feature keeps old permits'
canonical bytes unchanged (the field is omitted when absent) and refuses
mixed-version customer-held permits before side effects. The target verifies
the permit and authorization in order (presence, signature, algorithm,
binding, time/validity cap, target/closure/digest/action, release ordering,
state), persists authorization state before the stripped permit queue, and
re-verifies authorization before activation (expiry, removed key, downgrade,
rollback). Accepted permits never include a rollback action; automatic
rollback is local on a `Degraded` verdict without coordinator contact.
ADR-091 section 4 is enforced before policy: only permit
`switch`/`test`/`boot`, read-only capabilities (`exec.status`, `exec.health`,
`exec.probe`, `exec.generations`, `exec.events`), authorization-key-signed
policy/trust/revocation updates and desired-state/leases are allowed;
everything else returns `authorization.remote_path_closed`, build leases/
messages are refused, and unknown messages fail closed. Read-only requests
require the existing explicit policy grant.

Catalog operations `release_authorization_status` and
`release_authorization_verify` (read-only, MCP-exposed) back
`nod authority status`/`verify`; `nod authority keygen|sign|statement-sign`
are local CLI-only signing tools whose private key files stay local (0600,
never printed, logged or persisted by the daemon). Signing verifies a
trusted-builder release statement (builder pin, summary/targets/digests/
actions/checks/undo, tenant/trust-domain) before signing and requires
confirmation. Status exposes public keys, release floor/binding and recent
local rollback outcomes only. Target state lives in
`<state>/private/release-authorizations.json` (schema version 1, 0600,
fsync atomic with `.bak` never auto-used to lower the release floor);
`pull-permits.json` remains schema v2 with authorization documents stripped.
Metrics `nod_release_authorizations_total{result}` and
`nod_release_authorization_highest_release` plus `release_authorization_*`
events/audit record acceptance/rejection. Existing modes are unchanged and
do not require the feature, state or new fields. The normative contract is
in [customer-held-deployment-authority.spec.md](../spec/customer-held-deployment-authority.spec.md).

## Node configuration (`node.toml` / `options.nod.node`)

`nod_domain::node_config::NodeConfig` is strict at every level and shares its
shape with the generated NixOS module configuration (`/etc/nod/node.toml`,
mode `0644`; secrets are never inline). The daemon uses the path passed via
`--node-config` (the module renders `--node-config /etc/nod/node.toml`);
without the flag the daemon uses `NodeConfig::default()`. Embedded CLI wiring
also reads `NOD_NODE_CONFIG` or `/etc/nod/node.toml` when present.

| Section | Key fields and validation |
|---|---|
| root | `labels` (non-empty keys), `tags` (tokens), `roles` (open validated labels) |
| `[identity]` | optional absolute `key_path` (otherwise `<state.root>/private/node.key`, `0600`), optional pinned 64-hex `node_id` |
| `[enrollment]` | optional absolute `token_file` (token read out of band, never inline; regular file, no symlink, <=16 KiB; legacy schema for the local path, schema v1 for remote), `coordinator_node_id` (64-hex), `coordinator_addresses` (non-empty strings), `trust_anchor` (64-hex coordinator pin), `remote` (bool, default false; requires `token_file`, a matching pin, `coordinator_addresses`, node identity, enabled Iroh and tenant/trust-domain), `display_label` (optional 1..=64 printable chars; default OS hostname), `retry_interval_secs` (1..=300, default 5), `max_backoff_secs` (`>= retry_interval_secs`, <=3600, default 300) |
| `[trust]` | optional `tenant`, `trust_domain`, unique 64-hex `trust_anchors`, optional absolute `revocation_file` |
| `[peers.<name>]` | required `node_id` (64-hex), optional `endpoint` (Iroh ticket/address token), unique `expected_capabilities` (capability ids), `namespaces` (explicit cache namespace grants; empty = default deny; cache-only), `store_serve` (bool, default false; explicit core store-path serving grant), optional `max_concurrent_requests` (1..=256; store/cache peer cap), optional `max_bytes_per_sec` (>0; store/cache bandwidth cap) |
| `[capabilities]` | `enabled` (unique capability ids; empty = none), optional `descriptors` (validated `CapabilityDescriptor`s, no duplicates) |
| `[transport.iroh]` | `enabled` (default false), `relay_mode` (`disabled`\|`direct_only` default\|`configured`\|`default`), `relay_urls` (HTTPS; required with `configured`, rejected otherwise), `relay_tls_roots` (absolute CA file paths; only with `configured`), `discovery.{enabled,urls}`, `bind_addr`, `ipv4`/`ipv6` (at least one), `port` (0 ephemeral), optional `standalone_port_range` (`{ start, end }` inclusive; `start >= 1`, `end <= 65535`, `start <= end`, at most 16 ports, must not include a non-zero `port`; NixOS `standalonePortRange`), `max_connections`/`max_streams` (>0), `idle_timeout_secs` (default 60), `keepalive_interval_secs` (>0; default `max(1, effective_idle_timeout_secs / 3)` when unset, explicit value overrides), `alpn` (default `nod-node/1`) |
| `[transport.tls_fallback]` | optional `enabled` (default false), `endpoint` (`https://...`, required when enabled), optional `server_name`, `trust_anchor` (CA file path), `timeout_secs` (>0) |
| `[state]` | `root` (absolute, default `/var/lib/nod`), optional absolute `private_dir`, `shared_dir` |
| `[policy]` | `trust_anchors` (unique 64-hex anchors permitted to sign platform policy layers); policy file paths are not node configuration |
| `[integrations]` | optional `reconcile` (bool, default false): daemon integration reconciliation loop; `max_parallel` (default 2, range 1..=16): concurrent integration workers; old `providers.reconcile` is rejected |
| `[providers]` | provider adapter plugin runners: optional `config_dir`, `enabled` entries `{name, command?, settings_file?, capabilities, capability_descriptors}` (unique names/capabilities/descriptors) |
| `[gitops]` | optional coordinator/pull worker: `remote`/`branch` (`origin`/`main`), `flake_path` (absolute), `interval_secs` (>=15, default 60), `gate_interval_secs` (0 or >=5, default 15), `offline_backoff_secs` (>=1, default 60), `offline_backoff_max_secs` (>=backoff, default 1800), `gone_after_secs` (default 86400; 0 disables the gone status label; never a verification waiver, ADR-090), `jitter_percent` (0..=50, default 10), normalized scope `targets`/`all`/`tag`/`role` (`targets=["all"]` → `all=true`; `all`+`targets` and mixed `"all"` rejected; `tag`/`role` alone valid), `strategy` (`all`\|`canary`\|`batch`, default `batch`), `batch_size` (>=1, default 1), `concurrency` (>=1, default 4), `fail_fast` (false), `auto_rollback` (true), `canary_hold_secs` (0), `require_canary_healthy` (false), `allow_downgrade` (false), `require_signature` (false), `last_hosts`, `release_authorizations_dir` (absolute coordinator-scope directory of customer authorization documents; rejected on a pull-only node without coordinator scope), `build` (`[gitops.build]`), `pull` (`[gitops.pull]`). A scope or enabled pull requires `desired.gitops` in `[capabilities].enabled`; pull requires `[authority]`, Iroh/identity, `store.pull` and local action capabilities (artifacts are not required); an empty `[gitops]` is invalid. Detailed validation below. |
| `[coordinator]` | optional `enabled`, `node_id` (required when enabled; must equal the node identity key when coordinator enrollment is enabled), `addresses`, `trust_anchor`; `[coordinator.enrollment]`: `enabled` (default false; requires `coordinator.enabled = true`), `pending_ttl_secs` (3600..=2592000, default 86400), `max_pending_devices` (1..=10000, default 1024), `max_tokens` (1..=65536, default 4096), `rate_limit_per_minute` (1..=600, default 10) |
| `[authority]` | optional `kind` (`platform`\|`coordinator`\|`local_gitops`\|`customer_held`), `coordinator_node_id` (required for coordinator; in `customer_held` the delivery/scheduling coordinator and never an authorization key, trust anchor, peer or local identity), `tenant`, and customer-held-only `authorization_keys` (2..=16 distinct Ed25519 public keys), `max_validity_days` (`Option<u32>` 1..=365; `None` means 30) |
| `[lease]` | optional `ttl_secs`, `renew_interval_secs` (>0, renew < ttl) |
| `[exec.command]` | `enabled` (default false), optional `timeout_secs` (>0; executor default 60) |
| `[artifacts]` | generic opaque content only: `enabled` (default false), `cache_dir`, `max_blob_bytes` (8 GiB), `max_chunk_bytes` (<=1 MiB), `max_chunks` (100000), `max_parallel_pulls` (1..=64, default 4), `max_manifest_bytes` (64 MiB), `require_manifest_signature` (true), `trusted_nodes` (64-hex), optional `http_cache {base_url, timeout_secs}`. Removed Nix closure fields (`nix_store_root`, `max_closure_paths`, `require_nix_signatures`, `trusted_nix_public_keys`, `serve_store_paths`) are rejected by strict config. |
| `[cache]` | `enabled` (false), `namespace` (`default`), `cache_dir`, `chunk_pool` (`isolated`\|`shared`), `compression` (`zstd`\|`none`), `compression_level` (1..=22), `default_compression` (`zstd`\|`none`), `upload_txn_ttl_secs`, `gc_grace_secs`, `stage {max_bytes (256 MiB),max_disk_percent (1..=90),ttl_secs (3600),max_concurrent_transfers (1..=64),cleanup_interval_secs}`, `fetch {max_parallel_chunks (1..=64),max_parallel_sources (1..=16),availability_ttl_secs,availability_max_entries (1..=100000),request_timeout_secs,quarantine_secs}`, `signing_key_paths` (0600 key files), `signing {primary_key,overlap_keys}` (rotation lifecycle selection), `build_through` (see below; off by default), `upstream_http_caches` (explicit read-through fallback URLs), `storage {backend (local\|s3), s3 {endpoint,bucket,prefix,region,path_style,access_key_id_file,secret_access_key_file,access_key_id_env,secret_access_key_env,timeout_secs,connect_timeout_secs,max_retries,retry_backoff_ms,multipart_threshold_bytes,multipart_part_size_bytes,read_your_writes}}` (S3-compatible optional object backend; local default; credentials are file paths or env variable names only), `scrub {enabled=false,interval_secs (1..=2592000, default 86400),verify_variants=true,auto_repair=false}`, `chunking {min,avg,max}` (`fastcdc-v1`), `quota {max_bytes,max_manifests,max_chunks,max_pins}`, `limits {max_nar_bytes,max_chunk_bytes,max_chunks,max_manifest_bytes,max_narinfo_bytes,max_closure_paths}`, `trust {trusted_nix_keys,trusted_builders,require_manifest_signature,require_nix_signatures,allow_unsigned,conflict_policy,proof_of_possession,require_closure_complete}`, `http {enabled=false,listen=IP:port,read_policy (`public`\|`authenticated`),auth_file,allow_agent_tokens,max_body_bytes,rate_limit_per_sec,max_concurrent_requests,staging_ttl_secs,priority}` |
| `[build]` | distributed builder/coordinator config (strict): `adapters` (open validated ids such as `nix`; <=64 unique; empty disables distributed build; unknown runtime adapters fail closed), `slots` (1..=1024, default 1), `lease_ttl_secs` (1..=604800/default 7 days, default 60; distinct from top-level `[lease]`), `lease_renew_interval_secs` (default 20, >0 and < TTL), `max_parallel` (1..=1024, default 4), `max_retries` (0..=64, default 2), `step_timeout_secs` (1..=604800, default 1800), `min_free_bytes` (default 256 MiB, <=2^60), `campaign_retention_secs` (1..=31536000, default 604800; on new campaign creation, terminal campaigns whose `updated_at.or(started_at)` is strictly older than this window are pruned fail-closed under per-campaign locks; active/recent/boundary/missing/future/locked campaigns and the campaign id being created are retained; no pruning on resume/load, status reads or every tick, and no periodic background pruner), `pull_mode` (false; outbound claim mode), `default_verification` (`trusted-builder`\|`content-addressed`\|`rebuild-verify`, default `trusted-builder`), `batching {enabled=false,max_steps_per_batch=16 (1..=1024),max_total_slots=8 (1..=1024)}`, `coordinator_quotas` (explicit `node:<hex>`/`authority:<id>`/id keys -> 1..=1024 slot grants; <=1024 entries; keys trimmed <=256 without whitespace/control), `platforms` (<=16 unique open labels; remote distributed candidates require explicit declaration), `features` (<=64 unique open labels), `adapter_settings` (bounded open metadata <=64 entries; secret-like keys rejected; Nix uses `rebuild_verify_names`). Builder nodes must also have `build.execute` (or `pull_mode`) in capabilities, node identity + enabled Iroh transport, non-empty `adapters`, `store.serve` capability and `[store.serve].enabled = true` (role-aware validation, fail closed); `[artifacts]` is not required for closures (only for cross-node graph documents/opaque adapter content, failing typed `artifact.unavailable` during remote dispatch/graph transfer before lease when disabled; local-only dispatch remains possible); coordinator-only nodes need no builder capability. |
| `[store]` | core store-path distribution (`store-path-v1`, ADR-084; strict, independent of cache/artifacts): `nix_store_root` (optional absolute `--store` root), `state_dir` (optional absolute shared state root; default `<state.root>/shared/store`), `[store.serve]` (below), `[store.trust]` `trusted_nodes` (empty denies all pulls), `trusted_nix_keys` (`name:base64`, unique names), `revoked_nix_keys` (`name` or `name:base64` pinned; wins over trust), `require_manifest_signature` (true), `require_nix_signatures` (true), `content_addressed_exempt` (true), `[store.limits]` `max_chunk_bytes` (<=1 MiB, default 1 MiB), `max_chunks` (2,532,409; effective bound min(max_chunks, max_manifest_bytes / 106)), `max_manifest_bytes` (256 MiB), `max_nar_bytes` (0 = unlimited per-path guardrail; never a closure total cap), `max_closure_paths` (1,000,000), `max_references_per_path` (100,000), `max_closure_page_entries` (1024), `max_chunk_request_entries` (64), `max_closure_spool_bytes` (268,435,456 = 256 MiB cumulative closure spool + offset index), `max_plan_metadata_bytes` (536,870,912 = 512 MiB cumulative closure plan metadata), `[store.transfer]` `max_parallel_paths` (1..=16, default 2), `max_parallel_chunks` (1..=64, default 8), `max_sources` (1..=8, default 8), `request_timeout_secs` (30), `path_timeout_secs` (3600), `quarantine_secs` (60), `retry_attempts` (0..=16, default 2; bounded exponential backoff 100 ms base, 1 s cap, including path requeue for capacity `store.busy`/`store.rate_limited`), `[store.staging]` `max_bytes` (0 = disk-percent budget only), `max_disk_percent` (1..=90, default 50), `min_free_bytes` (1 GiB), `ttl_secs` (3600), `max_concurrent_transfers` (1..=256, default 4), `cleanup_interval_secs` (30), `[store.cleanup]` `temp_ttl_secs` (3600), `stale_lease_ttl_secs` (86400), `published_root_ttl_secs` (86400) |
| `[store.serve]` | core on-demand path serving: `enabled` (false), `serve_paths` (validated unique Nix store roots published at startup with no expiry), `max_concurrent_exports` (1..=64, default 4), `max_requests_per_sec` (0 = unlimited, global request-rate cap), `max_bandwidth_bytes_per_sec` (0 = unlimited, global bandwidth cap), `manifest_cache_entries` (1..=4096, default 256), optional absolute `temp_dir`; `enabled` requires the `store.serve` capability. Removed fields `namespaces` and `allow_store_paths` are rejected; cache Tier 0 grants use `[peers.<name>].namespaces` and `[cache.peer].allow_store_paths`. |
| `[audit.forward]` | optional `peer` (configured `[peers.<name>]` with an endpoint; unset disables), `interval_secs` (default 5), `max_records` (default 64, 1..=1024), `retry_backoff_secs` (default 5), `max_backoff_secs` (default 300, >= initial) |

Node config caveats verified against the current runtime:

- Policy files are selected only by the runtime sources: fixed system
  `/etc/nod/policy.toml` (the NixOS module installs `daemon.policyFile` there
  when set and not already that path), local `--policy`/`NOD_POLICY` >
  `.nod.toml [defaults].policy`, and `node.policy.trust_anchors` verifies
  signed platform policy layers. Node configuration carries only
  `policy.trust_anchors`.
- Enabling `store.pull` requires node identity (`[identity]` with `key_path`
  or `node_id`) and `[transport.iroh] enabled = true`; builder roles
  (`node.build` or `build.execute`), `build.execute` capability nodes and
  GitOps pull targets require the same identity/Iroh preconditions. The
  NixOS module asserts these for `store.pull`, target pulls, builders and
  `build.execute` nodes.
- Per-peer `max_concurrent_requests` and `max_bytes_per_sec` cap core store
  and cache serving. `StorePeerGrant` itself carries only concurrency and
  bandwidth; global rate limits and bounded denial accounting apply in
  serving. Iroh endpoint tickets are public addressing metadata (node id plus
  addresses/relay URL), not secret keys or credentials; reports, events,
  audit, metrics and logs still omit tickets, and explicit serve/closure
  outputs carry `source_ticket` only where needed.
- Store-path stream writes time out after 30 seconds. The Iroh connection
  accept loop keeps connections with active streams (an idle connection may
  be reaped after the 10-second timer), a client that hits a handshake
  failure on a stale cached connection evicts it and retries once on a fresh
  connection, and when `keepalive_interval_secs` is unset Iroh applies
  `max(1, effective_idle_timeout_secs / 3)` (default 60 s idle -> 20 s) unless
  an explicit keepalive interval overrides it.
- Strict CA validation requires canonical `text:sha256:`,
  `fixed:sha256:` or `fixed:r:sha256:` fields bound to the store-path
  derivation; `fixed:r` must equal the NAR hash and flat/text paths require a
  verified raw root-file content digest before exemption/import (cache trust
  shares this strict binding and revocation-aware verification).
- `nod store serve`/MCP `store_serve` probe for a running local daemon and
  route publication through capability `store.serve` when present, otherwise
  falling back to one-shot publication. A running daemon reloads
  `published.json` at startup and periodic maintenance
  (`store.staging.cleanup_interval_secs`); a one-shot CLI context mounts the
  node-protocol server while running only when built through Governance with
  node config/artifacts and `[store.serve].enabled`. Direct `nod store serve`
  publishes and returns after reporting.

### GitOps, build pool and pull configuration details

`[gitops]` (strict; unknown fields fail):

| Key | Default / validation |
|---|---|
| `remote`, `branch` | `origin`, `main`; non-empty trimmed tokens |
| `flake_path` | optional absolute path; required for a GitOps coordinator worker when no CLI `--flake`/`daemon.flakePath` applies |
| `interval_secs` | 60; >= 15 |
| `gate_interval_secs` | 15; 0 (disabled) or >= 5 |
| `offline_backoff_secs`, `offline_backoff_max_secs` | 60, 1800; initial >= 1, max >= initial |
| `gone_after_secs` | 86400; 0 disables the gone label; status label/probe memory only, never a verification waiver |
| `jitter_percent` | 10; 0..=50 |
| `targets`, `all`, `tag`, `role` | empty/false; selectors normalized via `scope_summary()` (`targets` sorted, `targets=["all"]` → `all=true`, `all`+`targets` rejected, `"all"` mixed with a target rejected, duplicates rejected; `tag`/`role` alone select over all discovered hosts). A scope enables the coordinator worker |
| `strategy`, `batch_size`, `concurrency`, `fail_fast`, `auto_rollback`, `canary_hold_secs`, `require_canary_healthy`, `allow_downgrade`, `require_signature`, `last_hosts` | `batch`, 1 (>=1), 4 (>=1), false, true, 0, false, false, false, `[]` |
| `[gitops.build]` | `pool = []` (ordered selectors: exact host, `tag:<tag>`, `role:<role>`, `local`, `target`; globs/empty values/duplicates rejected), `allow_self_build = true`, `allow_local_fallback = true`, `max_parallel = 4` (>=1; also bounds distributed campaign parallelism), `distributed = "off"` (`off`\|`auto`\|`required`), `verification = "trusted-builder"` (`trusted-builder`\|`content-addressed`\|`rebuild-verify`). Non-default verification with distributed `off` is rejected (no-op/contradictory); `auto`/`required` require non-empty `[build].adapters` and a bound adapter registry. `auto` falls back to the existing single-builder closure path before build only for trusted-builder policy and fallback-eligible errors; stronger verification never silently downgrades. When enabled, the deterministic per-target build plan (graph digest, plan hash, policy, normalized pool/candidates/trust/limits) is embedded in `GitOpsPlan.distributed_build` and is covered by the GitOps plan hash/approval binding; apply recomputes and verifies it before any build/transfer/activation, runs daemon-managed campaigns and converts verified target outputs into G2/G3 `RealizedClosure` distribution/rollout provenance. With `off`, `distributed_build` is omitted and plan hashes are unchanged. |
| `[gitops.pull]` | `enabled = false`, `actions = ["switch"]` (non-empty unique subset of `switch`, `test`, `boot`, `rollback`; `rollback` rejected in `customer_held`), `local_rollback = false` (`Option<bool>`; Nix module derives true from `config.nod.deviceProfile.enable`, customer-held mode effective default true when unset, existing pull targets unset/false) |

Validation requires `desired.gitops` in `[capabilities].enabled` when a scope
or `pull.enabled` is present. `pull.enabled = true` additionally requires
`[authority]`, node identity, `[transport.iroh] enabled = true`, `store.pull`,
`exec.health`, `exec.status`, `exec.activate` for any non-rollback action, and
`exec.rollback` when `rollback` is allowed or customer-held local rollback is
effective; `[artifacts]` is not required
(store closure trust uses `[store.trust]`). `authority.kind = "customer_held"`
also requires the pull executor settings and rejects coordinator scopes,
integration reconciliation, builder configuration, remote store serving,
rollback actions, non-empty `[policy].trust_anchors`, overlapping
coordinator/key/anchor/peer/identity ids and `max_validity_days` outside
1..=365; customer-held-only fields are rejected under other kinds. A
`[gitops]` section with no scope and `pull.enabled = false` fails validation.
Manual node configuration must list `desired.gitops`; the NixOS module appends
it automatically when `node.gitops` is set.

GitOps/build/pull files and state:

- `[integrations].reconcile` (bool, default false) runs integration
  reconciliation independently of GitOps (CLI `--reconcile-integrations`
  overrides); `[integrations].max_parallel` bounds concurrent worker tasks
  (default 2, range 1..=16); it requires a flake path for flake `nod` output
  or a `--config` file. `runs_on` limits daemon scheduling and sync rollout
  nodes to the matching hostname; one-shot CLI integration commands ignore it.
- Verified integration history lives at
  `<state>/shared/integrations/<name>.revisions.json` (schema version 1,
  atomic, bounded 20; declaration fields only, never credential values).
  `nod integration rollback NAME` converges on the newest non-active verified
  declaration using that snapshot's protect/max_deletions policy and the
  current env-file contents, reports from/to revision, plan hash and counts,
  and truncates history on verified success; refusal/failure leaves history
  unchanged. Legacy inverse-plan fallback is used only when no revision history
  exists. An abort rollout failure with `auto_rollback` true converges applied
  integration nodes back to their previous verified declarations in reverse
  topological order; `auto_rollback=false` records that rollback was not
  attempted; the rollout remains failed.
- `nod sync rollback` (catalog/MCP `sync_rollback`, destructive, required
  scope, plan/approval/audit like `sync_apply`, `--dry-run` preview) converges
  hosts and rollout-coupled integrations to the previous verified revision
  (`SyncState.verified_history`, schema 3 bounded 20). It verifies target
  commit availability/signature policy, pins the target source snapshot and
  before/after integration graph, allows downgrade for this rollback, and pops
  newer verified history on verified success. It fails closed with fewer than
  two verified revisions or an unavailable target; it does not move the local
  checkout, so normal sync continues to track the remote head.
- Verification/status availability: `nod sync status` reports each host's
  `availability`, `pending` marker and reachability `detail`
  (`SyncHostStatus`, `HostStateEntry`; defaulted fields) so absent
  intermittent hosts are distinguished from blocking always-on/misconfigured
  hosts and failed hosts (ADR-090). `SyncHostStatus.detail` carries the
  unreachable/misconfigured reason or `deferred: ...` while `error` remains
  the declared-closure failure; human `--drift` output renders it under the
  host.
- Coordinator rollout state: `<state>/shared/gitops-rollout.json` (`0660`,
  schema version 3, atomic); reconciler state: `<state>/shared/state.json`
  (`0660`, schema version 3 with bounded `verified_history`); target private
  pull-permit state: `<state>/private/pull-permits.json` (`0600`, schema
  version 2, atomic; customer-held authorization documents are stripped into
  `<state>/private/release-authorizations.json`, schema version 1, 0600 with
  fsynced atomic writes and a `.bak` backup that is never an automatic
  downgrade path); target private device-local rollback state:
  `<state>/private/pull-local-rollback.json` (`0600`, schema version 1,
  atomic temp+fsync+rename+fsync-directory; bounded 64 outcomes and 16
  quarantined closures).
- Build/pull details and policy examples are in the section above and in
  [gitops-v2-model-and-plan.spec.md](../spec/gitops-v2-model-and-plan.spec.md),
  [gitops-builder-placement-and-distribution.spec.md](../spec/gitops-builder-placement-and-distribution.spec.md),
  [gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md),
  [gitops-pull-permits.spec.md](../spec/gitops-pull-permits.spec.md),
  [gitops-distributed-build.spec.md](../spec/gitops-distributed-build.spec.md),
  [build-rebuild-verification.spec.md](../spec/build-rebuild-verification.spec.md)
  and [build-federation-and-shared-builders.spec.md](../spec/build-federation-and-shared-builders.spec.md).
- NixOS module `nod.node.build` (distinct from per-host flake
  `options.nod.build`) mirrors the runtime `[build]` table and, when set,
  appends `build.execute`, `store.serve` and `store.pull` to
  `nodeCapabilitiesEnabled`; assertions require non-empty adapters and store
  serving (`node.store.serve.enabled`), not artifacts. `nod.node.gitops.build.distributed`/`verification`
  mirror the GitOps policy. Non-participating runtime nodes leave
  `nod.node.build = null` and render neither `[build]` nor build capabilities.
  Target pull configuration remains `options.nod.node.gitops.pull`. See the
  distributed build configuration subsection above for the complete option
  mapping, validation and state paths.

### Distributed build configuration, module and state

`[build]` is the strict generic distributed builder/coordinator section
(`BuildConfig`); top-level `[lease]` remains the desired-state authority lease
config. Its exact fields, defaults and bounds are listed in the node
configuration table above. Additional validation and behavior:

- Adapter ids are open validated strings (`adapters` <=64 unique). Empty
  `adapters` disables distributed build and preserves the existing build path;
  a configured/unknown adapter id not present in the runtime adapter registry
  fails closed at plan/apply/daemon runtime.
- Builder role validation triggers when `pull_mode = true` or `build.execute`
  is in `capabilities.enabled`: it requires `build.execute`, valid
  `[identity]` plus `[transport.iroh] enabled = true`, non-empty
  `[build].adapters`, `store.serve` in `capabilities.enabled` and
  `[store.serve].enabled = true`; `[artifacts]` is not required for native
  closure transfer. Coordinator-only nodes with adapters but no builder
  capability need none of those builder prerequisites.
- Cross-node distributed graph builds with remote builders require
  `[artifacts] enabled = true` for graph documents/opaque adapter content and
  fail typed `artifact.unavailable` during remote dispatch/graph transfer
  before lease when disabled; local-only graph dispatch remains possible.
  `BuildStepResultAck`
  carries `retain_outputs`: accepted outputs keep builder GC-root leases and
  serving references through retained `RebuildVerify` acknowledgements until
  the final ack, while rejected/unservable outputs release publication.
  Publication TTL comes from `[store.cleanup].published_root_ttl_secs`.
- Cached output reuse verifies signed `BuildOutputEvidence` against plan trust
  and local identity and rebuilds legacy unsigned cached records. Local/self
  target closure verification requires a bound store-distribution service;
  unbound runtimes fail `capability.precondition`, and remote self-built
  targets are verified on the target before adoption.
- `[build.batching]` defaults to disabled with `max_steps_per_batch = 16` and
  `max_total_slots = 8`; both bounds are 1..=1024. `min_free_bytes` is the
  builder disk preflight floor (typed `build.disk_full`). `lease_ttl_secs` /
  `lease_renew_interval_secs` must satisfy renew < TTL.
- `coordinator_quotas` keys are explicit coordinator identifiers
  (`node:<64-hex>`, `authority:<id>`, authority id or coordinator hex), trimmed
  <=256 without whitespace/control; each grant is 1..=1024 slots. Empty map
  enforces no per-coordinator quota map; non-empty map fails closed for an
  unlisted coordinator (`build.quota_exceeded`) and enables the local one-slot
  idle-coordinator fairness reservation when grants >=2 and global slots >=
  grant count.
- `adapter_settings` is bounded open metadata (<=64 entries, control-free,
  secret-like keys rejected). Nix recognizes `rebuild_verify_names`
  (comma/whitespace-separated derivation names, each <=256 characters) as the
  explicit `RebuildVerify` opt-in; never inferred from derivation JSON.
  `platforms`/`features` are open label lists; remote distributed candidates
  must declare platforms explicitly (local/self candidates use the runtime
  platform when `platforms` is empty). `campaign_retention_secs` is enforced
  on new campaign creation in `start_campaign` (not resume/load, status reads
  or every tick): persisted terminal campaigns
  (`completed`/`failed`/`cancelled`) whose `updated_at.or(started_at)` is
  strictly older than the window are deleted under per-campaign locks where
  configured; active phases, recent/at-boundary terminal campaigns,
  missing/future timestamps, the campaign id being created and busy-locked
  campaigns are retained fail-closed; already-deleted documents are ignored;
  the public prune call returns the deleted count and cleanup errors are
  logged via `warn` without blocking creation; there is no periodic background
  pruner.
- `[gitops.build].distributed`/`verification` defaults and cross-field rules
  are in the GitOps table above: non-default verification requires distributed
  `auto|required`; `auto`/`required` require non-empty `[build].adapters` and a
  runtime adapter registry; `off` omits `distributed_build` and keeps the
  existing GitOps plan/hash path unchanged. `[gitops.pull]` stays unchanged.
- NixOS module: `options.nod.node.build` (null by default; distinct from the
  per-host flake `options.nod.build`) mirrors `BuildConfig` in camelCase:
  `adapters`, `slots`, `leaseTtlSecs`, `leaseRenewIntervalSecs`, `maxParallel`,
  `maxRetries`, `stepTimeoutSecs`, `minFreeBytes`, `campaignRetentionSecs`,
  `pullMode`, `defaultVerification`, `batching {enabled,maxStepsPerBatch,
  maxTotalSlots}`, `coordinatorQuotas`, `platforms` (module default
  `[pkgs.stdenv.hostPlatform.system]`), `features` and `adapterSettings`.
  Setting `node.build != null` appends `build.execute`, `store.serve` and
  `store.pull` to `nodeCapabilitiesEnabled` and renders `[build]` into
  `node.toml`; module assertions require non-empty `adapters` and
  `node.store.serve.enabled = true` (not artifacts).
  `options.nod.node.gitops.build.distributed`/`verification` mirror the GitOps
  fields with assertions (non-off distributed requires `node.build`;
  non-default verification requires distributed non-off; `required` requires
  a configured build adapter). Non-participating runtime nodes leave
  `node.build = null` and receive no `[build]` or build capabilities.
- Runtime state: campaign documents and locks live under
  `<state>/shared/build-campaigns/<campaign-id>.json` and `<id>.lock` (`0660`
  in shared state `2770`, schema version 2, per-campaign exclusive lock);
  private builder lease/fencing/nonce/result state lives at
  `<state>/private/build/state.json` (`0600` in private state `0700`, schema
  version 2, bounded history); content-addressed build graphs/blobs live under
  `<state>/shared/build-artifacts/{graphs,blobs}`. Core store-path state lives
  under `<state>/shared/store` (see State layout). GC-root leases acquired for
  campaign inputs/outputs are released on completion/failure/cancel; release
  is best-effort with logged failures (leftover roots may need manual cleanup).
  `nod build --node-config` binds this configured state root for
  plan/status/cancel/distributed invocation and store/artifact CLI commands
  bind `--node-config` state consistently.
- Schema references: `docs/reference/schemas/node-config.schema.json`
  (`[build]`, `[gitops.build]`), `build_plan`/`build_status`/`build_cancel`/
  `build_builders`/`build_queue`/`build_leases` input/output schemas under
  `docs/reference/schemas/`, and `docs/reference/schemas/protocol/
  build_{lease,lease_ack,claim,progress,cancel,step_result,step_result_ack}.schema.json`.

## Coordinator remote enrollment (ADR-092)

Coordinator enrollment is enabled when `[coordinator] enabled = true` with
`node_id` equal to the node identity key and `[coordinator.enrollment] enabled
= true`. It requires non-empty `trust.tenant` and `trust.trust_domain` and
writes the durable registry to `<state>/private/enrollment-registry.json`
(schema version 1, mode 0600, `enrollment.lock` 0600, atomic temp+fsync+rename)
with rotation/revocation/use records; the shared `coordinator-state.json`
snapshot is unchanged. Cleanup runs at the start of registry reads/mutations
(in-memory for reads) and every 60 seconds in the daemon, persisting expired
pending device/use records and emitting audit/events once. The optional
`remote-enrollment-v1` protocol feature admits active registry devices and
trust anchors to full sessions, pending/rejected/expired/unknown keys carrying
the feature to one-exchange enrollment-only sessions, and refuses revoked
keys; no new trust anchor, policy grant, peer or deployment authority is ever
installed by enrollment.

Operator surface (`groups: Coordinator`, policy-authorized and audited with
`AuditOperation::identity()`; read-only operations are pure):

```text
nod coordinator enrollment status [--state-dir PATH]
nod coordinator enrollment token list [--state active|revoked|expired|all] [--state-dir PATH]
nod coordinator enrollment token issue --kind single-device|batch [--host HOST]
    [--replace-node-id ID] [--max-uses N] [--ttl-secs S] [--token-out PATH] [--state-dir PATH]
nod coordinator enrollment token revoke TOKEN_ID [--reason TEXT] [--state-dir PATH]
nod coordinator enrollment device list [--state pending|active|rejected|expired|revoked|all] [--state-dir PATH]
nod coordinator enrollment device accept NODE_ID [--hostname NAME] [--profile REF] [--state-dir PATH]
nod coordinator enrollment device reject NODE_ID [--reason TEXT] [--state-dir PATH]
```

Catalog ids are `enrollment_status`, `enrollment_tokens`, `enrollment_token_issue`,
`enrollment_token_revoke`, `enrollment_devices`, `enrollment_device_accept` and
`enrollment_device_reject` (default surface 69 operations / 67 MCP tools;
71/69 with `[config_layer]` enabled). `enrollment_token_issue` is never
MCP-exposed because it returns the credential once (`data.token`); with
`--token-out` the result carries `data.token = null` and `data.token_out` and
the file is created exclusively (0600, `O_NOFOLLOW`, fsynced). Credentials,
signatures and token nonces never appear in logs, audit entries, events,
metrics, errors, status or token/device lists; the token id is the only
identifier recorded operationally. Stable `enrollment.*` errors use the
machine-interface error contract and exit codes.

Device mode (`[enrollment] remote = true`, requires the configured node
identity, enabled outbound Iroh and a pinned coordinator id):

- Validates the schema-v1 token file locally (regular file, no symlink, <=16
  KiB, category-only `io`/`json`/`schema` errors) against the pinned
  coordinator, tenant/trust-domain and time window, then runs the exchange in
  a background daemon worker without blocking startup or the control socket.
- Persists the frozen pending flow (display code/label/claimed hostname/labels
  and coordinator pending times) in `<state>/private/enrollment-pending.json`
  (schema v1, 0600); codes are generated at most once per 10 seconds and reused
  across retries/restarts. Pending polling waits
  `min(retry_interval_secs * 2^n, 30)` seconds; retryable errors (`busy`,
  `rate_limited` with retry-after hint, `pending_limit`, `storage`,
  `token_not_yet_valid`, transport/handshake failures) back off up to
  `max_backoff_secs` with ±10% jitter.
- Writes `nod-enroll: state=<state> code=<code|-> label="<label>"
  node=<first-12-hex> expires=<rfc3339|->` to `/dev/console` (ttyS0+tty1), the
  journal, the secret-free `<state>/enrollment-status.json` (schema v1, 0644)
  and an `enrollment_local_state` event on every local state change. Terminal
  errors clear the pending file, set `failed:<code>`, and idle until daemon
  reload or token-file inode/mtime change. Active responses atomically record
  the `EnrolledNode` and hostname key state in `private/identity-state.json`
  without adding trust anchors, peers, policy grants or deployment authority
  and without modifying `used_tokens`.

**Backup and restore (coordinator):** back up
`<state>/private/enrollment-registry.json` together with the coordinator node
identity key (`<state>/private/node.key`), treating both as security-sensitive
state (private permissions, encrypted/offline copies). Restore offline with
the coordinator stopped using an atomic file replace of both files; never edit
or merge registry JSON by hand. Restoring an older backup can make tokens
consumed after that backup redeemable again until expiry/use/revocation state
is restored; operators must understand that risk and revoke/replace all
unexpired tokens (or wait for expiry) after a restore. No registry
rollback-generation anti-replay is part of this slice.

## NixOS module (`modules/nixos/default.nix`)

Exposes `options.nod` (`enable`, `peerEndpoint`, `nodeId`,
`expectedCapabilities`, `roles`, `tags`, `availability` (`always-on` default or
`intermittent`; ADR-090), `dependsOn`, `description`, `build`, `rollout`,
`healthChecks`, `hooks`, `daemon`, `node`, `deviceImage`, `deviceProfile`,
`bootAssessment`).

`options.nod.healthChecks` mirrors `HealthCheckConfig` plus M2.4 options:
`settleSecs` (unsigned, default 0 = immediate verdict; during the window the
target samples every 2 seconds, fails early on a failed required unit or
restart-counter rise, and otherwise judges the final sample) and internal
`origins` (problem label → setting name, filled by profile modules and written
to `/etc/nod/health.json` when `nod.daemon.enable` and
`nod.node.gitops.pull.enabled`; schema `nod-health/v1`; restart counters for
units the switch touched are compared against a post-switch sample).
`.nod.toml` `health_checks` accepts `settle_secs` (and keeps generated origins
from the flake).

`options.nod.deviceImage` (off by default, ADR-096, layout v1) builds a
self-installing installer medium for `x86_64-linux` hosts and owns
`system.build.raw`/`system.build.qcow` when enabled. Options:

- `enable` (`false`), `baseName` (`nod-${hostName}`);
- `install.targetDevice` (null = single eligible disk), `install.unattended`
  (`false`), `install.overwrite` (`empty-only` default or `allow`; `allow`
  requires `unattended = true`), `install.afterInstall` (`reboot`/`poweroff`),
  `install.minDiskSizeMiB` (null = payload NAR * 1.3 + ESP + 1 GiB);
- `layout.espSizeMiB` (128..=4096, default 512), `layout.espLabel` (`NOD-ESP`;
  not `ESP`), `layout.rootLabel` (`nod-root`; not `nod-installer`/`nixos`).

Enabled payload hosts get mkDefault root/boot filesystems by label (ext4 /
vfat `umask=0077`), systemd-boot with EFI variables untouched, and
`/etc/nod/device-layout.json` (`layoutVersion`, `espLabel`, `rootLabel`) used
by the boot-assessment layout pre-check; assertions
require x86_64-linux, matching disk layout, no pinned `nodeId`, no
secret/token/key paths in `/nix/store` and unattended overwrite allow. Output
directories hold `<baseName>.img`/`.qcow2`, `nod-image.json` (`nod-image/v1`,
public `trust` only) and `SHA256SUMS`. `NodConfig` carries a strict camelCase
`DeviceImageConfig` mirror for host discovery (unknown fields rejected). The
installer script reports
`nod-install: result=<installed|already-installed|refused|failed> reason=<code> stage=<stage>`;
installed-same never writes, busy refuses and non-empty disks require
`overwrite = "allow"`. Optional installer seed delivery reads a schema-v1
batch token at `/nod-seed/enrollment.token` on the installer medium ESP (using
an existing mount such as the installer's `/boot` ESP auto-mount, or a
temporary read-only mount), validates schema/kind/pin/non-expiry (`seed-invalid` before writes; pin from
the configured coordinator pin in `install.json`), and copies it after
guard-path verification and before the installed marker rename to
`<target>/var/lib/nod/private/enrollment.token` (0600, owner `nod`); the
medium keeps its seed and qcow2 seed delivery is unsupported. No private
keys/tokens are baked into the image; no Disko, ARM/SD, ISO or bit-for-bit
reproducibility claim. The full contract
is in
[device-images-and-profiles.spec.md](../spec/device-images-and-profiles.spec.md)
and [ADR-096](../adr/096-self-installing-device-image.md).

`options.nod.deviceProfile` (off by default, ADR-097, M2.3) maps one container
image plus settings to a Podman-backed NixOS system using upstream
`virtualisation.oci-containers` (`backend = mkDefault "podman"`, asserted
Podman) and `podman-<name>.service` units. It is a pure NixOS module: no nod
tools, no dependency on `deviceImage`, no change to `healthChecks`, and
`.nod.toml` cannot override it. Disabled hosts emit no profile settings and
keep the same toplevel drv path as with the module disabled; setting
`containers` while disabled fails an assertion. Enabled hosts require at least
one container and validate every setting with `nod.deviceProfile...` assertion
messages. Options:

- `image.name` (fully qualified lowercase `<registry>/<repository>` without
  tag/digest, max 255 characters; registry is `localhost[:port]`, dotted
  domain optional port or `host:port`), `image.tag` (Docker tag metadata;
  required in archive mode), `image.digest` (`sha256:<64 lowercase hex>`;
  required unless archive; exactly one of digest/archive; assertion hint uses
  `skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>`), and
  `image.archive` (in-store OCI/docker archive; opt-in archive mode).
- `registryAuth` (optional; pulled images only): `username`, `passwordFile`
  (absolute runtime path string, safe characters, not `/nix/store`, Nix path
  literals rejected), and `registry` (defaults to the registry part of
  `image.name`). Maps to upstream `login.*`; credentials never enter the
  store, evaluation or logs and work with any runtime secret backend.
- `environment` (attrs of non-secret strings; keys match
  `^[A-Za-z_][A-Za-z0-9_]*$`), `environmentFiles` (list of runtime path
  strings with the same path rules; upstream `--env-file`).
- `stateDir` (default `/var/lib/nod-profile`; absolute safe path, not `/`,
  `/nix/store` or under `/var/lib/nod`). tmpfiles creates it and per-container
  directories `0755 root` and volume directories `0750` owned by the
  container user or root.
- `containers.<name>` (name matches
  `^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$`, unit `podman-<name>.service`):
  `command` (null/list), `entrypoint` (null/string), `ports` (list of
  `{ container; host = container default; protocol = tcp default \| udp;
  address = 127.0.0.1 default IPv4 literal }`, bridge network only, no
  duplicate `(address, host, protocol)`, never edits the firewall),
  `volumes.<v>` (volume name `^[a-z][a-z0-9_-]{0,62}$` to
  `{ path = absolute not / no :; readOnly = false }`, unique container paths,
  mounted from `<stateDir>/<container>/<v>`), `user` (null or numeric
  `{ uid; gid }` 0..4294967294), `network` (`bridge` default, `host`, `none`),
  `restart` (`always` default, `on-failure`, `never`; systemd `Restart=` at
  `mkOverride 90`, always/on-failure add `RestartSec=2s`, `RestartSteps=6`,
  `RestartMaxDelaySec=60s`, `startLimitIntervalSec=0`; never adds no backoff)
  and `resources.memoryMiB` (null or 16..1048576, adds `--memory=<n>m`),
  plus M2.4 `health`:
  `{ enable = true; http = null | { path = "/"; port = null; expectedStatus = 200; };
  tcpPort = null; startupSecs = 30; startTimeoutSecs = 300; }`.
  `health.http`/`health.tcpPort` map to `httpProbes`/`tcpPorts` and require a
  published TCP port or `network = "host"` (refused with `network = "none"`);
  container `podman-<name>.service` units are added to
  `healthChecks.systemd.requiredUnits`; `startTimeoutSecs` sets
  `TimeoutStartSec` at `mkOverride 90`; `settleSecs` defaults to the maximum
  enabled container `startupSecs`; `healthChecks.origins` maps the generated
  problem labels to `nod.deviceProfile.containers.<name>` and its
  `.health.http`/`.health.tcpPort` settings for readable findings.

Pulled images use `<name>@sha256:<digest>` with `pull = "missing"`; archive
mode uses `imageFile` with `pull = "never"` and `<name>:<tag>`. `NodConfig`
carries a strict camelCase `DeviceProfileConfig` mirror (including the health
mirror) shared with `tests/fixtures/device-profile.nod.json`. Limits:
`x86_64-linux` proof, no Docker/rootless/compose, no IPv6 bind addresses,
arbitrary host paths/devices/privileges or image pruning, no Podman native
`--health-cmd` or container log capture, rollback does not restore application
data, no generated forms/UI or existing-repository intent overlays
(CFG-4/CFG-5; the off-by-default CFG-3 `device-container` template and
intent compiler cover greenfield hand-written `nod.deviceProfile`), no
reproducibility claim.
Contract and proof:
[device-images-and-profiles.spec.md](../spec/device-images-and-profiles.spec.md),
[ADR-097](../adr/097-device-profile-module.md) and
[ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md).

`options.nod.bootAssessment` (ADR-099, DEC-4; off unless
`nod.deviceImage.enable` sets the default) adds the base/runtime update and
boot-fallback path. Options:

- `enable` (bool, default `config.nod.deviceImage.enable`);
- `tries` (1..=10, default 3): `boot.loader.systemd-boot.bootCounting = {
  enable = true; tries; }`;
- `requiredUnits` (list of unit names, default `[ "nod-daemon.service" ]`
  when `nod.daemon.enable` is true): units that must stay active with an
  unchanged `NRestarts` counter;
- `settleSecs` (1..=600, default 30), `timeoutSecs` (30..=3600, default
  300), `panicRebootSecs` (1..=300, default 10; adds `panic=<n>` and
  `boot.panic_on_fail`), `rebootOnFailure` (default true);
- `watchdog.runtimeSecs` (null or positive integer, default null): optional
  `systemd.settings.Manager.RuntimeWatchdogSec` for hardware validation;
- `rebootAfterBootChange` (bool, default false): opt-in automatic reboot after
  a healthy switch whose closure changes kernel, initrd or kernel parameters.

Assertions require `boot.loader.systemd-boot.enable = true`, GRUB disabled and
a nixpkgs providing `boot.loader.systemd-boot.bootCounting`/`preferred`
(systemd-boot >= 260). The module installs `nod-boot-check.service` (required
by and before `boot-complete.target`; logs
`nod-boot: result=failed reason=<unit> tries_left=<n>` and reboots while tries
remain, or `result=exhausted` and exits 1 without rebooting; upstream
`systemd-bless-boot.service` removes the counter on success) and
`nod-boot-recover.service` (`OnFailure=` of `nod-daemon` when the standard
daemon module is enabled; reboots while tries remain or when the profile entry
is exhausted and another non-bad entry exists, never for a blessed entry or an
exhausted entry without fallback). The closure contract
`/etc/nod/boot-assessment.json` has schema `nod-boot-assessment/v1`
(`enabled`, `tries`, `requiredUnits`, `settleSecs`,
`rebootAfterBootChange`). `nod.deviceImage` writes
`/etc/nod/device-layout.json` (`layoutVersion`, `espLabel`, `rootLabel`); a
pull permit whose target closure changes layout version or labels is refused
before activation with `gitops.pull_layout_incompatible`. On daemon start the
boot-assessment reconciler classifies `Consistent`, `PendingBless`, `Fallback
{ target, booted }` or `Unknown`; a `Fallback` quarantines the target in the
existing `private/pull-local-rollback.json`, appends a bounded outcome in the
new `private/boot-assessment.json` schema v1 (strict, at most 32 outcomes,
fsync + `.bak`), emits event `boot_fallback`, audit `rollback` with reason
`boot_fallback`, increments `nod_boot_fallback_total`, and activates the booted
closure with `exec.activate action=boot`. Unreadable boot-assessment state
fails closed with `gitops.boot_assessment_state_invalid`. See the
[device base and runtime update guide](../operations/upgrade-path.md); no new
catalog operation or `NodeConfig` field is added (the closure contract carries
the settings).
`options.nod.node.enrollment` mirrors `[enrollment]` (`tokenFile`,
`coordinatorNodeId`, `coordinatorAddresses`, `trustAnchor`, `remote`,
`displayLabel`, `retryIntervalSecs`, `maxBackoffSecs`), and
`options.nod.node.coordinator.enrollment` mirrors `[coordinator.enrollment]`
(`enabled`, `pendingTtlSecs`, `maxPendingDevices`, `maxTokens`,
`rateLimitPerMinute`) with the same bounds and remote-mode assertions.
`options.nod.node.transport.iroh.standalonePortRange` (`{ start; end; }`,
default `null`) mirrors
`transport.iroh.standalone_port_range` and asserts `start <= end`, at most 16
inclusive ports and no overlap with a non-zero `port`; unset omits the field
from the rendered strict `node.toml`.
The separate fleet module (`nixosModules.fleet`) exposes
`services.nod.integrations.<name>` with `provider` (a Nix package derivation
resolved through `lib.getExe`/`meta.mainProgram`, or a string path), `settings`,
`desired` (inline document or path), `apply`, `interval`, `timeout`, `order`,
`env`, `environmentFiles` (projected as `env_files`), `policy`, `dependsOn`
(projected as `depends_on`; unknown names, cycles, independent integrations
with dependencies or being depended on, and backward phase edges fail
evaluation), `failurePolicy` (projected as `failure_policy`) and `runsOn`
(projected as `runs_on`, null schedules on every host). The `nod` output
projects `integrations.<name>.command`, adds provider derivation packages to
`nod-daemon`'s PATH, and checks `environmentFiles` and file-backed `desired`
paths in its `preStart` using interpolated paths so they remain in the unit
closure. The
retired `[providers.<name>]` / `providers` keys are rejected naming
`integrations`.

`options.nod.daemon` holds runtime service/process options only (`enable`,
`socket`, `package`, optional `flakePath`, `configFile`, `policyFile`,
`eventNotify`, `stateDir`, `environmentFiles`, `user`/`group`,
`timeoutStopSec`, `extraArgs`). GitOps worker settings live under
`options.nod.node.gitops` (1:1 with `NodeConfig.gitops`: `remote`, `branch`,
`flakePath`, cadence/backoff/jitter, scope, `strategy`, `batchSize`,
`concurrency`, `failFast`, `autoRollback`, `canaryHoldSecs`,
`requireCanaryHealthy`, `allowDowngrade`, `requireSignature`, `lastHosts`,
`build {pool, allowSelfBuild, allowLocalFallback, maxParallel, distributed,
verification}`, `releaseAuthorizationsDir` and `pull {enabled, actions,
localRollback}`), customer-held authority options `node.authority {kind,
coordinatorNodeId, tenant, authorizationKeys, maxValidityDays}`, distributed
builder config under
`options.nod.node.build` (camelCase mirror of `[build]`; options and defaults
listed in the distributed build subsection above), and integration loop
reconciliation under `options.nod.node.integrations.reconcile` and
`options.nod.node.integrations.maxParallel` (default 2, range 1..=16); the module appends
`desired.gitops` to rendered node capabilities when `node.gitops` is set,
appends `build.execute`/`store.serve`/`store.pull` when `node.build` is set and
never puts GitOps sync/selection flags or `--reconcile-integrations` on the unit
ExecStart. Core store-path distribution is rendered under `nod.node.store.*`:
`nixStoreRoot`, `stateDir`, `serve {enabled, servePaths,
maxConcurrentExports, maxRequestsPerSec, maxBandwidthBytesPerSec,
manifestCacheEntries, tempDir}`, `trust {trustedNodes, trustedNixKeys,
revokedNixKeys, requireManifestSignature, requireNixSignatures,
contentAddressedExempt}`, `limits`, `transfer`, `staging` and `cleanup`; peer
grants use `nod.node.peers.<name>.storeServe`; cache-only Tier 0 path
allowlists use `nod.node.cache.peer.allowStorePaths`. Assertions cover
`daemon.enable` → `package`, `node.state.root == daemon.stateDir`, GitOps
scope → `node.gitops.flakePath` or `daemon.flakePath`, `node.gitops` → scope
or enabled pull, pull → `node.authority`, `node.build` → non-empty adapters +
`store.serve.enabled` (not artifacts), store serving → `store.serve`
capability, `store.pull`/target pulls/builders/`build.execute` nodes →
identity + Iroh (and `store.pull` where applicable), GitOps distributed →
`node.build`/configured adapter and verification → distributed non-off,
integration loop → `daemon.flakePath` or `daemon.configFile`, and the cache/S3/
namespace invariants. It installs:

- `/etc/nod/node.toml` from `options.nod.node` (strict schema), passed with
  `--node-config /etc/nod/node.toml`; runtime-only hosts need no GitOps scope
  and no flake path;
- `/etc/nod/policy.toml` from `daemon.policyFile` (0644) when it is not
  already `/etc/nod/policy.toml`, alongside `--policy` on the daemon;
- one `nod-daemon` systemd unit (`User`/`Group` default `nod`, state dirs
  `0750`/`0700`/`2770`, `UMask 0007`, `RuntimeDirectory=nod`,
  `RuntimeDirectoryPreserve=yes` so activation records/logs and the lock file
  survive daemon stop/restart, `StateDirectory=nod` when under `/var/lib/`,
  PATH bash/coreutils/gawk/git/nix — no SSH packages);
- `StateDirectoryMode 0750`, tmpfiles for root/private/shared, and the
  `nod` system user/group by default.

## Transport and network

- HTTP binary cache (`[cache.http]`, off by default): opt-in inbound TCP
  listener serving the standard Nix binary-cache read/write protocol for one
  configured namespace, with basic/netrc, bearer and agent-token auth
  (mode-0600 hashed auth file), body/rate/concurrency limits and explicit
  `listen = "IP:port"`. It is a compatibility surface, not a nod transport;
  TLS/mTLS termination is not built in and is expected at a reverse proxy.
- Peer store/cache serving and fetching (`store-path-v1`; `[cache.fetch]`,
  `[peers.<name>].store_serve`/`namespaces`) run over the Iroh node protocol
  only (no new listener). Core serving requires `[store.serve].enabled`, the
  `store.serve` capability, `[peers.<name>].store_serve` and a published root/
  closure binding; cache-scope serving requires `[cache] enabled`, peer
  namespace grants and `[cache.peer].allow_store_paths` (empty allows any
  valid local path in an authorized namespace). Tier 0 exports hold temporary
  GC-root leases under `<cache>/tier0-gc-root-leases` and retain no
  persistent chunk copies; Tier 1 staging is ephemeral under `<cache>/stage`
  with a hard quota, TTL/startup cleanup and purge after successful import.
  Per-peer `max_concurrent_requests`/`max_bytes_per_sec` and bounded denial
  accounting apply to core and cache serving; expired publications deny
  chunks as well as manifests/pages. Store-path stream writes time out after
  30 seconds; active streams keep their Iroh connection open despite the idle
  timer, and stale reused client connections are evicted and retried once.
  Upstream HTTP caches configured in `[cache.upstream_http_caches]` are used
  only as explicit read-through fallback sources.
- Iroh (`[transport.iroh]`): UDP-only QUIC endpoint; one per runtime; NodeId
  equals Iroh `EndpointId`; tickets `nod-iroh:v1:<base64url>`; relay modes as
  above; public relays only with `relay_mode = "default"`. `idle_timeout_secs`
  defaults to 60; when `keepalive_interval_secs` is unset the transport derives
  a keepalive of `max(1, effective_idle_timeout_secs / 3)` (20 s at default)
  and an explicit value always wins, keeping long quiet operations such as
  `store.pull` from being idle-closed. Iroh endpoint
  tickets are public addressing metadata (node id plus addresses/relay URL),
  never private key material or credentials; reports/events/audit/metrics/
  logs still omit them, while explicit serve/closure outputs and `store pull
  --source` carry them as addressing inputs. The daemon owns the configured
  fixed bind address/port (`Fixed`, never falls back); if that UDP port is
  already owned (typically by a local `nod-daemon`), binding fails with an
  actionable configuration error naming the address/port and hinting to use
  the daemon control/rollout path, stop the conflicting process, configure
  `standalone_port_range`, or change the node config. Standalone CLI artifact/
  store serving runtimes bind the first free port in optional
  `standalone_port_range` ascending (retrying only address-in-use; exhaustion
  is typed `StandalonePortsExhausted` with bind IP/range/tried ports) and
  propagate their actual endpoint ticket in-band; without a range they keep
  the configured fixed port (`port = 0` ephemeral) and fail with the same
  address-in-use error on conflict. Open the bounded range (at most 16 UDP
  ports) only to fleet peers over the mesh. Outbound-only lazy one-shot CLI
  client endpoints bind an ephemeral local UDP port (`0`) while preserving
  bind IP/IP family/relay mode/identity. Firewall: outbound UDP/QUIC to
  relays/peers, optional inbound UDP for direct paths, and the bounded
  standalone range only when configured. The transport opens no inbound TCP
  listener (the opt-in HTTP cache frontend is separate).
- TLS fallback (`[transport.tls_fallback]`): outbound mTLS/HTTP2 gateway on
  HTTPS, same node protocol, off by default, client certificate derived from
  node key, trust root CA file or compiled Mozilla roots; never SSH and opens
  no listener.
- Out-of-band: runtime installation, initial enrollment-token delivery,
  initial identity/trust material distribution and rescue of unreachable nodes
  are external; remote enrollment (`[enrollment] remote = true`, schema-v1
  token file, coordinator `[coordinator.enrollment]`) is optional. `nod
  bootstrap`/`nixos-anywhere`/`disko` do not exist.

## State layout

Root `<state-dir>` (default `NOD_STATE_DIR` or `/var/lib/nod`) has mode
`0750`, `private/` `0700` with `0600` files (node key, `identity-state.json`,
`operation-journal.json`, `approvals.json` v3, `agents.json` v1,
`audit.jsonl`/`audit.key`/`audit.head`/`audit.lock`, `authority-state.json`,
`platform-policy.json`, `pull-permits.json` (schema version 2),
`release-authorizations.json` (schema version 1, customer-held release floor/
binding/queued authorizations; `.bak` backup), `pull-local-rollback.json`
(schema version 1), `boot-assessment.json` (schema version 1, bounded 32
outcomes and `awaiting_reboot`; `.bak` sibling), `build/state.json` (schema
version 2), coordinator
`enrollment-registry.json` schema version 1 and `enrollment.lock`, device
`enrollment-pending.json` schema version 1 and the installer/device token
file), public `audit.pub` (`0644`) and device `<state>/enrollment-status.json`
(schema version 1, `0644`), and
`shared/` `2770` setgid with `0660` files (`state.json` schema version 3 with
bounded `verified_history`, `gitops-rollout.json` schema version 3 with
integration node states, `sync.lock` for GitOps writers, `runtime.lock` for
any daemon runtime, `events.jsonl` plus `.1..3` rotated at 8 MiB,
`integrations/` (ownership, rollback plan, lock and
`<name>.revisions.json` verified declaration history schema version 1 bounded
to 20, keyed by declaration name; legacy `shared/providers/` is read and
migrated on save), `coordinator-state.json`, generic artifact cache `artifacts/`, build graph/blob
store `build-artifacts/{graphs,blobs}`, campaign documents/locks
`build-campaigns/<campaign-id>.{json,lock}`, core store-path state
`store/{staging,tmp,leases,roots,locks,published.json}` and default namespace
cache under `cache/`). Core store-path state uses
`staging/chunks/<scope>/<2 hex>/<blake3>`, `staging/ops/` (owner/pid/expiry/
needs/touched records), `staging/.lock`, `staging/tmp/`, `tmp/`, temporary
pid-labeled `leases/`, persistent `roots/<sha256(root)>.root`,
`locks/root-*.lock`, `locks/path-*.lock`, `locks/published.lock` and
`published.json`, independent of cache/artifacts. Cleanup is non-destructive
by dead pid/TTL: `staging.ttl_secs` expires operations/chunks,
`cleanup.temp_ttl_secs` expires staging/daemon temp files,
`cleanup.stale_lease_ttl_secs` expires GC-root leases and
`cleanup.published_root_ttl_secs` expires explicit/build/cache publications
(static `serve_paths` do not expire). The cache root (`[cache].cache_dir`, default
`<state.shared>/cache`) holds content-addressed `chunks/`,
`manifests/ns-<namespace>/.../manifest_hash.json`, `variants/`,
`metadata.redb` (index schema version 2; old index/manifest objects are
rejected and require purge/rebuild or repush/refetch), ephemeral Tier 1
`stage/`, optional Tier 1b `peer-cache/`, public-only key lifecycle state
`keys/<namespace>.json` (`0660`), persistent `gc-roots/`, temporary
`tier0-gc-root-leases/` and scratch `tmp/`/`staging/`; with
`[cache.storage] backend = "s3"` immutable objects live in the bucket while
local state keeps index, staging/temp and keys. Private signing key files referenced by `signing_key_paths`
remain `0600` and are never copied into shared state. Legacy root-level
`state.json`, `sync.lock`, `events.jsonl`, `approvals.json`,
`approvals.lock`, `providers/`, `shared/approvals.json` and
`shared/approvals.lock` are rejected; legacy `shared/providers/` integration
state is read with fallback and migrated to `shared/integrations/` on save.

## Governance policy

Policy documents are strict TOML version 1 (`default`, `approvers`, ordered
`rules` with `id`, `actors`, `capabilities`, optional `scope {hosts, tags,
roles}`, `effect`, `require_plan`, `max_hosts`, `windows`, `canary_hold_secs`,
`require_canary_healthy`); unknown fields fail. Layers compose as strict
conjunction: mandatory system `/etc/nod/policy.toml`, local
`--policy`/`NOD_POLICY`/`.nod.toml [defaults].policy`, and signed platform
layer (`<state>/private/platform-policy.json`, verified by
`node.policy.trust_anchors`). Actor/principal patterns: `*`, `user:`, `uid:`,
`group:`, `agent:`/`agent:*`, `platform:<tenant>/<subject>`,
`platform:<tenant>/*`, `platform:*`, `node:<hex>`, `node:*`, `role:`. Reload
is atomic and fail-closed for MCP per call and daemon control/SIGHUP; daemon
unattended activities defer with `cycle_deferred` on denial/window/approval/
plan requirements.

Approvals (CLI-only `nod approve`/`nod approvals`, catalog operation
`approval_request` available to MCP) use
`<state>/private/approvals.json` (version 3, `0600`, private store), are
single-use, expiry-bounded (default 900 s, max 604800 s), bound to capability
and plan hash per catalog descriptor, reject self-approval (including same
agent identity) and support platform-signed assertions consumed once. The
daemon stores audit entries as version 5 hash-chained Ed25519-signed JSONL
(`nod audit --verify`) and forwards signed batches to a configured
`[audit.forward].peer`.

## Operation surface

- 69 catalog operations by default, documented and described by `nod
  capabilities --json` and `docs/reference/schemas/`; enabling `[config_layer]
  enabled = true` adds the read-only CFG-2 operations `config_check` and
  `config_explain`, read-only CFG-4a `config_export`, and the state-changing
  CLI/catalog-only CFG-3/CFG-4a/CFG-4b operations `config_propose`, `config_init`,
  `config_commit`, `config_freeze`, `config_gate` and `config_handover` (78 catalog operations, 70 MCP tools, 38
  read-only tools under `--read-only`; `config_propose`/`config_init`/
  `config_commit`/`config_freeze` are not MCP tools; CFG-4b's
  `exclude-module`/`remove`/`refresh` and `init --upgrade` reuse those catalog
  operations without changing ids or counts). With the gate off
  MCP exposes 67 tools (all except `capabilities_list` and the
  credential-returning `enrollment_token_issue`), 35 read-only tools under
  `--read-only`; no shell/exec/SSH/repl/dashboard tools, no MCP Tasks, no
  HTTP/SSE transport. GitOps
  operations include `sync_status`, `pull_status` (local target pull queue/
  latest result plus additive `local_rollback` and `boot_assessment` status;
  CLI `nod sync pull-status`), `sync_plan`/`sync_apply`
  (return `plan_hash` + optional `gitops_plan`), `fleet_plan` (returns
  `plan_hash` + optional `gitops_plan`), `deploy_apply` (plan-bound) and
  daemon status/metrics/events/ownership/control with optional worker/rollout/
  pull/build fields. Distributed build operations are `build_plan` (read-only
  preview, streaming_events true, required capabilities `exec.eval`+`exec.build`),
  `build_status` (read-only), `build_cancel` (destructive, open approval,
  required `coordinate.plan`), `build_builders`, `build_queue` and
  `build_leases` (read-only inspection); `nod build --plan/--status/--cancel`
  map to these catalog operations while `nod build --distributed` and the
  plain build leaf remain CLI-only `cli_build`. Store operations are
  `store_pull` (path-wise verified closure pull from ordered sources into the
  local Nix store, returning `StorePullReport`) and `store_serve` (publish
  explicit store closure roots and return closure digests/ticket); CLI `nod
  store pull|serve` map to them, while `nod store push|optimize` stay CLI-only
  under `cli_store`. `store_serve` probes for a running local daemon and
  routes publication through capability `store.serve` when present, otherwise
  uses one-shot publication; CLI pull binds Ctrl-C cancellation while MCP
  pulls have no external transport cancel trigger. Cache operations are
  `cache_serve` (generic artifact allowlist, not store closures),
  `cache_status`, `cache_push`, `cache_verify`, `cache_gc`, `cache_pin`,
  `cache_unpin`, `cache_export`, `cache_delete`, `cache_rebuild_index`,
  `cache_peers`, `cache_fetch`, `cache_prefetch`, `cache_keys`,
  `cache_key_rotate`, `cache_key_retire`, `cache_key_revoke`, `cache_scrub`
  and `cache_repair`; all `nod cache ...` CLI leaves delegate to them (no
  separate `cli_cache` capability). `store_pull`/`store_serve` require the
  `store.pull`/`store.serve` node capabilities, are streaming, idempotent,
  open-world state-changing operations, policy/approval/audit gated under
  operation `store`; old closure artifact inputs/flags (`manifest_hash`,
  `source` manifest selectors, `--artifact-id` on `store serve`, etc.) are
  rejected/removed.
- CLI-only leaves are classified exhaustively under `cli_*` capabilities
  (`cli_build`, `cli_check`, `cli_exec`, `cli_dashboard`, `cli_inputs`,
  `cli_metadata`, `cli_update`, `cli_generations`, `cli_gc`, `cli_copy`,
  `cli_eval`, `cli_info`, `cli_reboot`, `cli_secret`, `cli_provider`,
  `cli_integration`, `cli_config`, `cli_store` (`store push|optimize`; `store pull|serve` are
  catalog operations), `cli_graph`, `cli_export`,
  `cli_init`, `cli_iso`, `cli_watch`) and never appear as MCP tools or catalog
  operations; already-enforced CLI commands are delegated to their catalog/
  control layer without double evaluation.
- `nod exec` runs the optional argv-only `exec.command` capability; it has no
  interactive shell/PTY and no `--sudo` flag.

## Cache configuration

The strict `[cache]` section is disabled by default and fail-closed: no
listener, isolated chunks, zstd default, required signatures/trust and bounded
storage. Detailed fields:

- **Core**: `enabled` (false), `namespace` (`default`, 1..=64 lowercase/
  digit/`.`/`_`/`-`), `cache_dir` (absolute; default `<state.shared>/cache`),
  `chunk_pool` (`isolated`|`shared`), `compression` (`zstd`|`none`, default
  `zstd`), `compression_level` (1..=22, default 3; must be unset for `none`),
  `default_compression` (`zstd`|`none`, default `zstd`),
  `upload_txn_ttl_secs` (default 3600), `gc_grace_secs` (default 86400).
- **Chunking/quota/limits**: `[cache.chunking] min/avg/max` (default
  64 KiB/256 KiB/1 MiB; FastCDC v1 rules), `[cache.quota] max_bytes` (10 GiB),
  `max_manifests` (100000), `max_chunks` (1000000), `max_pins` (10000),
  `[cache.limits] max_nar_bytes` (8 GiB), `max_chunk_bytes` (1 MiB; the NixOS
  module constrains it to <=1 MiB), `max_chunks` (633102, aligned with
  `max_manifest_bytes` / minimum canonical chunk descriptor size),
  `max_manifest_bytes` (64 MiB), `max_narinfo_bytes` (1 MiB),
  `max_closure_paths` (100000).
- **HTTP listener** (`[cache.http]`, off by default): `enabled`, explicit
  `listen = "IP:port"` (required when enabled), `read_policy`
  (`public`|`authenticated`, default authenticated; writes always
  authenticated), `auth_file` (absolute mode-0600 JSON v1 with hashed
  `basic`/`bearer` credentials, namespaces and read/write permissions),
  `allow_agent_tokens` (true), `max_body_bytes` (8 GiB),
  `rate_limit_per_sec` (1000, 0 disables), `max_concurrent_requests`
  (1..=1024, default 64), `staging_ttl_secs` (3600), `priority` (30).
- **Trust** (`[cache.trust]`): `trusted_nix_keys`, `trusted_builders`,
  `require_manifest_signature` (true), `require_nix_signatures` (true),
  `allow_unsigned` (false), `conflict_policy` (`reject`|`quarantine`|
  `allow_content_addressed`), `proof_of_possession` (`disabled`|
  `require_on_duplicate`), `require_closure_complete` (true). Cache trust uses
  the same strict CA binding and revocation-aware Nix signature verification
  as core; flat/text CA paths without verified content-digest proof fail
  closed.
- **Upstream HTTP fallback**: `upstream_http_caches` list of `{base_url,
  timeout_secs}` (explicit read-through only; unique base URLs).
- **Peer tiers/staging/fetch/rollout/prefetch**:
  - `[store.serve]` (core config under `[store]`; see node table):
    `enabled` (false), `serve_paths`, `max_concurrent_exports` (1..=64,
    default 4), `max_requests_per_sec` (0 unlimited),
    `max_bandwidth_bytes_per_sec` (0 unlimited), `manifest_cache_entries`
    (1..=4096, default 256), optional absolute `temp_dir`. Cache Tier 0
    additionally requires `[cache] enabled = true`, peer `namespaces` grants
    and cache-only `[cache.peer].allow_store_paths` (empty permits any valid
    local path in an authorized namespace).
  - `[cache.stage]`: `max_bytes` (256 MiB), `max_disk_percent` (1..=90),
    `ttl_secs` (3600), `max_concurrent_transfers` (1..=64, default 4),
    `cleanup_interval_secs` (30).
  - `[cache.fetch]`: `max_parallel_chunks` (1..=64, default 8),
    `max_parallel_sources` (1..=16, default 2), `availability_ttl_secs`
    (300), `availability_max_entries` (1..=100000, default 1024),
    `request_timeout_secs` (30), `quarantine_secs` (60).
  - `[cache.peer]`: `enabled` (false), `max_bytes` (1 GiB),
    `max_disk_percent` (1..=90), non-empty `namespaces` when enabled,
    `allow_store_paths` (cache-only Tier 0 store-path allowlist),
    `ttl_secs` (86400), `max_concurrent_requests` (1..=64, default 8),
    `max_requests_per_sec` (0 unlimited), `max_bytes_per_sec` (0 unlimited),
    `max_manifests` (1..=100000, default 4096), `eviction_policy`
    (`lru`|`fifo`, default `lru`; no pins ever).
  - `[cache.seeding]`: `wave_preference` (true), `rollout_wave`,
    `rollback` (false), `max_chunks_per_peer` (1..=100000, default 64),
    `max_parallel_chunks_per_peer` (1..=64, default 4),
    `publish_availability` (true); advisory TTL-bound coordinator/configured
    availability hints never authorize access.
  - `[cache.prefetch]`: `enabled` (false), non-empty `namespaces` when
    enabled, `allow_store` (false), `allow_tier1b` (false; at least one target
    required), `max_paths` (1..=4096, default 256).
  - `[peers.<name>]`: `namespaces` explicit cache grants (empty = default
    deny), `store_serve` explicit core store-path serving grant (false
    default), optional `max_concurrent_requests` (1..=256) and
    `max_bytes_per_sec` (>0); `expected_capabilities` select advertised tiers
    (`store.serve` Tier 0, `cache.peer` Tier 1b, `cache.serve` Tier 2).
- **Build-through** (`[cache.build_through]`, off by default): `enabled`,
  non-empty `namespaces` and `builders` when enabled; builders
  (`[[cache.build_through.builders]]`) have `node_id`, explicit `endpoint`
  ticket, `capabilities` (default and must include `exec.build` and
  `store.serve`), optional `namespaces` subset, per-builder
  `max_concurrent_builds`/`max_requests_per_sec`/`timeout_secs`; global
  `max_concurrent_builds` (2), `max_requests_per_sec` (0), `timeout_secs`
  (600), `negative_cache_ttl_secs` (60), `negative_cache_max_entries` (256),
  `recursion_budget` (32), `allowed_derivers`/`allowed_store_paths` (empty =
  trust policy only), `min_free_bytes` (0), `sign_outputs` (true). Triggered
  only on an authorized Tier 2 miss with a derivation hint; dispatches
  `exec.build` over Iroh to an explicit trusted builder, verifies builder
  signature/provenance/trust/revocation/closure/chunk/NAR and ingests Tier 2.
- **Signing key lifecycle**: `signing_key_paths` (absolute mode-0600 Nix
  secret key files), `[cache.signing] primary_key`/`overlap_keys` selection;
  public-only state `<cache>/keys/<namespace>.json` (`0660`). Admin
  operations `cache_keys`, `cache_key_rotate`, `cache_key_retire`,
  `cache_key_revoke` (`nod cache keys ...`) are policy/approval/audit/event
  gated; narinfos re-sign on read with active keys, preserve non-revoked
  incoming signatures, retire old server signatures and fail closed on
  revoked keys before serve/import/upstream/build-through.
- **Object storage** (`[cache.storage]`, default `backend = "local"`):
  `s3` selects the S3-compatible backend behind the same `CacheStoragePort`
  conformance contract. `[cache.storage.s3]` is strict: `endpoint`
  (http/https origin), `bucket` (3..=63 lowercase S3-safe), `prefix` (safe
  relative segments), `region` (`us-east-1`), `path_style`,
  exactly one credential pair — absolute 0600 `access_key_id_file` +
  `secret_access_key_file` OR `access_key_id_env` + `secret_access_key_env`
  (never inline; s3 fields must stay default when backend is local) — plus
  `timeout_secs` (30), `connect_timeout_secs` (5), `max_retries` (3),
  `retry_backoff_ms` (200), `multipart_threshold_bytes` (8 MiB),
  `multipart_part_size_bytes` (8 MiB, >=5 MiB) and `read_your_writes` (true).
  Conditional `If-None-Match: *` writes, ETag/size verification, retries,
  multipart retry/abort, bounded HEAD confirmation and typed `cache.s3.*`
  errors apply. Local state keeps only the rebuildable redb index,
  staging/temp and key state; a namespace index is designed for a single
  writer per namespace (deployment invariant for shared storage) and
  rebuildable via `cache rebuild-index` (no distributed lock or multi-writer
  coordination).
- **Scrub/repair** (`[cache.scrub]`): `enabled` (false), `interval_secs`
  (1..=2592000, default 86400), `verify_variants` (true), `auto_repair`
  (false). `cache_scrub`/`nod cache scrub` is read-only non-destructive and
  fails closed on findings; `cache_repair`/`nod cache repair` is destructive,
  policy/approval/audit/event gated, supports `--dry-run`, rewrites manifest
  objects from the index, removes corrupt variants, quarantines corrupt
  chunks, cleans isolated-pool orphans and tombstones unrecoverable paths.

Cache manifests are the shared `StorePathManifest` (namespace external to the
signed manifest); the redb index schema is version 2 and old index/manifest
objects are rejected without migration (purge/rebuild cache state and
rescan/repush as needed). The generated node-config schema is
`docs/reference/schemas/node-config.schema.json`; the NixOS module mirrors all
cache options and enforces namespace/target/S3 assertions (non-empty
peer/prefetch/build-through namespaces, at least one prefetch target, S3
endpoint+bucket and exactly one credential mode, local backend requiring
default S3 fields). Verification checks include `vm-cache` (stock HTTP,
signing rotation/revocation), `vm-cache-peer` (Tier 0/1/2 + HTTP),
`vm-cache-rollout` (seeding/Tier 1b), `vm-cache-build` (build-through over
Iroh) and `vm-cache-fleet` (multi-node direct/relay/prefetch/build-through/
pins/GC/offline/HTTP). Cache TLS termination is not built in, xz/bzip2 codecs
are not supported, S3 uses an offline deterministic test server (no real
cloud tests) and multi-writer S3 coordination is not claimed.

## Verification links

- [Verification matrix](../verification-matrix.md)
- [Core store-path distribution operations guide](../operations/store-distribution.md)
- [Store-path distribution spec](../spec/store-path-distribution.spec.md)
- [Store-path benchmark baseline](../performance/store-path-benchmark.md)
- [Iroh performance baseline](../performance/iroh-baseline.md)
- [Cache benchmark baseline](../performance/cache-benchmark.md)
- [NixOS VM verification spec](../spec/nixos-vm-verification.spec.md)
- [GitOps 2.0 model and plan spec](../spec/gitops-v2-model-and-plan.spec.md)
- [GitOps builder placement and distribution spec](../spec/gitops-builder-placement-and-distribution.spec.md)
- [GitOps rollout state and authority spec](../spec/gitops-rollout-state-and-authority.spec.md)
- [GitOps pull permits spec](../spec/gitops-pull-permits.spec.md)
- [Distributed build core spec](../spec/distributed-build-core.spec.md)
- [Build system adapter contract spec](../spec/build-system-adapter-contract.spec.md)
- [GitOps distributed build spec](../spec/gitops-distributed-build.spec.md)
- [Rebuild verification spec](../spec/build-rebuild-verification.spec.md)
- [Build federation and shared builders spec](../spec/build-federation-and-shared-builders.spec.md)
- [Distributed build benchmark baseline](../performance/distributed-build-benchmark.md)
- [Cache engine/HTTP spec](../spec/cache-engine-and-http.spec.md)
- [Cache tiers/peer spec](../spec/cache-peer-serving-and-tiers.spec.md)
- [Cache trust/build-through/keys spec](../spec/cache-trust-build-through-and-keys.spec.md)
- [Cache operations guide](../operations/cache.md)
- [Cache positioning and limits](../architecture/cache-positioning.md)
- [Agent guide](../agent-guide.md)
