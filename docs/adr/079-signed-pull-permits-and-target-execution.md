# ADR-079: Signed Pull Permits and Target-Side Pull Execution (`gitops-permit-v2`)

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-047 (machine interface contract), ADR-064 (node protocol and identity), ADR-067 (SSH-free execution and target lock), ADR-068 (remote trust, policy, authority and audit), ADR-076 (deterministic plan and hash), ADR-078 (rollout state and authority)
- **Related:** ADR-066 (artifacts), ADR-075 (optional workers), ADR-077 (distribution), [gitops-pull-permits.spec.md](../spec/gitops-pull-permits.spec.md), [node-protocol-identity-and-trust.spec.md](../spec/node-protocol-identity-and-trust.spec.md), [deployment-pipeline.spec.md](../spec/deployment-pipeline.spec.md), [daemon-control.spec.md](../spec/daemon-control.spec.md)


> **Amended 2026-12-28 (ADR-087):** the fixes from the real 6.0.3 rollout
> also apply to pull permits: NixOS `RuntimeDirectoryPreserve = "yes"` keeps
> `/run/nod/activation.json`/logs across a daemon stop/restart; SIGTERM/SIGINT
> service shutdown is bounded (5 s grace then abort active activity and exit
> 0) without marking the interrupted rollout failed or rolling back, while the
> detached activation unit continues and the restarted daemon resumes/
> reconciles from persisted rollout + activation state; idempotent/resumed
> activation runs fresh health probes with `baseline = None` (disabled ->
> `Unverified`, reboot required -> `PendingReboot`, else real verdict) and
> resumed rollouts settle already-at-target hosts and set `last_verified_rev`
> immediately when all are healthy. `store.pull` forwards safe bounded
> `StorePathProgress` through the capability progress callback
> (`OperationProgress` on the wire) and Iroh derives a default keepalive from
> the effective idle timeout when `keepalive_interval_secs` is unset (explicit
> override wins), preventing coordinator operation streams from idle-closing
> during long pulls.
>
> **Amended 2026-12-28 (ADR-085):** target activation and rollback use the
> durable detached activation record/lock flow (ADR-085); on daemon restart
> orphaned `InProgress` capability journal entries are cleared before the pull
> worker replays a pending permit, and replay is idempotent (current-closure
> skip, activation-record wait/consistency verification, rollback
> idempotence). Pushed remote `exec.activate` transport losses are reconciled
> through `exec.status` kind `activation` instead of being treated as failed
> while activation succeeded. Permit wire/state schemas are unchanged.
>
> **Amended 2026-12-27 (ADR-084):** permits use optional feature
> `gitops-permit-v2`, `StoreClosureSource` (`store_sources`),
> `expected_closure_digest` and persisted state schema version 2. Targets pull
> store closures with core `store.pull` and check `[store.trust].trusted_nodes`;
> `[artifacts]`/artifacts enablement is no longer required. Rollback permits
> are populated from stored `GitOpsHostRollout` provenance
> (`current_closure`/`current_closure_digest`/`current_store_sources`) for
> target preflight; the worker delta-ensures/verifies the previous closure
> before `exec.rollback`, while empty digest/closure skips the optional
> preflight when older rollout state has no provenance. The previous permit
> feature/v1 fields and `PullArtifactSource` are removed; old permit state is
> rejected. Store source tickets are public addressing metadata, not secret
> keys; permits/reports/events/audit still omit secret material.

## Context

GitOps rollouts activated targets by pushing capability requests (`exec.activate`,
`exec.health`) from the coordinator. That requires the coordinator to be able
to reach and observe every target at activation time, gives the target no
cryptographically bounded authorization for a specific closure/action, and
provides no target-side offline queue/retry semantics. Pull/offline targets,
self-scoped nodes and federated scopes need a signed, verifiable, idempotent
target-side execution path with local policy/trust enforcement and an
observable result.

## Decision

### 1. Target pull configuration and validation

`[gitops.pull]` (`GitOpsPullConfig`):

- `enabled` (default false) runs the target-side permit worker.
- `actions` (default `["switch"]`) is a non-empty unique subset of
  `switch`|`test`|`boot`|`rollback` accepted from permits.

Validation requires `desired.gitops` in `[capabilities].enabled` for any
GitOps scope or enabled pull; enabled pull additionally requires
`[authority]`, node identity/Iroh transport, `store.pull`, `exec.health`,
`exec.status`, `exec.activate` when any non-rollback action is allowed, and
`exec.rollback` when `rollback` is allowed. `[artifacts]` is not required
(store-path trust uses `[store.trust]`). A pull-only node needs no flake,
GitOps scope, sync lock or ownership preflight (ADR-075); it accepts permits
only from the configured authority.

### 2. Protocol messages and optional feature

A new optional `nod-node/1` feature `gitops-permit-v2` is advertised alongside
`store-path-v1` and `build-graph-v2`; `capabilities-v1` remains required.
Sessions negotiate the feature at hello; peers without it remain
`nod-node/1`-compatible but can neither send nor receive permits:

- `Message::GitOpsPermit(Box<GitOpsPermit>)` and
  `Message::GitOpsPermitAck(GitOpsPermitAck)` are new signed/ack message pair
  with JSON Schema snapshots under `docs/reference/schemas/protocol/`.
- `GitOpsPermit` fields: `permit_id`, `plan_hash`, `revision`, `target_host`,
  `action` (`switch`|`test`|`boot`|`rollback`), `expected_closure` (required
  valid Nix store path for non-rollback; empty or valid store path for
  rollback), `expected_closure_digest` (64-hex BLAKE3, required for
  non-rollback; optional/valid for rollback), `store_sources` (ordered, max 8,
  each `StoreClosureSource { node_id, source_ticket (1..=8192) }`, required
  non-empty for activation actions), `authority_epoch` (> 0), `sequence`
  (> 0), optional `tenant`/`trust_domain`, `issued_at`, `expires_at`
  (after `issued_at`), `nonce`, `signer` node id and Ed25519 `signature` over
  canonical JSON excluding `signature`. Text fields are trimmed, bounded
  (<= 256) and control-free; no secret material is carried.
- `GitOpsPermitAck`: `permit_id`, `accepted`, `queued` (queued implies
  accepted), echoed `authority_epoch`/`sequence`, optional `code`/`message`.
  It confirms queueing or rejection, never execution completion.
- Sending over a session that did not negotiate `gitops-permit-v2` is rejected
  with `capability.version_mismatch`; the client checks the negotiated features
  before sending and refuses before side effects. A direct `GitOpsPermit` over
  an unnegotiated stream returns a protocol error and closes the stream.

### 3. Target verification and private queue

`RemoteSecurityService::accept_gitops_permit(permit, authenticated_peer, now)`
verifies before any state change:

1. a pull runtime is configured (`gitops.pull_not_configured`);
2. local `gitops.pull.actions` allows the action
   (`gitops.permit_action_not_allowed`);
3. structural fields, signature, expiry and clock skew (60 s)

   (`gitops.permit_invalid` / `gitops.permit_signature` /
   `gitops.permit_expired`);
4. tenant/trust-domain binding through identity state
   (`gitops.permit_binding`);
5. the authenticated peer equals `permit.signer` and the signer is authorized
   by `[authority]` and the identity lifecycle (`gitops.permit_signer`:
   `coordinator` requires the configured coordinator node id; `platform`
   requires a trust anchor and matching tenant; `local_gitops` requires a
   trust anchor; no authority requires a trust anchor);
6. `target_host` equals the local target runtime hostname
   (`gitops.permit_target_mismatch`);
7. duplicate permit id against latest/pending/executed/results history
   (`gitops.permit_duplicate`), authority epoch not older than accepted
   (`gitops.permit_stale_epoch`) and sequence strictly greater than accepted
   (`gitops.permit_stale_sequence`);
8. nonce not replayed within expiry (`policy.replay` via replay guard).

Accepted permits are persisted in target-private
`<state-dir>/private/pull-permits.json` (schema version 2, mode `0600`, atomic
rename) with `target_host`, `authority_epoch`, `last_sequence`,
`latest_permit`, sequence-ordered `pending`, bounded `executed_permit_ids`
(max 512) and `results` (max 256), and `updated_at`. Accepting a higher
authority epoch drops older-epoch pending permits into executed ids; the
acknowledgement is `accepted`/`queued`, the runtime is notified, and
`gitops_permit_accepted` plus an audit entry operation `pull` are recorded.
Rejected permits never enter the queue and emit `gitops_permit_rejected`.
Corrupt/version-invalid/mismatched state fails closed with
`gitops.pull_state_invalid`; state is validated on load/save.

### 4. Target pull worker execution

`PullPermitWorker` runs in the daemon (independent of GitOps scope) and drains
the queue in sequence under `PullPermitRuntime` state locking:

1. Check the action is still locally allowed and the permit still verifies.
2. For `rollback`: before `exec.rollback`, run the optional rollback closure
   preflight. When `expected_closure_digest` and `expected_closure` are both
   present, either delta-pull/verify them through `store.pull` from
   `store_sources` (when sources are present) or verify the local closure
   summary digest; failure is `gitops.pull_closure_unavailable` without
   touching the current generation. Empty digest/sources skip the optional
   preflight. Then execute the local capability handler's `exec.rollback` with
   the permit actor context, observe health via `exec.health`, record
   `rollback`/`health`/`completed` stages.
3. For activation actions: acquire the closure by invoking the local
   `store.pull` capability once with `root=expected_closure`,
   `closure_digest=expected_closure_digest`, ordered `sources=store_sources`,
   and bounded idempotency key `gitops-permit-pull:<permit>`. Core store
   distribution enforces local `[store.trust].trusted_nodes`, performs ordered
   source fallback and per-path delta, and verifies root/closure digest.
   The returned root/digest must equal the permit values; a local policy denial
   fails the permit immediately (`stage: policy`, no later source); no source
   delivering the closure fails `gitops.pull_closure_unavailable`. The target
   never activates without a verified closure. Store-path progress is forwarded
   through the capability progress callback (`OperationProgress` frames over
   the node protocol) with bounded phase/message/percent so long pulls keep
   the coordinator connection alive; the Iroh transport default keepalive is
   derived from the idle timeout when unset (ADR-087).
4. If the action is `switch` or `boot` and the current closure already equals
   `expected_closure`, activation is skipped (idempotent); otherwise execute
   `exec.activate` with `{host, closure, action, verbose:false}`. Activation
   runs under the existing target deployment lock `/run/nod/deploy.lock`.
   Idempotent/resumed activation performs fresh health probes (ADR-087).
5. Observe health through `exec.health`; failure records a health stage.

Every capability call goes through the local capability handler with actor
chain `[node:<signer> (tenant)]`, `plan_hash`, `authority_epoch`, operation id
`gitops-permit:<id>:<operation>` and distinct capability/idempotency journal
keys, so local policy, approvals, capability preconditions, store trust/
signature checks, deploy lock and health verification are the same as pushed
operations. Results are recorded
with `permit_id`, sequence, action, epoch, plan hash, target host, expected
closure, status (`succeeded`|`failed`), terminal `stage`
(`authorization`|`policy`|`pull`|`activation`|`health`|`rollback`|`completed`;
successful activation/verification completes as `completed`, successful
rollback records `rollback`), optional detail/health verdict, finish time and
duration. The worker emits `gitops_permit_executed` and records a signed audit
entry (`deploy` for activation actions, `rollback` for rollback) with actor
chain, plan hash, capability `gitops.pull` and stage detail.

### 5. Coordinator planning, permits, polling and rollback

- The planner marks a target execution kind `pull` when the target's
  `node.gitops.pull.enabled` is true (visible in `GitOpsPlan.targets[].execution`
  and the rollout state).
- `prepare_store_sources_with_digest` returns the pinned closure digest and
  ordered permit `store_sources`: local build → executor source(s); remote
  builder store closure → direct builder source when the target trusts the
  builder in `[store.trust].trusted_nodes`, plus executor pull-and-serve source
  when the target trusts the executor and the executor trusts the builder
  (direct source first when both apply); optional trusted earlier-wave store
  sources are appended from plan/rollout state. Typed failure when no
  permitted source exists. This happens before issuing the permit.
- The coordinator reserves a monotonic per-target sequence from the persisted
  rollout recorder, drafts a `GitOpsPermitDraft` with plan hash, revision,
  action, expected closure, expected closure digest, sources, authority epoch
  and sequence, signs it
  with the executing node keypair (`gitops.permit_signer_unavailable` if
  unavailable; default validity 300 s; fresh UUID permit id/nonce; tenant/
  trust-domain copied from node config), persists it as pending permit in
  rollout state, emits `gitops_permit_sent`, and sends it through
  `RemoteNodePort::send_gitops_permit` over the negotiated feature.
- Ack handling: rejected non-duplicate ack (`code`/`message`) fails the host
  and clears pending; `gitops.permit_duplicate` is treated as already
  queued so polling continues (idempotent retry); a prior pending permit with
  the same action/closure/plan/epoch that is unexpired is reused.
- Polling: `exec.status { kind: "gitops_pull" }` on the target reports
  `PullPermitStatus` (pending permits, latest result). The coordinator polls
  every 500 ms up to 120 s (configurable in tests): success requires the
  latest result for this permit id to be `succeeded`, health to be `Healthy` or
  `DegradedPreExisting`, and for `switch` a `current_closure` equal to the
  expected closure (polled via `exec.status { kind: "current_closure" }`);
  `test`/`boot`/rollback do not wait for current closure. A failed result maps
  pre-activation stages (`pull`, `policy`, `authorization`) to a failed host
  with **no** rollback, and activation/health stages to the activation-failure
  path. Timeout fails the host (no silent success).
- Auto-rollback for a pull target sends a signed rollback permit (next
  sequence, same plan hash/revision/epoch) populated from the host's stored
  `current_closure`/`current_closure_digest`/`current_store_sources`
  provenance so the target can preflight the previous closure before
  `exec.rollback`; old rollout state without provenance yields empty closure/
  digest/sources and skips the optional preflight. The permit is persisted as
  pending and polled to completion/health. Pre-activation failures never send
  rollback.
- Offline/unreachable targets fail permit delivery without silent success;
  pending is cleared and a later cycle retries with a new epoch/sequence
  (rollout state advancement). Push-configured targets continue to use the
  existing capability route.
- Errors are typed `NodError::GitOps` (kind `refused`, exit 3) such as
  `gitops.pull_failed`, `gitops.pull_coordinator_missing`,
  `gitops.pull_closure_unavailable`, `gitops.pull_health_failed`, permit
  validation/rejection codes and `gitops.permit_signer_unavailable`.

### 6. CLI, catalog, status and observability

- New catalog operation `pull_status` (`PullStatusInput {}` →
  `PullPermitStatus { enabled, target_host, authority_epoch, last_sequence,
  pending[], latest_result, executed_count, updated_at }`), read-only, scope
  `none`, pure, `open_world: false`, MCP-exposed and available in read-only
  mode. CLI: `nod sync pull-status [--node-config PATH] [--flake PATH]`
  (`nod sync pull-status --json` returns the `pull_status` envelope). Its local
  authorization uses capability `pull_status`.
- `exec.status` accepts `kind: "gitops_pull"` (returns `{ host, pull:
  PullPermitStatus }`) alongside `current_closure`, `info` and default status.
- `sync_status` includes optional `rollout`, `rollout_error` and local `pull`
  status; `nod sync status` human output renders rollout phase/wave/epoch/plan
  and pending permit summary, and pull status/result when present.
- `RuntimeSnapshot.pull` is the target pull worker snapshot (`status`,
  `processed_this_run`); `workers.pull` reports enablement.
- Events: `gitops_permit_sent`, `gitops_permit_accepted`,
  `gitops_permit_rejected`, `gitops_permit_executed`. Metrics:
  `permits_sent`, `permits_accepted`, `permits_rejected`,
  `permits_executed` (success), `permits_failed` (failed execution), plus
  rollout counters (ADR-078). Daemon JSON metrics/status and Prometheus text
  expose these; Prometheus renders them as `nod_permits_sent_total`,
  `nod_permits_accepted_total`, `nod_permits_rejected_total`,
  `nod_permits_executed_total`, `nod_permits_failed_total`,
  `nod_rollout_resumes_total` and `nod_rollout_resets_total` counters with the
  two gauges.
- VM `vm-gitops-pull` exercises real target policy denial before activation,
  offline failure without silent success, later retry with newer epoch/sequence,
  store-closure transfer/verification, local activation lock, health polling,
  persisted rollout and target pull-permit state, and daemon worker status.

## Consequences

- Pull/offline targets execute a specific signed closure/action sequence
  locally, verifying authority/tenant/epoch/sequence/nonce and local policy/
  trust before transfer or activation; the coordinator gets explicit status/
  health polling instead of assuming delivery equals success.
- Push and pull targets coexist; target configuration decides execution
  modality and the plan records it.
- Permit replay, duplicate ids, stale epochs/sequences, expired permits,
  wrong targets/signers and unnegotiated peers fail closed with typed codes.
- No secrets are carried in permits/events/audit; private permit state stays
  under `private/` at 0600; rollout/coordinator state stays shared at 0660.
- Polling and permit TTLs add bounded latency/failure semantics for pull
  targets; offline/partitioned targets fail explicitly and retry later.

## Rejected alternatives

- **Reuse `OperationRequest`/`SignedRequest` as the pull protocol** — permit
  acceptance is decoupled from immediate execution and must be queued/
  sequenced/acked separately; a dedicated message pair and private queue keep
  acceptance vs execution explicit.
- **Let the coordinator poll/actuate the target with push calls** — defeats
  offline/pull isolation and gives targets no target-bound signed authorization
  for a closure; push remains available for push-configured targets.
- **Require online permit delivery for success** — would fake success or
  block rollouts indefinitely; offline targets fail and retry on a later
  cycle with newer epoch/sequence.
- **Activate before verifying the pulled closure/health** — a malformed or
  untrusted artifact could activate; expected closure verification precedes
  activation and health discovery follows it.
- **Trust permit store sources from the message alone** — target local
  `[store.trust].trusted_nodes` is authoritative; untrusted sources fail
  closed without transfer/activation.
- **Carry secrets/credentials in permits** — store closures use signed
  manifests, node identity and public addressing tickets (not private keys);
  permits stay free of credentials/secrets.
- **Require `gitops-permit-v2` for all peers** — would make permit negotiation
  mandatory; negotiated optional feature keeps non-permit peers functional,
  while permit exchange requires both sides on v2 and fails typed otherwise.

## Implementation

`nod-domain/src/{permit.rs,node_config.rs,event.rs,audit.rs,control.rs,
ports/{capability_executor,pull_permit}.rs}`, `nod-application/src/{pull.rs,
remote_security.rs,execution.rs,rollout.rs,use_cases/deploy_fleet.rs,
operations/sync.rs,governance.rs}`, `nod-protocol/src/{lib,messages,schemas}.rs`,
`nod-infrastructure/src/{node_protocol.rs,execution.rs,state/pull_permit.rs}`,
`nod-node/src/daemon/{runtime.rs,event_bus.rs}`, `src/{commands/daemon.rs,
commands/sync_status.rs,config/options.rs,main.rs}`, `modules/nixos/default.nix`,
protocol/catalog schema snapshots, VM `tests/nixos/vm-gitops-pull.nix`, and
tests in `permit.rs`, `pull.rs`, `remote_security.rs`, `deploy_fleet.rs`,
`node_protocol.rs`, `messages.rs`, `cli_contract.rs`, `runtime.rs` and
`event_bus.rs`. See
[gitops-pull-permits.spec.md](../spec/gitops-pull-permits.spec.md).
