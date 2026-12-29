# Distributed Build D0 Spike — Nix APIs, Materialization, Overhead and Design Validation

Measured on **2026-12-25** (Europe/Berlin; 2026-12-24 23:xx UTC) on
`hom-wrk-01`, against `nod` HEAD
`c9c6e311d884e8e5365f68713577bd2b684589eb` (`develop`, clean tree at start).
This is the D0 evidence behind
[ADR-080](../adr/080-generic-build-graph-protocol-and-adapter-spi.md) and
[ADR-081](../adr/081-distributed-build-leases-fencing-protocol-and-config.md);
the D4 release benchmark baseline, measured numbers, methodology and limits
are in
[distributed-build-benchmark.md](distributed-build-benchmark.md)
(implemented result recorded for ADR-082/ADR-083 as well). This spike is a
historical record from before ADR-084: the old closure-artifact flags and
`cache-peer-v1`/`gitops-permit-v1` references below are not current
configuration/interface; core store-path distribution and its real-Iroh
benchmark are in [store-path-benchmark.md](store-path-benchmark.md) and
[ADR-084](../adr/084-store-path-distribution.md).
No product code was changed; fixtures, scripts and raw JSON results stayed
under `/tmp/opencode/d0-spike/` and temporary stores/processes were cleaned
up. This spike preserves the D0 measurements and historical observations
(including catalog/MCP counts at commit `c9c6e31`; the current catalog after
Distributed Build is 59 operations, 58 MCP tools, 30 read-only tools and 17
streaming operations).

## Environment

| Item | Value |
|---|---|
| Host | `hom-wrk-01` |
| Kernel / arch | `Linux 6.18.68 #1-NixOS SMP PREEMPT_DYNAMIC x86_64` |
| CPU / RAM | Intel(R) Core(TM) i7-9700KF CPU @ 3.60GHz, 8 logical CPUs; 46 GiB RAM |
| Repository | `nod` `c9c6e311d884e8e5365f68713577bd2b684589eb` (`develop`), `target/debug/nod` 4.0.0 |
| Installed Nix | Lix 2.95.4 (`/run/current-system/sw/bin/nix`; `nix-store`/`nix-instantiate` 2.95.4), features `gc, signed-caches`; extra platforms `i686-linux`, `x86_64-v1-linux`, `x86_64-v2-linux`, `x86_64-v3-linux` |
| Flake dev shell | `nix develop /home/philipp/dev/nod`: Lix **2.95.2**, `rustc 1.97.1 (8bab26f4f 2026-07-14)`, `cargo 1.97.0` |
| Flake lock | `flake.lock`: `nixpkgs-unstable` rev `391b592eb44808b3bd0cb80bb71b63a5a118b8bb` (`lastModified` 1787209939) |
| Nix config | `experimental-features = flakes nix-command`; `allow-import-from-derivation = true`; `sandbox = true`; `system-features = benchmark big-parallel kvm nixos-test` |
| Network | Loopback only for Iroh/artifact measurements; no public relay; Nix evaluation/build measurements use `--offline` or `--option substituters ''` |
| CppNix | **Not installed**; no CppNix version matrix exists in the repository. Code comments reference older CppNix compatibility (`ADR-071`, `LocalNixStoreAdapter` path-info formats for Nix 2.33+), so CppNix remains a CI/D1 constraint |

The installed host Nix (2.95.4) and the flake dev-shell Nix (2.95.2) differ
by one patch release. Both were tested; both gave the same JSON shape,
rejection behavior and IFD results described below (dev-shell spot checks:
field keys, multi-output/FOD/feature JSON, CA/impure rejection, cold IFD
failure, unknown `dynamic-derivations` feature, `w64` extraction).
`rustc`/`cargo` versions above are from the flake dev shell.

## Fixtures and scripts (scratch, uncommitted)

All paths below are under `/tmp/opencode/d0-spike/`:

- `fixture/flake.nix`: small Nix fixture using only `builtins.derivation`
  and `/bin/sh` shell builtins (no nixpkgs input, offline-safe).
  Derivations: `leaf` (single output), `parent` (reads `leaf`), `multi`
  (`outputs = [ "out" "dev" ]`), `multiDevParent` (consumes `multi.dev`),
  `fod` (fixed-output `sha256`, flat), `feat`
  (`requiredSystemFeatures = [ "big-parallel" "kvm" ]`), `ca`
  (`__contentAddressed = true`), `impureDrv` (`__impure = true`),
  `ifd`/`ifd2`/`ifd3` (`builtins.readFile` of a derivation), `impureEnv`
  (`builtins.getEnv "HOME"`), `currentSys` (`builtins.currentSystem`), and
  `graph` (reads `parent`).
- `perf/flake.nix`: sample performance graphs with the same shell-only
  pattern. `wN` is N independent leaf derivations plus one root reading all N
  leaves (`w2` = 3 steps, `w64` = 65 steps, `w256` = 257 steps); `cN` is a
  base leaf plus N dependent chain steps (`c8` = 9 steps, `c32` = 33 steps).
- Measurement scripts: `measure_extract.py`, `measure_build.py`,
  `measure_artifacts.py`, `measure_pulls.py`, `measure_raw_nix.py` and
  `run_transfer_proof.sh`; raw results in `results/*.json` and
  `results/transfer_proof.log`.

## 1. Nix graph extraction / evaluation APIs

### Commands and observed shape

```bash
# Full DAG JSON (works for flake attrs, .drv paths, output paths)
nix derivation show -r .#graph

# Not a DAG API: only top-level currently-missing derivations
nix build .#graph --dry-run --json

# Top-level drv path only
nix eval --raw .#graph.drvPath
nix path-info --derivation .#graph

# Store-path input (and custom local store)
nix derivation show /nix/store/<...>-d0-parent.drv
nix derivation show --store /tmp/.../store-b /nix/store/<...>-d0-parent.drv
nix derivation show -r /nix/store/jz4hci421kc003d9yfl60s812sa1fs7h-d0-leaf
```

`nix derivation show -r <installable>` returned a JSON object keyed by
ordinary `.drv` store paths with the complete graph. For normal derivations
the observed top-level keys were:

```
args, builder, env, inputDrvs, inputSrcs, name, outputs, system
```

Examples (`.#leaf`, `.#feat`, `.#multi`, `.#fod`, `.#graph`):

- `inputDrvs` maps each input `.drv` path to
  `{ "outputs": ["out"], "dynamicOutputs": {} }`; `dynamicOutputs` is an
  empty object for ordinary graphs.
- `outputs` maps output names to `{ "path": "..." }`; multi-output `multi`
  had both `out` and `dev` entries and `env.outputs = "out dev"`; consuming
  `multi.dev` (`multiDevParent`) produced
  `inputDrvs["/nix/store/...-d0-multi.drv"].outputs = ["dev"]`.
- Fixed-output `fod` had `outputs.out = { path, hash:
  "03e21237...03867", hashAlgo: "sha256" }` and env
  `outputHash = "sha256-A+ISN7..."`, `outputHashAlgo = "sha256"`,
  `outputHashMode = "flat"`. The JSON `hash` is 64-character hex, not SRI.
- Required features were in `env.requiredSystemFeatures = "big-parallel kvm"`
  (a whitespace-separated string), not a top-level JSON field.
- `system` is both top-level and in `env`; `builder`/`args` are top-level.
- `-r` on a store output path resolved its deriver and returned the graph
  (`leaf` graph = 1 node; `parent` `-r` = 2 nodes). `--read-only` is not a
  flag of `nix derivation show` (`error: unrecognised flag '--read-only'`);
  `nix eval --read-only` accepts it and avoids writing `.drv` files, but
  `nix derivation show` needs materialised `.drv` files.
- `nix build --dry-run --json` on `w64` produced one top-level JSON entry
  and omitted already-valid/input steps; it cannot be used to extract the
  DAG. On the graph fixture after `leaf` was built, dry-run reported only the
  two missing derivations (`parent`, `graph`) rather than the full three-step
  graph.

### Classification cases

| Case | Detection / representation on Lix 2.95.2/2.95.4 | Adapter/D0 classification |
|---|---|---|
| Normal derivation | JSON fields above; `inputDrvs`/`outputs`/`system` | Distributable step |
| Multi-output | `outputs` map with every name; dependent `inputDrvs.*.outputs` lists selected names | Distributable; output refs by name; packaging choice open (see below) |
| Fixed-output (FOD) | `outputs.*.hash`/`hashAlgo` + env `outputHash*` | FOD/network class; allowed only under explicit FOD/network policy; expected content hash verified |
| Required features | `env.requiredSystemFeatures` split on whitespace; e.g. `big-parallel kvm` | Open feature requirements; check eligibility before dispatch. Test with `--option system-features 'benchmark'` failed locally: `error: a 'x86_64-linux' with features {big-parallel, kvm} is required ... but I am a 'x86_64-linux' with features {benchmark}`; host with both built successfully |
| IFD | With `--option allow-import-from-derivation false --option eval-cache false`, evaluation exits 1 before build: `error: cannot build '/nix/store/<...>-d0-ifd3-data.drv^out' during evaluation because the option 'allow-import-from-derivation' is disabled`; output path was not created. With default setting evaluation actually ran `building '/nix/store/<...>-d0-ifd-data.drv'...` and succeeded | Not distributable / fallback (`auto`) or typed failure (`required`); never allow IFD builds during plan |
| IFD + eval cache caveat | After a prior successful default `nix derivation show .#ifd3`, repeating with `--option allow-import-from-derivation false` **without** `eval-cache false` exited 0 from cached evaluation; adding `--option eval-cache false` failed as above. (`nix eval --raw .#ifd3.drvPath` failed in the same cached state, but `nix derivation show` did not.) | Planner must disable eval cache or otherwise force fresh IFD detection; do not rely on the IFD option alone |
| Impure derivation | `__impure = true`: `error: impure derivations are not supported in Lix`; `impure-derivations` experimental feature is reported unknown | Reject/typed unsupported |
| Pure vs `--impure` | `builtins.currentSystem`: pure flake eval `error: attribute 'currentSystem' missing`; `--impure` returns `x86_64-linux`. `getEnv "HOME"` in pure eval yields empty args `echo ""`; `--impure` yields `echo "/home/philipp"` and a different `.drv` path (`rapp...` vs `42pm...`) | Adapter never passes `--impure`; explicit impure requests/shapes unsupported. No marker in pure derivation JSON identifies source expressions that call impure builtins (pure value simply empty): documented risk; pure-mode graph is deterministic |
| CA derivation | `__contentAddressed = true`: `error: ca derivations are not supported in Lix` on both 2.95.2 and 2.95.4; `ca-derivations` experimental feature is unknown | Reject on Lix (`build.adapter_unsupported`/not distributable). CppNix CA fixture remains CI/D1 constraint; ContentAddressed verification applies to FOD known hashes today, or validated CA support if added |
| Dynamic derivation | `dynamic-derivations` experimental feature is unknown on both versions; no dynamic fixture could be created. JSON reserves `inputDrvs.<drv>.dynamicOutputs` (empty map on normal graphs) | Reject any non-empty `dynamicOutputs`/unsupported shape; CppNix dynamic fixture remains CI/D1 constraint |
| Single-step / deep chain / huge graph | `leaf` graph = 1 node; `c32` = 33 nodes; `w256` = 257 nodes/210,460 bytes JSON; no cycles in valid graphs | Distributable; large graphs should be stored as content-addressed artifacts referenced by digest (protocol frame limit is 8 MiB) |

Evaluation side effect observed: `nix derivation show` / `nix eval` copy a
path-flake source into the store and instantiate `.drv` files; `nix eval
--read-only` computed a fresh `.drv` path without writing the `.drv` file
(verified path absent), but graph extraction needs materialised `.drv` files.
No build outputs were created by graph extraction unless IFD was allowed.

### Extraction timings

Measured with `python3 /tmp/opencode/d0-spike/measure_extract.py` on system
Lix 2.95.4, `nix derivation show -r .#wN` (5 warm runs, 3 runs with
`--option eval-cache false`; wall clock includes Nix process startup). `wN`
graphs are N leaves + root; `c32` is chain base + 32 steps.

| Graph | Nodes / edges | JSON bytes | Warm median (min–max) | Cold `eval-cache false` median (min–max) |
|---|---:|---:|---:|---:|
| `w2` | 3 / 2 | 2,224 | 55.16 ms (52.24–59.57) | 57.56 ms (53.11–58.38) |
| `w8` | 9 / 8 | 6,970 | 52.06 ms (50.96–56.51) | 55.84 ms (50.29–58.57) |
| `w16` | 17 / 16 | 13,479 | 53.42 ms (50.95–59.17) | 52.45 ms (51.78–61.78) |
| `w64` | 65 / 64 | 52,215 | 57.66 ms (54.86–59.81) | 66.80 ms (65.85–67.91) |
| `w256` | 257 / 256 | 210,460 | 73.85 ms (72.14–76.22) | 100.93 ms (100.67–108.51) |
| `c32` | 33 / 32 | 27,223 | 54.03 ms (53.20–56.54) | 56.76 ms (54.78–61.26) |

For `w64`, one-shot comparisons: `nix build --dry-run --json` 66.18 ms
(1 top-level entry), `nix eval --raw .#w64.drvPath` 65.08 ms,
`nix path-info --derivation .#w64` 52.35 ms. Extraction is ~50–60 ms
startup-dominated for small/medium graphs, growing to ~101 ms cold at 257
steps (~0.2 ms/step); JSON is 210 KB at 257 steps. The dev-shell Lix 2.95.2
one-shot `w64` cold extraction took ~73 ms wall (`time`) and returned 65
nodes.

## 2. Per-step local execution and materialization proof

The proof uses existing nod artifact primitives (signed `ArtifactManifest`,
BLAKE3 chunk verification, Nix signature verification, `iroh-blobs` over a
loopback Iroh endpoint, idempotency journal, GC root creation) and two custom
chroot stores (`nix --store <root>`, unprivileged user; logical paths remain
`/nix/store/...`). Clean run:
`bash /tmp/opencode/d0-spike/run_transfer_proof.sh` (log in
`results/transfer_proof.log`).

1. **Build leaf step in store A and sign it**

   ```bash
   nix build --store /tmp/opencode/d0-spike/store-a .#leaf \
     --no-link --print-out-paths
   # /nix/store/jz4hci421kc003d9yfl60s812sa1fs7h-d0-leaf
   nix store sign --store /tmp/opencode/d0-spike/store-a \
     --key-file .../nix-signing.key /nix/store/jz4hci421kc003d9yfl60s812sa1fs7h-d0-leaf
   ```

   Leaf NAR size 128 bytes; output file contains `leaf-payload`; metadata
   carried a `d0-spike-1` signature.

2. **Export/serve and pull through nod artifact plane over Iroh**

   ```bash
   # Source config: artifacts.enabled, nix_store_root=store-a, trusted target
   # node id and Nix public key; serve_store_paths=[leaf]
   NOD_STATE_DIR=.../source-state nod --json store serve \
     --flake /tmp/opencode/d0-spike/fixture --node-config .../source.toml \
     --path /nix/store/...-d0-leaf --artifact-id d0-leaf
   # manifest_hash=<...>, serving_node_id=<source node id>,
   # size_bytes=296, chunks=1, nix_store_path=/nix/store/...-d0-leaf

   nod daemon --node-config .../source.toml --state-dir .../source-state \
     --socket .../source.sock                    # runtime-only serving daemon
   nod --json daemon status --socket .../source.sock   # Iroh ticket
   NOD_STATE_DIR=.../target-state nod --json store pull \
     --flake /tmp/opencode/d0-spike/fixture --node-config .../target.toml \
     --source <daemon ticket> --manifest-file .../leaf-manifest.json \
     --idempotency-key d0-leaf-pull
   ```

   Pull result: `imported_paths=["/nix/store/jz4...-d0-leaf"]`,
   `chunks_downloaded=1/1`, `bytes_downloaded=296`, non-null GC root under
   target artifact cache; `nix-store --store .../store-b --check-validity
   /nix/store/jz4...-d0-leaf` succeeded and the imported file contains
   `leaf-payload`. (With the explicit target `node_config` we also had to set
   `NOD_STATE_DIR` to a writable directory; see CLI wiring finding below.)

3. **Build dependent parent step in store B using the materialized output**

   ```bash
   nix eval --store /tmp/opencode/d0-spike/store-b --offline --raw .#parent.drvPath
   # /nix/store/5h7vrxv4glj4hqssfw0si4xyi6v4w89w-d0-parent.drv
   nix-store --store /tmp/opencode/d0-spike/store-b \
     --realise /nix/store/5h7vrxv4glj4hqssfw0si4xyi6v4w89w-d0-parent.drv \
     --option substituters ''
   # built only ...-d0-parent.drv -> /nix/store/5prywdarc2252wv53x8v98817h54mcac-d0-parent
   ```

   Parent output content was `leaf-payload|parent` (proof it read the
   transferred leaf output). Store B build logs contained 1 file (the parent
   only); no leaf build log existed in store B, so the leaf output was reused
   from the artifact transfer rather than rebuilt. `nix eval --store` added
   the parent/leaf `.drv` files to store B without building; `nix-store
   --realise` then executed only the parent step.

## 3. Overhead measurements

### Per-step local execution vs plain `nix build`

`python3 /tmp/opencode/d0-spike/measure_build.py`: each trial used fresh
chroot stores, `--offline`/`--option substituters ''`, and the same fixture
graph. Plain baseline was one `nix build --store <fresh> --offline --no-link
--print-out-paths .#wN`. Stepwise serial simulation was: `nix eval --store
<fresh> --offline --raw .#wN.drvPath` (instantiate drvs, no builds) +
`nix derivation show -r .#wN` (server-side extraction) + one `nix-store
--store <fresh> --realise <drv> --option substituters ''` per derivation in
topological order. No network/transfer was involved in the stepwise loop;
this isolates local per-step scheduling/process overhead. Trials: w2 5,
w8/w16 3, w64 2. Times are wall-clock milliseconds; medians shown.

| Graph (steps) | Plain `nix build` median | Stepwise serial orchestrated median | Ratio | Per-step realise mean (median) | Per-step no-op invoke mean (median) |
|---|---:|---:|---:|---:|---:|
| `w2` (3) | 76.86 ms | 268.37 ms | 3.49× | 63.69 ms | 19.75 ms |
| `w8` (9) | 116.81 ms | 644.45 ms | 5.52× | 62.96 ms | 19.76 ms |
| `w16` (17) | 184.88 ms | 1,153.41 ms | 6.24× | 62.91 ms | 19.82 ms |
| `w64` (65) | 536.38 ms | 4,195.47 ms | 7.82× | 63.05 ms | 19.87 ms |

Stepwise breakdown for `w64`: eval 39.25 ms median, graph show 57.79 ms,
sum of 65 realises 4,098.42 ms. The plain `nix build` benefits from Nix's own
parallel scheduling inside one process; serial per-step CLI invocation pays
~20 ms per no-op/store check and ~63 ms per tiny sandboxed build. A
distributed scheduler must run independent ready steps in parallel and batch
small steps per lease/builder (design brief §3.3); distributed network
transfer cost is additional and not included here. Initial trials without
`--option substituters ''` showed ~450 ms per step from substituter lookups;
all numbers above have substituters disabled.

### Artifact handling overhead

`python3 /tmp/opencode/d0-spike/measure_artifacts.py`,
`measure_pulls.py` and `measure_raw_nix.py`. Small artifact is the leaf
output (NAR 128 B, payload/Nix export stream 296 B, 1 chunk); large artifact
is a deterministic pseudo-random 8 MiB file stored via `nix-store --add`
(NAR 8,388,720 B, payload 8,388,832 B, 9 chunks: 8×1 MiB + 224 B). Both were
signed with a Nix key and served by a runtime-only source daemon with
`[artifacts].enabled`, explicit `trusted_nodes`/Nix public key, loopback Iroh;
targets pulled into fresh custom stores/state/caches through `nod store
pull` with inline signed manifests.

| Operation | Small (leaf, 296 B payload) | Large (8 MiB NAR, 9 chunks) |
|---|---:|---:|
| `nod store serve` export CLI cold | 79.44 ms | 482.78 ms |
| `nod store serve` export CLI warm | 66.85 ms | 477.30 ms |
| `nod store pull` CLI over Iroh, fresh target (3 runs) | 180.45 / 160.83 / 158.47 ms | 865.87 / 866.68 / 861.77 ms |
| Raw `nix-store --export` baseline (3 runs) | 16.40–17.02 ms (296 B) | 34.67–35.13 ms (8,388,832 B) |
| Raw `nix-store --import` baseline (3 runs) | 20.58–22.71 ms | 72.40–74.06 ms |

All three pulls reported `valid: true` for the imported store path, with a
new GC root. End-to-end CLI pull for 8 MiB is ~9.2–9.7 MiB/s including
process/state startup, Iroh endpoint/handshake, manifest/chunk handling,
trust/Nix signature verification and real Nix import; the earlier in-process
cache-engine benchmark (`docs/performance/cache-benchmark.md`) measured
~95 MiB/s for an 8 MiB NAR with a fake import, so the difference here is real
Nix export/import plus CLI/Iroh/trust overhead, not an apples-to-apples
engine regression. For small steps, fixed CLI/state/endpoint cost dominates
(~140–180 ms pull; raw Nix import ~21 ms), reinforcing the need for batching
small steps/artifacts per lease/builder.

Manifest observations: `ArtifactManifest.created_at` changes on every export,
so the sample leaf's `manifest_hash` differed between cold and warm exports
while content/chunk hashes were unchanged. Plans and output identity must use
canonical content/NAR digests, not timestamped manifest hashes; idempotency is
keyed separately. `ArtifactManifest` currently supports one root store path
and closure metadata; multi-output steps need per-output artifact references
or a future multi-root extension (open question reported below).

## 4. Validation against existing nod primitives

Checked against the current tree (paths/lines are at `c9c6e31`):

- **Protocol feature negotiation**. `nod-node/1` optional features are
  advertised in `nod-infrastructure/src/node_protocol.rs:59-63`
  (`cache-peer-v1`, `gitops-permit-v1`; `capabilities-v1` required).
  `build-graph-v1` fits as another optional feature with a sender/peer check
  like `require_gitops_permit_feature` (`node_protocol.rs:82-93`) and
  permit-style dispatch/feature rejection (`:716-792`, client
  `:1427-1450`). No required-feature change is needed.
- **Message name conflict**. `nod-protocol/src/messages.rs:1452` and
  `:1487` already define `BuildRequest`/`BuildResult` with tags
  `build_request`/`build_result` (and schema snapshots
  `docs/reference/schemas/protocol/build_request.schema.json`,
  `build_result.schema.json`). The brief's proposed `BuildResult`/
  `BuildResultAck` cannot reuse those names; D0 proposes `BuildStepResult`/
  `BuildStepResultAck`. Existing `LeaseRenew`/`LeaseRevoke`/`LeaseAck`
  (`messages.rs:1731-1897`) are desired-state authority messages and must
  not be reused for per-step build leases. Frame size is 8 MiB with strict
  canonical JSON limits (`nod-protocol/src/codec.rs:16-24`), so large graphs/
  evidence/logs must be content-addressed artifacts referenced by digest.
- **Signed permit/trust precedent**. `GitOpsPermit` (`nod-domain/src/permit.rs`)
  and `accept_gitops_permit` (`nod-application/src/remote_security.rs:524-606`)
  provide the exact pattern for signed, TTL-bounded, tenant/trust-domain
  bound, nonce/replay-checked, peer-bound, persisted write-ahead messages
  (`ReplayGuard` in `nod-domain/src/trust.rs:981`, clock skew 60 s at
  `:24`; private state pattern in
  `nod-infrastructure/src/state/pull_permit.rs`). The build lease/result
  verification should follow this pipeline; `RemoteSecurityService` currently
  has private checks and a pull-permit runtime slot, so build support extends
  that service/config rather than adding a parallel trust model.
- **Lease/fencing primitives**. `AuthorityState` (`nod-domain/src/authority.rs`)
  provides monotonic epoch/desired-state version, one active desired-state
  lease, renew-only-extends-expiry, revoke and stale-epoch rejection, plus
  protocol `LeaseRenew`/`LeaseRevoke`/`LeaseAck` handling
  (`node_protocol.rs:678-714`). It cannot represent many concurrent
  per-step leases/fencing tokens/campaign histories; D2 needs dedicated
  typed build lease/campaign state while reusing the epoch/sequence/nonce/
  expiry/clock-skew conventions. Shared/private state helpers exist
  (`nod-infrastructure/src/state/shared.rs`: atomic shared 0660/private 0600
  writes) and `PrivatePullPermitStore` is the schema-versioned private
  persistence precedent.
- **Capability/policy gap**. `policy_capability_for_node`
  (`nod-application/src/governance.rs:187-205`) maps unknown capabilities to
  `fleet_status` via `_ => FleetStatus`. A new `build.execute` builtin
  (`nod-domain/src/capability.rs` `builtin`/`builtin_descriptors`) must get
  explicit policy mapping entries and policy coverage tests, otherwise
  authorization falls through to the wrong capability. Policy rules support
  open capability globs/actors/scopes/windows/`max_hosts` and
  `plan_required` (`nod-domain/src/governance.rs:223-325`); approvals bind
  `plan_hash` (`ApprovalAssertion`, `nod-domain/src/trust.rs:622+`), and
  `LocalCapabilityHandler` checks capability/plan hash/approval
  (`nod-infrastructure/src/execution.rs` authorization path). No generic
  quota/rate policy fields exist; builder slots/quotas are builder-local
  config/state plus explicit grants.
- **Catalog and observability**. Catalog is the single source
  (`nod-application/src/catalog.rs`); adding build operations/tool DTOs
  requires updating hardcoded MCP surface tests (51 tools at
  `catalog.rs:1706-1718`, 51/24 at `src/commands/mcp.rs:470,488`), CLI policy
  coverage, and both schema snapshot suites (`UPDATE_SCHEMAS=1 cargo test
  --test schema_snapshots`). `Event` is a closed enum
  (`nod-domain/src/event.rs:99+`, `as_str` 604-641); `RuntimeMetrics` and
  `RuntimeWorkersSnapshot` are additive (`nod-domain/src/control.rs:275-353`);
  Prometheus rendering is manual (`src/commands/daemon.rs:858+`); audit
  operations are open validated strings (`nod-domain/src/audit.rs:28-120`).
  Generic usage/metering exists only for the cache engine
  (`nod-domain/src/cache/model.rs:1535-1670`,
  `nod-domain/src/ports/cache.rs:109+`); build usage needs a generic
  campaign/step/builder usage model/port extension.
- **Config/module validation**. `NodeConfig` is strict
  `deny_unknown_fields` (`nod-domain/src/node_config.rs:35-83`) and has no
  `[build]` section. Top-level `[lease]` is already desired-state authority
  lease config (`LeaseConfig`, `:1642-1680`); build lease timing must be
  nested under `[build]` (e.g. `lease_ttl_secs`/`lease_renew_interval_secs`).
  `GitOpsBuildConfig` (`:1417-1505`) currently has only pool/self/fallback/
  max_parallel; extend with `distributed`/`verification` and strict
  cross-field validation. NixOS module has `options.nod.node.gitops.build` at
  `modules/nixos/default.nix:2664-2703` and rendered `gitops.build` at
  `:377-382`; `nodeCapabilitiesEnabled` (`:57-60`) currently only appends
  `desired.gitops`, not `build.execute`. Existing `options.nod.build` at
  `:491` is the flake per-host build option (distinct from a new
  `nod.node.build` runtime builder option; naming must stay unambiguous).
  Module-eval fixtures (`flake.nix` moduleCheck) have exact capability/TOML
  assertions that need updating/adding cases; old daemons reject new
  `[build]` in `node.toml` via `deny_unknown_fields`, so rollout order
  matters. `nod.daemon` remains the single runtime service.
- **CLI state/config binding finding**. `nod store serve`/`pull` failed as an
  unprivileged user when given `--node-config` with
  `state.root=/tmp/...`: `configuration error: cannot prepare state layout
  /var/lib/nod: Permission denied`. `start_runtime` uses the provided
  `--node-config` (`src/commands/artifacts.rs:50-77`), but
  `build_operations_context` calls `governance.production(flake_path)`
  without the node config (`src/commands/artifacts.rs:81-93`) and
  `Governance::load` uses `default_state_dir()` (`NOD_STATE_DIR` or
  `/var/lib/nod`; `nod-engine/src/wiring.rs:297-333`). Setting `NOD_STATE_DIR`
  made the proven commands work. Distributed-build CLI paths must bind the
  node config state/artifacts/trust consistently in D2/D3.
- **Artifact plane gaps**. `ArtifactService` exports/pulls signed closures,
  validates BLAKE3 chunks, Nix signatures and trust, registers GC roots and
  journals idempotency; `NixStorePort` exposes `has_store_path`/closure
  verification/available bytes (`nod-domain/src/ports/artifact.rs:130-180`).
  It has no GC-root release operation (import always adds a root at
  `nod-infrastructure/src/artifacts/nix.rs:648-665`), so campaign GC-root
  leases/release need a new port/API. Multi-output steps need one artifact
  per output or a manifest extension (`ArtifactManifest` has single
  `nix_store_path`/`nix` closure and timestamp `created_at`,
  `nod-domain/src/artifact.rs:446-476`).

## 5. Generic graph protocol vs Nix remote-store-over-Iroh

Recommendation (recorded in ADR-080): **generic graph protocol first; Nix
adapter executes steps locally; remote-store-over-Iroh deferred as a possible
future separate adapter.**

| Aspect | Generic graph protocol + Nix adapter | Nix remote-store over Iroh adapter |
|---|---|---|
| Core reuse | Reuses nod leases/fencing, Ed25519 permits, artifact plane, policy/approvals/audit/events/metrics, runtime-only nodes, existing G2 fallback | Needs a Nix remote-store/daemon wire-protocol bridge over Iroh; bypasses or duplicates nod lease/fencing/trust/verification/audit |
| Build-system scope | Build-system-agnostic SPI; test adapter can prove non-Nix execution | Nix-specific; other build systems need separate adapters |
| Version risk | Small observable CLI JSON/eval surface; Lix 2.95.2 and 2.95.4 agree; explicit rejection of unsupported shapes | Nix/Lix daemon remote-store wire protocol and feature skew (CA/dynamic/impure already diverge) |
| Scheduling | Core scheduler must parallelise/batch; measured serial per-step CLI overhead (~20 ms no-op, ~63 ms tiny step) | Nix schedules internally/parallel (plain 65-step build ~0.54 s vs serial per-step ~4.2 s), but assignment/provenance/verification still needed |
| Trust/verification | Explicit signed builder evidence, content/NAR digest verification, rebuild verify, policy binding | Output trust tied to Nix store/substituter trust; no native nod lease/fencing or per-step verification modes |
| Migration/fallback | `off` keeps existing G2 closure build unchanged; `auto` falls back before build | Would introduce a second remote-build execution path and new protocol compatibility surface |

The generic protocol's cost is explicit and manageable with D2 scheduling
concurrency/batching and artifact batching; the remote-store alternative
conflicts with nod's trust/authorization model, build-system neutrality and
Lix feature reality. A remote-store adapter can be revisited later if a
concrete Nix-native use case justifies the protocol bridge.

## 6. Open risks and proposed brief refinements

These are proposed details for the binding design brief; the brief file was
not modified and awaits lead approval before D2 code:

1. **Message names (section 4).** Replace the proposed
   `BuildResult`/`BuildResultAck` with `BuildStepResult`/`BuildStepResultAck`
   because `nod-node/1` already has `build_request`/`build_result`
   (`nod-protocol/src/messages.rs:1452,1487` and schema snapshots). Keep
   desired-state `LeaseRenew`/`LeaseRevoke`/`LeaseAck` separate; use
   `BuildProgress` (or explicitly `BuildLeaseRenew`) for build lease renewal.
   Proposed text: "`BuildStepResult` (+ `BuildStepResultAck`): signed
   terminal result/evidence/output artifact refs/status/usage; idempotent;
   coordinator acknowledges or rejects with typed reason."
2. **Build lease config placement and module name (section 7.1).** Top-level
   `[lease]` is existing desired-state authority lease configuration
   (`LeaseConfig`); specify build lease TTL/renewal under `[build]` (e.g.
   `lease_ttl_secs`/`lease_renew_interval_secs` or `[build.lease]`). Choose
   module option `nod.node.build` and explicitly note it is distinct from the
   existing flake per-host `options.nod.build` (`buildHost`/substituters)
   at `modules/nixos/default.nix:491`. Extend `nodeCapabilitiesEnabled`
   (currently only appends `desired.gitops`) to append `build.execute` when
   builder config is rendered.
3. **Multi-output artifact packaging + GC-root release (sections 2.2/5).**
   Existing `ArtifactManifest` is single-root and `NixStorePort` has no
   GC-root release; propose one artifact per output/closure with evidence
   listing all output refs, and an explicit GC-root lease/release port/API
   for campaign inputs/outputs (release on success/failure/cancel). Lead
   decision needed before D2 state/artifact code.
4. **RebuildVerify eligibility (section 5).** Nix derivation JSON has no
   static determinism/reproducibility marker. State explicitly how the Nix
   adapter marks steps rebuild-comparable (e.g. adapter metadata/allowlist
   or policy opting in non-FOD pure derivations; FOD/CA use content hashes)
   and that rebuild mismatch is a typed failure; do not infer determinism
   from graph shape.
5. **Impure/pure-mode detection (section 9).** The adapter can only guarantee
   pure evaluation (never `--impure`), reject `__impure`/unsupported shapes
   and fail on `builtins.currentSystem`; it cannot statically detect a source
   expression that calls `getEnv` and silently evaluates to empty under pure
   mode. Document this as a pure-mode limitation and classify any
   request/requirement for impure evaluation as not distributable before
   planning.
6. **IFD detection robustness (section 2.2).** Require the Nix planner to
   evaluate with `allow-import-from-derivation = false` **and** disable/reuse-
   bust the Nix evaluation cache (`--option eval-cache false` or equivalent),
   because D0 observed a cached `nix derivation show` succeeding with IFD
   disabled after a prior default evaluation. Also note evaluation writes
   `.drv`/path-source metadata into the store (no output builds) and needs
   GC-root management for campaign source/derivations.
7. **ContentAddressed scope on Lix (sections 2.2/5).** Lix 2.95.x rejects CA
   derivations (`ca derivations are not supported in Lix`); ContentAddressed
   mode is therefore FOD/content-hash verified in this environment, with CA
   derivation support requiring a validated CppNix runtime/adapter. State
   that unsupported CA/floating shapes are typed `not_distributable`/
   `build.verification_unsupported`, never downgraded.
8. **CLI state-dir binding and manifest timestamp (sections 5/7.2).**
   `nod store serve/pull` currently ignore `--node-config` outside artifact
   runtime startup and require `NOD_STATE_DIR`/writable `/var/lib/nod`; fix
   in D2/D3 distributed CLI paths. Artifact manifest `created_at` makes
   `manifest_hash` non-deterministic across exports; keep timestamped
   manifests out of `plan_hash`/output identity and use content/NAR digests.
9. **CppNix validation constraint.** Only Lix 2.95.2 (flake dev shell) and
   Lix 2.95.4 (host) were available; CA/dynamic/impure fixtures and CppNix
   compatibility remain CI/D1 tests before any version-specific admission.
