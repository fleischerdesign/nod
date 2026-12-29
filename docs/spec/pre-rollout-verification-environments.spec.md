# nod — Pre-Rollout Verification Environments Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-026](../adr/026-universal-target-activation-contract.md),
> [ADR-029](../adr/029-post-activation-health-verdicts.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-054](../adr/054-rollout-gates-maintenance-windows-and-canary.md),
> [ADR-057](../adr/057-real-nixos-vm-verification.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-080](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [NixOS VM verification](nixos-vm-verification.spec.md),
> [rollout gates, windows and canary](rollout-gates-canary.spec.md),
> [health verdicts](health-verdicts.spec.md),
> [deployment pipeline](deployment-pipeline.spec.md),
> [DAG dependency rollouts](dag-dependency-rollouts.spec.md),
> [GitOps rollout state/authority](gitops-rollout-state-and-authority.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [elastic federated builders](elastic-federated-builders.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [integrations/provider v2](integrations-and-provider-protocol.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [attested secrets and workload identity](attested-secrets-workload-identity.spec.md),
> [fleet static analysis](fleet-static-analysis.spec.md),
> [service-aware rolling upgrades](service-aware-rolling-upgrades.spec.md),
> [hardware/node attestation](hardware-node-attestation.spec.md),
> [fleet bisect and attribution](fleet-bisect-and-change-attribution.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

`nod` activates NixOS generations and can verify them after activation with
health verdicts, probes, canary hold gates and rollback (ADR-029/054,
[health-verdicts.spec.md](health-verdicts.spec.md)). The repository also
proves nod itself with real `nixosTest` VM checks (ADR-057,
[nixos-vm-verification.spec.md](nixos-vm-verification.spec.md)). Neither is a
general **pre-rollout verification environment**:

- Before activating a target closure on a real host, there is no ephemeral
  environment booted from the *exact* target closure/revision to run declared
  smoke, service, port, integration or health checks.
- Health verdicts observe after activation; canary gates reduce blast radius
  but still test on real hosts. For changes that can break boot/network/
  services (firewall rules, unit ordering, certificates, integration
  resources), a failed activation is late and costly.
- Verification scenarios are not declarative, portable descriptors bound to
  the deterministic build/GitOps plan hash and closure digest; ad-hoc scripts
  are not reviewable, reproducible, policy-gated or auditable.
- There is no generic evidence record binding "this scenario passed on this
  exact closure/revision/plan" that rollout gates, update automation, bisect or
  approvals can trust.

The proposed direction is **pre-rollout verification environments**: ephemeral
NixOS (or compatible) verification runtimes booted from the exact target
closure/revision before activation, executing declarative verification
scenarios and producing signed evidence bound to revision, plan hash and
closure digests, enforced as a promotion gate with explicit failure semantics,
isolation/secret hygiene, bounded lifetime/cleanup and honest limits.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **NixOS VM verification** (ADR-057,
  [nixos-vm-verification.spec.md](nixos-vm-verification.spec.md)) remains the
  repository's own test-suite proof (flake checks, `nixosTest`). This direction
  is for operator/deployment verification of arbitrary target closures; it
  may reuse the same test harness/runtime concepts, but it is not a second
  test framework or a claim that all hardware-dependent checks run in VMs.
- **Elastic federated builders** ([elastic-federated-builders.spec.md](elastic-federated-builders.spec.md))
  define the open `BuilderRuntimeDescriptor`/provisioner
  (`BuilderProvisionerPort`) lifecycle for ephemeral runtime provisioning,
  attestation, drain and reclaim over the node protocol. Verification
  environments **reuse that provisioner/runtime descriptor and lifecycle
  port** (extending validated descriptor metadata with verification profile
  fields), not a second provisioner registry or provider model. If that
  direction is not yet implemented, the slice waits for or shares its
  provisioner boundary; no hypervisor/cloud/container details enter core.
- **Store-path distribution** (ADR-084) moves and verifies the exact target
  closure to the verification runtime; GC-root/pin leases keep it available.
  Verification does not duplicate closure transfer or trust.
- **GitOps plan/rollout authority and state** (ADR-076/078,
  [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md),
  [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md))
  provide deterministic `plan_hash`, revision/source pinning, authority
  epoch/sequence and resumable rollout state. Verification evidence binds to
  those fields and is recorded as rollout evidence/gate input; no second plan
  format or rollout state machine.
- **Rollout gates, canary and health verdicts** (ADR-029/054,
  [rollout-gates-canary.spec.md](rollout-gates-canary.spec.md),
  [health-verdicts.spec.md](health-verdicts.spec.md)) remain the post-
  activation/canary decision rules and probes. Pre-rollout verification adds
  an earlier gate input and reuses probe/check semantics where applicable; it
  does not replace post-activation health or canary logic.
- **Integrations/provider v2** (ADR-088) provides declared integration
  resources/check operations (`nod integration check`) and Phase B dependency
  boundary. Verification scenarios may invoke existing integration check
  paths against a sandbox/explicit test provider context; they do not
  implement provider logic or claim runtime integration revision coupling
  before Phase B.
- **Capability model/catalog/CLI/MCP** (ADR-063, ADR-047–062): new descriptors
  and operations follow open taxonomies, catalog single-source and
  envelope/exit contracts; no shell-only interface.
- **Policy/approvals/audit** (existing governance/signed audit) govern who may
  run verification environments, access test secrets, override gates and
  record evidence; signed evidence is content-addressed and bound to the
  producing node/authority.
- **Supply-chain provenance and attested secrets/attestation** (proposed)
  supply optional provenance evidence for runtimes/closures and short-lived
  test credentials/workload identity; verification does not define a new
  attestation or secret channel. **Hardware/node attestation** can strengthen
  runtime trust under explicit policy.
- **Fleet static analysis** (proposed) supplies preflight findings that can
  select/mark scenarios; **service-aware rolling upgrades** and **update
  automation** consume verification evidence as a gate/input; **fleet bisect**
  reuses isolated verification environments as a regression oracle.

Existing limits preserved: no public discovery/DHT, no SSH, no new inbound
listener, no vendor runtime/cloud logic in domain, no consensus/multi-writer
scheduling, no secrets in evidence/logs/state, strict schema/versioning, and
out-of-band lifecycle/cleanup honesty.

## Goals and non-goals

### Goals

1. Define declarative, open **verification scenario descriptors** (not
   shell-only) with typed checks and expected outcomes, parameterized by the
   target closure/revision/plan and environment descriptors.
2. Provision **ephemeral verification environments** from the exact target
   closure/revision through the shared open provisioner port/runtime
   descriptor, with bounded resources/TTL, network/isolation policy and
   explicit cleanup/reclaim semantics.
3. Reuse existing probe/health/check semantics for **health, service, port,
   integration and smoke checks** through validated check adapters; support
   policy-bounded custom check adapters without arbitrary shell strings in core.
4. Produce deterministic, signed, content-addressed **verification evidence**
   bound to revision, plan hash, closure digest, scenario digest, runtime/
   check descriptor versions and outcomes; persist evidence in rollout state/
   audit and content-addressed evidence storage.
5. Enforce a **promotion gate** before activation/rollout (observe or require
   per policy) with fail-closed typed denials, approval-gated overrides and
   explicit failure/timeout/skip semantics; never downgrade silently.
6. Enforce **isolation/secret hygiene**: no production secrets by default,
   restricted network/egress, no trust of unverified runtime images/attestation
   unless policy requires it, no secret values in scenario inputs/evidence/logs.
7. Define **bounded lifetime and cleanup** including orphan tracking/reclaim
   best effort and honest reporting when a provisioner is unreachable.

### Non-goals and limits

- Not a general CI system, build farm scheduler or test framework; no global
  job queue/fair-share/consensus. Verification runs are bounded rollout-gate
  operations using existing campaign/provisioner patterns.
- Not a guarantee that verification reproduces production behaviour: hardware,
  kernel modules, real network paths, external services, load, timing and
  third-party integrations may not be representable; scenarios must declare
  such dependencies as unsupported/skipped/required-with-explicit-policy.
  Skipped is never reported as passed.
- Not a security sandbox stronger than the configured runtime/provisioner
  adapter and host TCB; no TPM/TEE guarantee without an adapter and policy.
- No arbitrary shell commands/scripts in core scenarios; custom checks are
  open adapters with validated descriptors/argv-only bounded execution if
  explicitly supported, not shell strings. No SSH/remote shell/PTY.
- No production traffic routing/drain in this specification; service-aware
  upgrades own traffic shifting. Verification uses synthetic/isolated traffic.
- No claim that a passing scenario proves absence of defects or that all
  scenarios can run offline; external network/hardware tests are honest
  policy/limits cases.
- No unbounded runtimes, storage, retries or environments; no hidden provider
  dependency in domain.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G12 (verify before effect) and G13 (honest limits) are central.

### Domain model and ports

Pure domain types (working names):

- **`VerificationScenarioDescriptor`** — open validated scenario definition:
  `scenario_id`/version, description, required/optional check descriptors,
  parameters with typed declarations/defaults (no secrets), target binding
  (which target kinds/attrs/closure fields), environment profile requirements
  (arch/system/runtime features/network class), timeout/budget, failure
  semantics (`all_required`, per-check required/optional, continue-on-failure),
  and classification of hardware/network/external dependencies. Scenario
  descriptors are data; logic lives in registered check descriptors/adapters.
- **`VerificationCheckDescriptor`** — open validated check kind descriptor:
  kind id/version, supported parameters/outcome schema, whether it needs
  network/secrets/introspection, and adapter descriptor metadata. Core build-
  in kinds map to existing probe/health/check semantics (for example unit/
  service active, port listen/connect, HTTP/TCP probe, integration check,
  declared observation comparison); unknown kinds require a configured adapter
  or fail typed.
- **`VerificationEnvironmentRequest/Descriptor`** — target closure root and
  `closure_digest`, source revision/source-snapshot digest, GitOps
  `plan_hash`/authority context, system/arch, runtime/provisioner descriptor
  reference (validated open descriptor reused from elastic builders) and
  profile constraints, resources/CPU/memory/disk/TTL, network/egress/isolation
  policy, secret policy, verification scenario refs/digests, idempotency key/
  run id, correlation/approval context. Request/result are signed/bounded;
  timing/load excluded from deterministic digests.
- **`VerificationCheckResult`** — check id/kind/version, status
  (`passed|failed|skipped|error|unsupported`), bounded observations (for
  example exit status, unit states, port reachability, response status class,
  durations), typed failure code and bounded detail (no secrets), start/end
  timing (informational), and links to evidence refs where applicable.
- **`VerificationEvidence`** — canonical versioned signed record: evidence id/
  content digest, subject binding (target id, revision/source digest,
  `plan_hash`, closure root + `closure_digest`), scenario descriptor digest
  and digest of resolved parameters, environment runtime descriptor id/version
  and observed booted closure verification result, check results, overall
  outcome (`passed|failed|inconclusive|error`), skipped/unsupported summary,
  policy/attestation references, producer/verifier identity/key id,
  timestamps/nonce, signature. Content-addressed/bounded; no credentials or
  secret values. Evidence never replaces existing health verdicts; it is an
  input to the gate.
- **`VerificationGateDecision`** — `allow|deny|observe` with reason code,
  evidence refs/digests, policy/plan binding and expiry/freshness requirements;
  default deny when required evidence missing/stale/failed.

Ports (reuse and extend, no duplicates):

- `VerificationEnvironmentPort` — wraps the shared runtime/provisioner
  lifecycle (`provision/attest/inspect/ready/cancel/drain/deprovision/reclaim`
  from elastic federated builders) for verification-profile requests; adapters
  are the same provisioner adapters (in-repo test adapter; production
  microVM/container adapters non-core). No second provider registry.
- `VerificationCheckPort` — run a declared check kind inside/against a
  verification environment via adapter (health/probe adapter reuse, integration
  check adapter, optional bounded argv-only custom checker descriptor) with
  time/size/output limits and no shell parsing.
- `VerificationEvidencePort` — store/sign/verify/fetch evidence bundles
  content-addressed (may reuse generic artifact/evidence store from provenance
  direction) and reference them in rollout state/audit.
- `VerificationScenarioRegistryPort` — validated scenario/check descriptor
  registry (built-in descriptors plus configured adapter descriptors; duplicate
  ids rejected).
- Existing `Build/Store` ports for seed transfer via `store-path-v1`, identity/
  trust, policy/approvals/audit, observability and provisioner ports. Optional
  workload attestation/evidence ports from hardware attestation direction are
  consumed only if configured.

Adapters: in-repo test/local runtime adapter proving boundary; optional
non-core microVM/container provisioners (reusing elastic-builder adapter
contract), NixOS test harness adapter if useful for nod's own VM checks, store-
path distribution client, health/probe/integration checks, node protocol
client/server, filesystem/state/evidence store, fake adapters.

### Open descriptors and protocol contracts

- **Scenarios/checks are open validated descriptors.** Unknown check kinds or
  scenario fields fail typed; adapter descriptors declare parameters/outcome
  schema and requirements (network, secrets, root, hardware). Core knows
  built-in check semantics expressed via existing probe/health capabilities
  and an orchestration envelope; it does not embed vendor runtime APIs or
  arbitrary script execution. Optional custom checker adapters must declare
  bounded execution (argv-only, no shell) and run with least privilege; they
  cannot silently gain production secrets/network.
- **Exact closure binding is mandatory.** The environment request pins the
  target closure root/digest and revision/plan hash. The provisioner/boot
  adapter seeds that exact closure via verified store-path transfer (or a
  pinned verified runtime image plus closure), then the verification agent
  reports/attests the active booted closure/generation digest; mismatch fails
  the run typed before checks execute. Evidence includes both requested and
  observed binding.
- **Node protocol extension (optional)**: working feature name `verify-env-v1`
  for bounded verification runtime lifecycle/messages (create/status/run
  scenario/result/teardown/reclaim) if verification runtimes are remote;
  canonical JSON, feature negotiation, signed/tenant-bound requests, limits.
  Reuse existing provisioner/lifecycle messages from elastic builders where
  possible rather than adding parallel ones; verification-specific fields are
  bounded descriptor data. No new transport/listener; outbound pull/claim or
  configured connectivity per provisioner adapter.
- **Check protocol**: scenario request/result frames bound to scenario digest,
  run id, environment id, nonce/expiry; bounded output/streams; cancellation;
  no arbitrary remote shell channel. Checks report structured results; logs/
  artifacts are bounded optional evidence refs (content-addressed, redacted
  policy).
- **Evidence canonicalization**: deterministic canonical JSON with versioned
  schema; timestamps/nonce/runtime ids bind freshness/replay; evidence digest
  excludes signatures only; scenario/runtime/check descriptor digests included
  so a changed scenario cannot reuse old evidence. `plan_hash` and closure
  digest binding are validated by consumers.

### State, consistency and idempotency

- **Run identity/idempotency**: a verification run is keyed by
  (target/revision/plan_hash/closure_digest, scenario set digest, environment
  descriptor/profile digest, policy version) with an idempotency key; repeated
  identical run requests return existing in-progress/terminal evidence or
  reuse valid cached evidence per policy. Conflicting request with same key
  fails typed; no duplicate environments for one active run unless explicitly
  requested and bounded.
- **Lifecycle persistence**: environment records follow the provisioner
  lifecycle in bounded shared/private state (like ephemeral builder records):
  requested → provisioning → ready → running → completed/failed → reclaiming →
  reclaimed, plus cancelled/quarantined/orphaned with retries. Write-ahead
  before acknowledging; crash/restart resumes/reclaims without double
  allocation; orphans tracked and reclaimed best effort with visible status
  when provisioner is unreachable.
- **Evidence store**: immutable content-addressed evidence (shared/private per
  sensitivity) atomic temp+rename, verified on read, conflict rejection,
  bounded index rebuild; evidence retention tied to rollout/audit retention or
  explicit TTL/policy; deletion/pruning non-destructive to audit references
  unless policy allows (references remain resolvable or marked expired, never
  rewritten).
- **Gate integration**: rollout state records gate decision/evidence digest
  references at plan/pre-activation step; resume after crash re-evaluates
  freshness/policy and cannot proceed on missing/stale/failed required
  evidence; plan/approval binding ensures evidence for another revision/
  closure/plan cannot satisfy the gate. Observe mode records but does not block;
  require mode fails closed before any build transfer/activation step it
  guards (order depends on plan scope).
- **No fake consensus**: verification environments are ephemeral single-run
  resources; no shared mutable scheduling across coordinators/consensus, no
  global dedupe of runs beyond configured local/coordinator scope. Each
  coordinator owns its verification runs/leases; quotas/TTLs bound resource use.
- **Cleanup**: bounded TTL and max lifetime; idempotent cancel/deprovision/
  reclaim; cleanup receipts recorded; failure to clean is visible/orphaned and
  retried bounded; honest note that unreachable provisioner/hardware can leave
  resources externally.

### Trust, security, policy, approvals and audit

- **Threat model**: malicious/tampered scenario/check descriptors; poisoned or
  wrong closure/boot image; provisioner compromised/buggy; verification agent
  reporting false pass; evidence replay from another revision/closure/plan;
  secret exfiltration from test environment; verification environment used as
  a network pivot/scanning production; untrusted custom checker; resource
  exhaustion/abandoned environments; forged evidence or signer key; policy
  override abuse. Mitigations: descriptor validation/signatures/policy, exact
  closure/observed digest binding, trusted provisioner/runtime descriptors
  (optional attestation), signed canonical evidence with subject/plan binding,
  short TTL and isolated network default, no production secrets, least-privilege
  adapters, rate/quota/bounds, audit and fail-closed gate.
- **Traceability/binding**: evidence binds revision, source digest, plan_hash,
  closure digest, scenario digest, environment runtime descriptor and observed
  booted closure. Consumer verifies signature/trust/revocation/freshness and
  policy; mismatches fail typed. Hardware/node attestation or runtime
  attestation can be required via policy, but absence is not silently treated
  as trusted.
- **Network/isolation**: default no inbound network, no egress or explicit
  allowlist policy, no access to production networks/credentials; loopback/
  isolated virtual network per runtime adapter. Scenarios declare network
  needs; unsupported requirements fail/skip honest. Verification environment
  identity is ephemeral/scoped, not a fleet node with standing trust; it
  receives only store pull/check capabilities needed for the run.
- **Secret hygiene**: no production secret values in request/scenario/state/
  evidence/logs; default scenario cannot resolve production secrets. If a
  scenario needs credentials, policy can allow a short-lived, least-privilege
  lease via attested secrets/workload identity bound to the verification
  environment, limited TTL/scope, delivered through controlled channel, never
  written into evidence; test fixtures/synthetic secrets preferred. Fields
  reject secret-like keys and redact diagnostics.
- **Policy/approvals**: running environments, custom check adapters, network/
  secret access, gate overrides and raising budgets are policy-controlled;
  destructive/trust-sensitive overrides require single-use approvals bound to
  capability/plan/revision/closure and are audited. Default gate mode off/
  observe until configured; requiring mode explicit and fail closed with typed
  `verification.*` errors. Roles/labels are selectors not grants.
- **Audit**: environment requested/created/ready/run result/cleanup, gate
  allow/deny/observe/override, evidence accepted/rejected, denial and policy
  changes emit signed audit entries with actor chain/correlation/plan hash/
  evidence digest; no secrets or unbounded logs. Evidence acceptance/serving
  follows provenance-like trust rules; evidence is not automatically a
  provenance statement/transparency log entry.
- **Honest verification**: result status distinguishes failed/error/skipped/
  unsupported/inconclusive; skipped never counts as passed; required-but-
  inapplicable scenario blocks under require policy unless explicit policy/
  approval handles it. Passing evidence states environment descriptor/limits,
  not a general proof of production safety.

### CLI, catalog, MCP and schemas

- Working catalog/CLI names: read-only `verification_status`,
  `verification_evidence_show`/`verify` (offline evidence verification) and
  scenario list/validate; mutating `verification_run`/`verification_env_*`/
  `verification_gate_override` are capability-gated and policy/approval/audit
  classified in `application/catalog.rs` (single source). CLI can validate
  scenarios/verify evidence offline without daemon; runs route through daemon/
  coordinator/provisioner conventions.
- Existing `nod plan`/GitOps plan/preview surfaces can show planned
  verification scenarios/requirements and gate status in dry-run without
  creating environments or mutating state; actual runs are explicit or
  policy-gated rollout steps. `nod check`/CI may validate scenario descriptors
  and evidence offline.
- Outputs use standard envelope/exit-code contract; JSON schemas committed and
  regenerated via `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
  MCP derives from catalog with read-only annotations for status/evidence/
  explain and explicit destructive/open-world annotations for run/override; no
  shell/exec/SSH/repl tools and no raw script execution tool.
- Plan/rollout DTO changes bump schema/plan version where bound; evidence
  digest/reference fields are versioned; old state/evidence rejected typed with
  migration notes, no silent aliases.

### NixOS module and configuration

- Strict, off-by-default `[verification]` (working name) node/coordinator
  config and matching module options configure enablement, scenario/check
  descriptor sources/paths, runtime/provisioner adapter descriptor references
  (reusing elastic builders config boundary), trusted evidence signers/
  verifiers, default gate mode (`off|observe|require`), timeouts/TTL/budgets,
  network isolation defaults, evidence store/retention, optional attestation/
  secret policy references. References existing identity, transport/store
  trust, state layout and policy config rather than duplicating keys.
- Unknown fields, invalid/duplicate descriptors, contradictory isolation/
  secret settings, relative durable paths and unbounded values fail config/
  module evaluation typed. Module options remain generic; no microVM/container
  vendor-specific options in core (adapter descriptors/packages only).
- Rollout compatibility: `off`/`observe` requires no protocol change; requiring
  gate/remote verification runtimes require negotiated features and matching
  schema/policy; peers without feature fail typed without fallback.

### Observability and errors

- Stable typed `verification.*` errors (for example
  `verification.unavailable`, `verification.policy_denied`,
  `verification.scenario_invalid`, `verification.unsupported_check`,
  `verification.closure_mismatch`, `verification.environment_failed`,
  `verification.cleanup_failed`, `verification.evidence_invalid`,
  `verification.evidence_missing`, `verification.evidence_expired`,
  `verification.gate_denied`, `verification.timeout`,
  `verification.limit`, `verification.version_mismatch`) mapped into existing
  `NodError`/protocol contract with bounded, secret-free details.
- Events for environment lifecycle transitions, check results, evidence
  accepted/rejected, gate allow/deny/observe/override, cleanup/orphan; metrics
  for environments created/reclaimed/orphaned, run duration, pass/fail/skip/
  error counts by check kind, gate denials and evidence age with bounded
  labels (no target/closure paths as high-cardinality labels; use hashes in
  evidence/audit only as needed).
- Progress/cancellation/streaming for long runs uses existing contracts;
  cancellation/timeout leaves no running environment untracked; partial
  evidence never accepted.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Descriptors, scenario/check model and evidence verification

- Implement pure domain types/descriptors for scenarios, checks, environment
  requests, results, evidence and gate decisions, with validation/canonical
  encoding/signature verification and fake ports/adapters; reuse existing
  health/probe/integration check descriptor taxonomy where possible.
- Proof: unit tests for scenario/check validation, unknown/secret-like fields,
  canonical evidence digest/signature/tamper, subject/plan/closure binding,
  skipped-vs-passed semantics, replay/expiry/staleness policy, gate decisions;
  property tests for canonical encoding and deterministic scenario digest;
  fuzz harness for scenario/evidence decoding bounds.
- Acceptance: same evidence yields same digest/signature; altered scope/plan/
  closure/scenario fails verification typed; no shell strings in core model;
  skipped never yields passed/gate allow under require.

### Slice 2 — Ephemeral environment lifecycle and check adapters (fake/local)

- Define/extend shared provisioner lifecycle boundary with verification
  profile fields; implement in-repo local/test runtime adapter and check
  adapters (unit/service/port/health/integration smoke via fixtures) with
  bounded execution/no shells; implement lifecycle state, idempotency, TTL,
  cleanup/orphan tracking and exact-closure binding validation (mocked booted
  closure report first).
- Proof: application/infrastructure tests for provision/ready/run/teardown/
  cancel/retry/orphan/crash-resume idempotency, duplicate/conflicting runs,
  timeouts, resource limits, adapter failure/quarantine, secret-like input
  rejection, network/isolation policy validation; no-shell adapter tests
  (argv-only fixture); config/module eval tests.
- Acceptance: exact closure mismatch blocks checks; repeated requests are
  idempotent; cancellation/cleanup is bounded and visible on failure; no
  production secret or arbitrary shell path; existing behaviour unchanged when
  disabled.

### Slice 3 — Node-protocol runtime integration, store seeding and gate wiring

- Integrate real provisioner/runtime adapter boundary and remote verification
  runtime messages (`verify-env-v1` or reused builder-runtime feature),
  seed target closure over `store-path-v1`, verify observed booted closure,
  run scenarios/checks over bounded protocol and produce signed evidence;
  wire gate evaluation into GitOps plan/pre-activation rollout state and audit
  (observe first), with approvals/overrides and state resume semantics.
- Proof: in-process/Iroh integration with fixture provisioner and two nodes,
  exact closure seed/verify and mismatch refusal, evidence persisted in rollout
  state/audit and validated on resume, gate allow/deny/observe/approval tests,
  stale/wrong-plan evidence rejection, failure injection for provisioner
  unreachable/runtime crash/check timeout/cleanup failure; schema snapshot tests.
- Acceptance: required gate refuses activation without valid evidence and
  allows with matching signed evidence; observe mode never blocks but records;
  no unverified closure executes checks; resume cannot bypass failed gate;
  protocol mixed peers fail typed.

### Slice 4 — Isolation/secret hygiene, attestation, custom adapters and proof

- Enforce network/egress isolation and secret hygiene with optional short-lived
  workload/secret lease integration and optional runtime/hardware attestation
  policy; expose scenario/check adapter registration for non-core adapters;
  add evidence reuse/caching limits, retention, cleanup proof, VM/air-gapped
  verification fixture and verification-matrix/docs updates.
- Proof: VM test (NixOS verification environment booted from exact closure
  running smoke/service/port/integration checks; pass/fail/timeout/cleanup;
  no egress by default), failure-injection isolation tests (network denied,
  secret denied, forged/mismatched evidence, attestation failure), adapter
  conformance fixtures, evidence export/offline verify, budget/retention tests,
  leak scan of outputs/logs/state/evidence.
- Acceptance: all documented limits and unsupported hardware/network cases
  recorded honestly in verification matrix; no secret values anywhere in
  evidence/audit/logs; default off; schema/CLI/MCP/NixOS docs updated; cleanup
  best-effort limits documented.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Runtime/provisioner reuse vs new provider model | Reuse elastic federated builders' open runtime/provisioner descriptor and lifecycle port; verification adds profile metadata only; in-repo test adapter proves boundary; real microVM/container adapters are non-core. |
| Scenario/check model | Declarative open descriptors over typed check kinds reusing existing health/probe/integration check semantics; no shell strings; custom adapters validated/argv-only/bounded and policy-gated. |
| Exact-closure guarantee | Require target closure root+digest and revision/plan binding; seed via `store-path-v1`, verify booted closure report/attestation before checks; mismatch fails typed. |
| Evidence trust and freshness | Canonical signed content-addressed evidence bound to revision/plan_hash/closure/scenario/runtime descriptors; policy freshness/expiry; wrong-scope/stale evidence denied; optional attestation strengthens runtime trust. |
| Gate default and failure semantics | Off/observe in early slices; `require` explicit config/policy and fail closed before guarded activation; missing/failed/skipped-required evidence denies; overrides only explicit single-use approval + audit. |
| Secret handling | No production secrets by default; test fixtures/synthetic inputs preferred; when required, short-lived least-privilege lease via attested secrets/workload identity to ephemeral environment, never in scenario/evidence/logs. |
| Network isolation | Default no ingress/no egress, explicit allowlist per scenario; production network access unsupported by default; scenarios declare needs and skip/fail honestly. |
| Hardware/network-dependent tests | Mark unsupported/skipped honestly; never report skipped as passed; policy decides whether unsupported required tests block; document limits in verification matrix. |
| Evidence retention/cleanup | Content-addressed evidence with bounded retention tied to rollout/audit pinning; environment TTL/max lifetime, idempotent cleanup, visible orphan tracking; honest best-effort when provisioner unreachable. |
| Verification integration scope | Bind to GitOps plan/pre-activation gate and rollout state/audit first; reuse in update automation/bisect/service-aware upgrades as consumers, without a second scheduler/plan format. |
