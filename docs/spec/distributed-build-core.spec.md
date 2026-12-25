# Distributed Build Core (D2)

Status: implemented by Phase D2; extended by Phase D3
(`gitops-distributed-build.spec.md`, `build-rebuild-verification.spec.md`,
`build-federation-and-shared-builders.spec.md`). Related: ADR-080, ADR-081,
ADR-053, ADR-064.

## Protocol `build-graph-v1`

`nod-node/1` advertises optional feature `build-graph-v1` alongside
`cache-peer-v1` and `gitops-permit-v1`; `capabilities-v1` remains the only
required feature. Build messages are refused with typed
`capability.version_mismatch` when the feature was not negotiated; there is no
silent downgrade. Wire tags are distinct from existing `build_request` /
`build_result`:

- `build_lease` (`BuildLease`), `build_lease_ack` (`BuildLeaseAck`)
- `build_claim` (`BuildClaim`)
- `build_progress` (`BuildProgress`, heartbeat + lease renewal request)
- `build_cancel` (`BuildCancel`)
- `build_step_result` (`BuildStepResult`), `build_step_result_ack`
  (`BuildStepResultAck`)

Every message is strict canonical JSON (`deny_unknown_fields`, bounded
collections/text), carries tenant/trust-domain binding, nonce, validity window
and an Ed25519 signature over canonical fields excluding `signature`.
Verification enforces signature, tenant/trust binding, authenticated peer and
builder/coordinator identity binding, bounded clock skew
(`MAX_CLOCK_SKEW_SECS`), nonce replay and active lease fencing/epoch/sequence.
Schemas are generated under `docs/reference/schemas/protocol/`.

## Builder worker and private state

Builder nodes advertise open node capability `build.execute` with the
`artifacts` runtime precondition. Role-aware config validation requires
`build.execute`, at least one `[build].adapters` id, `[artifacts].enabled`,
`store.serve` capability and `[store.serve].enabled` for builders;
coordinator-only nodes need no builder capability.

The builder worker enforces global slots, disk preflight
(`[build].min_free_bytes`) and explicit per-coordinator quotas
(`[build.coordinator_quotas]`, fail-closed when configured), validates leases,
persists accepted leases write-ahead in `<state>/private/build/state.json`
(owner-only 0600, bounded history, schema version), records monotonic
authority/fencing cursors and nonce replay guards, executes steps through the
D1 `BuildStepExecutorPort`, publishes/signs outputs and retains unacknowledged
signed results for idempotent resend after restart. Stale epochs/sequences,
fencing mismatches, duplicate/conflicting results and cancelled leases are
rejected. Cancellation is best-effort and also cancels the executor token.

## Coordinator campaigns

Campaign documents live under
`<state>/shared/build-campaigns/<campaign-id>.json` (atomic 0660), guarded by a
per-campaign shared lock (`<campaign-id>.lock`). Candidates are selected
deterministically honoring adapter/platform/feature/isolation/network/slot
support and trust policy; batching groups ready steps by requirement group
within `[build.batching]` and slot/campaign `max_parallel` limits. Ready
candidates with free advertised capacity are preferred so independent parallel
steps spread deterministically; transient slot/quota rejections keep the
candidate eligible for retry while offline/other rejections are retried on the
next untried candidate; execution failures consume retry budget; verification/cache presence checks skip
verified cached outputs and rebuild untrusted/missing ones. Leases carry
campaign plan hash/graph digest, monotonic authority epoch/sequence and
fencing token; builder acknowledgements confirm queueing only. Signed step
results are accepted only from the active lease/fence and verified for signed
provenance, expected output identities/digests, artifact presence and trust
mode (`TrustedBuilder`, `ContentAddressed` or D3 `RebuildVerify` independent
second-builder comparison). Mismatches quarantine/fail the step without
activation. GC-root leases for campaign inputs/outputs are recorded and
released on completion, failure and cancellation. D3 adds remote artifact
graph/input/output transfer over Iroh blobs, `[build].adapter_settings`,
builder `platforms`/`features`, Pull/claim daemon loops, daemon GitOps
coordinator wiring, shared daemon transport reuse and federated quota/fairness
admission. The Nix planner normalizes both the legacy `nix derivation show`
map output (Lix) and Nix 2.34 format 4 (`derivations` wrapper with relative
store-path keys/outputs).

Resume verifies plan hash, graph digest, source pin and adapter identity;
changed/corrupt state fails typed. Authority takeover increments the epoch and
invalidates outstanding leases/fencing. Pull/claim mode issues leases on
authenticated builder claims and progress messages extend lease expiry within
bounds. Policy hooks bind `plan_hash`; denials and required approvals are
typed. Events, audit records (hash-chained store), per-step/campaign usage and
daemon metrics include build lifecycle counters/gauges and Prometheus gauges.

## CLI, catalog and MCP

Catalog operations (single source in `nod-application/src/catalog.rs`):
`build_plan`, `build_status`, `build_cancel`, `build_builders`, `build_queue`,
`build_leases`. `nod build` adds `--distributed`, `--plan`, `--status`,
`--cancel`, `--campaign`, `--verification`, `--node-config`, `--adapter`,
`--pool`, `--approval-id` and `--reason`; `--plan`/`--status` are read-only
catalog operations, `--cancel` maps to `build_cancel` with plan-hash approval
binding, and `--distributed` runs coordinator execution. Artifact CLI commands
bind explicit `--node-config` `state.root` rather than the ambient default.
