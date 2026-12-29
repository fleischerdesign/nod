# nod — Nix Augmentation Architecture and Planning

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Scope:** Long-term vision for `nod` as a distributed, trusted operations
> and augmentation layer for Nix/NixOS, and the umbrella for the proposed
> direction specifications.
> **Related:** [roadmap](roadmap.md), [architecture overview](overview.md),
> [cache positioning](cache-positioning.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md).

This document is a planning artefact and a backlog of proposed directions. It
describes no active work, dates, commitments or implemented behaviour. Existing
capabilities referenced here are implemented and documented in the linked
ADRs, specifications and roadmap; everything in the proposed direction
specifications is new and requires the graduation process in
[Graduation and sequencing](#graduation-and-sequencing).

## Vision

`nod` is a Nix augmentation layer: a self-hosted, transport-neutral control
plane that makes Nix/NixOS stores, closures, builds, secrets, recovery,
deployments, policy and evidence work together across machines and
organisations. Fleet management is one capability of that layer, not the whole
product.

The long-term product shape is:

- **Trusted distribution and materialization** of store paths and closures over
  the node protocol (Iroh), with delta transfer, verification and optional Nix
  compatibility frontends.
- **Trusted build and supply-chain evidence** across local, pool and federated
  builders, including reproducible rebuild verification, signed attestations
  and policy gates.
- **Operations around Nix** that Nix itself does not own: secrets release and
  workload identity, impact analysis, generation checkpoints and disaster
  recovery, agent-native planning/explanation, and controlled rollout of
  hosts and declared integrations.
- **Policy, approvals, authority and audit** as defaults, not add-ons: least
  authority, plan-hash binding, signed evidence and observable state changes.

The layer sits *on top of* Nix/NixOS. It does not fork Nix store semantics,
invent a second package format or replace Nix's own build model; it adapts to
Nix and to external systems through open descriptors, capability-negotiated
protocols and hexagonal ports, and it keeps self-hosted parity without vendor
or SaaS logic in the core.

## Relationship to the current architecture

The current tree implements a substantial foundation (see
[roadmap.md](roadmap.md) and [overview.md](overview.md)):

| Existing foundation | Authoritative documents | Relevance to augmentation |
|---|---|---|
| Capability model, open descriptors/taxonomies, strict current configs | [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md), [capability spec](../spec/capability-model-and-open-taxonomies.spec.md) | Every new feature is a capability family and/or open descriptor; no vendor enums or second tool list. |
| Node protocol (`nod-node/1`), Ed25519 node identity/trust, Iroh transport and optional TLS fallback | ADR-064, ADR-065, [node protocol spec](../spec/node-protocol-identity-and-trust.spec.md), [Iroh spec](../spec/iroh-transport-and-network.spec.md) | All remote behavior uses feature-negotiated node-protocol messages over the existing transports; no SSH or new inbound listener. |
| Core store-path distribution (`store-path-v1`), signed manifests/closure graphs, FastCDC/BLAKE3 chunks, NAR/CA verification, staging, GC-root leases and trust/revocation | [ADR-084](../adr/084-store-path-distribution.md), [store-path spec](../spec/store-path-distribution.spec.md) | Shared transport, delta pull, trust and verification substrate for lazy streaming, provenance binding, SBOM extraction and checkpoint closures. |
| Self-hosted namespace cache and peer mesh | ADR-072–074, [cache engine](../spec/cache-engine-and-http.spec.md), [cache peers/tiers](../spec/cache-peer-serving-and-tiers.spec.md), [cache trust/keys](../spec/cache-trust-build-through-and-keys.spec.md), [cache positioning](cache-positioning.md) | Reused manifests/chunks/trust/serving primitives; proposed work does not duplicate cache tiers or add SaaS billing. |
| Distributed build D0–D4, generic `BuildGraph`/adapter SPI, signed leases/fencing, quotas/fairness, `RebuildVerify`, federation | ADR-080–083, [build core](../spec/distributed-build-core.spec.md), [adapter contract](../spec/build-system-adapter-contract.spec.md), [rebuild verification](../spec/build-rebuild-verification.spec.md), [federation](../spec/build-federation-and-shared-builders.spec.md) | Extension point for elastic attested builders, provenance emission and Nix feature adoption. |
| GitOps 2.0 deterministic plan/plan hash, source pinning, rollout authority/state, signed pull permits | ADR-075–079, [GitOps model/plan](../spec/gitops-v2-model-and-plan.spec.md), [builder placement/distribution](../spec/gitops-builder-placement-and-distribution.spec.md), [rollout state/authority](../spec/gitops-rollout-state-and-authority.spec.md), [pull permits](../spec/gitops-pull-permits.spec.md) | Activation/revision binding for provenance gates, impact-aware blast-radius preview and recovery convergence. |
| Policy conjunction, approvals/requests, agent credentials, authority/leases, signed audit chain and forwarding | ADR-051, ADR-058–062, [governance spec](../spec/governance-policy.spec.md), [approvals/state spec](../spec/approvals-and-state-layout.spec.md), [signed audit spec](../spec/signed-audit-chain.spec.md) | Shared enforcement and attribution for agent plans, secret leases, recovery and provenance gates. |
| Integrations and provider protocol v2 (Phase A, B1 and B2 implemented: rollout coupling, revision-pinned concurrent workers, verified revision history and convergent rollback) | [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md), [ADR-089](../adr/089-integration-rollout-workers-and-revision-convergent-rollback.md), [integrations spec](../spec/integrations-and-provider-protocol.spec.md) | Declared application resources, revision-pinned rollout boundary and application-state recovery used by recovery and impact analysis. |
| Pluggable secret backend descriptors, check/rekey, integration `env_files`, credential isolation | [ADR-018](../adr/018-pluggable-secrets-management.md), ADR-063, [secrets spec](../spec/pluggable-secrets-management.spec.md), ADR-088 §6 | Backend descriptor/adaptor model extended with runtime release leases and workload attestation; no vault in core. |
| Catalog-driven CLI/MCP, envelopes/exit codes, schema snapshots | ADR-047–049, ADR-062, [MCP spec](../spec/mcp-server.spec.md), [CLI/MCP surface spec](../spec/cli-policy-and-mcp-surface.spec.md) | Single catalog is the only machine interface; no shell/exec/SSH/repl tools in MCP. |
| Flake/lockfile inspection and remote closure diff preview | [flake spec](../spec/flake-and-lockfile-management.spec.md), [closure diff spec](../spec/remote-closure-diff-preview.spec.md) | Inputs for provenance source revisions, SBOM/impact analysis and agent explanations. |
| Observability events/metrics/conditions and verification matrix | [observability spec](../spec/observability-audit.spec.md), [metrics spec](../spec/observability-metrics.spec.md), [verification matrix](../verification-matrix.md) | Every new feature must emit bounded events/metrics and record proof honestly. |
| Flake evaluation/discovery and lockfile inputs | [ADR-011](../adr/011-parallel-flake-discovery-and-timeout-resilience.md), [ADR-014](../adr/014-flake-and-lockfile-management.md), [ADR-024](../adr/024-single-batch-flake-evaluation.md), [single-batch eval](../spec/single-batch-flake-evaluation.spec.md), [parallel discovery](../spec/parallel-flake-discovery.spec.md), [flake/lockfile spec](../spec/flake-and-lockfile-management.spec.md) | Input snapshot/lock digests, batch evaluation and purity/IFD classification reused by evaluation cache, input mirror, static analysis and update automation. |
| VM verification, health verdicts, rollout gates, DAG waves and integrations | [ADR-025](../adr/025-dag-dependency-rollouts.md), [ADR-029](../adr/029-post-activation-health-verdicts.md), [ADR-054](../adr/054-rollout-gates-maintenance-windows-and-canary.md), [ADR-057](../adr/057-real-nixos-vm-verification.md), [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md), [health spec](../spec/health-verdicts.spec.md), [rollout gates spec](../spec/rollout-gates-canary.spec.md), [DAG spec](../spec/dag-dependency-rollouts.spec.md) | Pre-/post-activation verification, service-aware cohorts, attribution and policy gates without a second scheduler or vendor integration model. |

### Deferred and explicitly limited items the proposals must respect

The roadmap and positioning documents already record limits that are binding
for all proposed directions (see [roadmap § Deferred / future roadmap](roadmap.md#deferred--future-roadmap)
and [cache positioning § Explicit limits](cache-positioning.md#explicit-limits-and-deferrals)):

- **No public discovery, DHT or mDNS.** Peers, tickets and availability are
  explicit/configured or coordinator-derived; Iroh is the only peer transport
  and no inbound TCP listener is added (the opt-in cache HTTP frontend remains
  the only such listener).
- **No Nix remote-store wire protocol in core today.** The roadmap keeps an
  optional future Nix remote-store-over-Iroh adapter as a separate non-core
  adapter. Core store-path distribution is not Nix's daemon wire protocol, and
  the proposed remote-environment direction must keep that separation.
- **No cross-node multi-writer state, consensus, leader election, global
  fair-share scheduler or straggler speculation** beyond documented local
  reservations and `RebuildVerify`. Disjoint declared scopes and
  coordinator-owned campaigns remain.
- **No multi-tenant SaaS control plane in this repository.** API/UI/OIDC/SSO/
  SCIM/RBAC, billing/quotas, hosted gateway/relay, hosted vault, policy-signing
  service and compliance dashboards remain a separate future service consuming
  generic ports, protocol and the `nod-coordinator` library. Core has no
  tenant/vendor logic.
- **Nix compatibility limits.** Lix 2.95.4 is tested; CppNix is not
  live-tested and JSON shapes are handled; Lix rejects CA/dynamic/impure
  derivations typed. No new Nix capability may be claimed without live tests
  in the verification matrix.
- **Out-of-band lifecycle stays external.** Node runtime installation,
  enrollment-token delivery and rescue of unreachable machines are operator
  workflows; recovery work must state this boundary honestly.
- **Secrets/backup/recovery (F5→F9) track.** The roadmap records "next
  features (F5→F9)" as planned and not started without detailing individual
  items in this repository. The proposed
  [attested secrets](../spec/attested-secrets-workload-identity.spec.md) and
  [checkpoints/DR](../spec/generation-checkpoints-disaster-recovery.spec.md)
  directions extend that track only as optional, adapter-driven capabilities;
  they do not claim F5–F9 scope or redefine it.
- **Existing cache/artifact deferrals remain:** no xz/bzip2, TLS termination
  at a reverse proxy, no multi-writer S3 coordination, no background
  rechunk/repack, no transparency log beyond signed manifests/evidence/audit,
  and no legacy schema migration layer (one current schema with explicit
  versioned refusal).
- **No shell, PTY, SSH, general proxy or offline merge engine.** Remote
  actions stay typed capabilities over the node protocol; `nod exec` stays
  argv-only/no-PTY/not MCP-exposed. Any proposed access streams use declared
  service descriptors over existing Iroh with loopback-only client forwarding,
  and offline operations refuse conflicts instead of claiming CRDT/multi-writer
  reconciliation.

## Non-negotiable design guardrails

All proposed specifications inherit these rules; they are stated here once and
referenced rather than repeated.

- **G1 — Hexagonal boundaries and pure domain.** Domain code stays free of
  I/O, subprocess, network and presentation dependencies; application
  orchestrates use cases through ports; infrastructure implements adapters;
  presentation wires CLI/MCP/daemon. Nix, vendor, cloud, agent-vendor and
  host-specific logic stays behind adapters. No `anyhow!` in core; typed
  `NodError` variants and stable error codes.
- **G2 — DRY and one source of truth.** Extend existing types, services,
  state machines and protocol features before adding parallel ones.
  `application/catalog.rs` remains the single machine-facing operation registry;
  no second tool list. Reuse store-path distribution, build graph, trust,
  approval, audit, state-layout, lock and staging primitives rather than
  copying them. Shared rules live in this document and in the referenced
  specifications.
- **G3 — Open validated descriptors and taxonomies.** User-extensible
  dimensions are validated ids or data descriptors with structural
  validation, not vendor enums. Closed enums stay reserved for
  protocol/state-machine/error semantics. Unknown fields, secret-like keys in
  metadata and unbounded values fail closed.
- **G4 — Transport/protocol neutrality.** New remote behavior uses
  `nod-node/1` canonical JSON frames over existing transports (Iroh primary,
  optional outbound TLS fallback, UDS/in-process for tests), with explicit
  version/feature negotiation and typed refusal on mismatch. No SSH, no
  arbitrary shell, no hidden listener; stock Nix protocol compatibility is an
  adapter/opt-in surface, not the core transport.
- **G5 — Fail-closed typed errors, no silent downgrade.** Every unsupported
  feature, trust failure, verification mismatch, policy denial, missing
  precondition or incompatible state/protocol fails with a stable typed error.
  Never fall back to a weaker verification mode, implicit privilege or legacy
  shape.
- **G6 — Least authority, policy, approvals and audit by default.** Effective
  abilities = configured ∩ runtime preconditions ∩ local policy. Mutating,
  destructive or trust-sensitive operations require policy evaluation, plan
  binding where applicable and single-use approvals where policy demands it;
  they emit signed audit entries with actor chain/correlation. Roles, labels
  and tags are selectors, never grants.
- **G7 — Secrets never leave controlled channels.** No secret values in argv,
  environment listings, config reports, logs, events, audit, metrics,
  manifests, descriptors, plans, error details or state files outside
  explicitly designed private stores. Reference secrets by validated names/ids;
  redact diagnostics; bound text fields.
- **G8 — Observable and bounded.** New state changes emit structured events,
  metrics/gauges and progress through existing observability contracts with
  bounded, low-cardinality labels and no tickets/secrets/high-cardinality
  identifiers. All queues, streams, manifests, text fields, retries and
  caches are bounded with disk/time/memory preflight.
- **G9 — One current schema and migration discipline.** Strict configs and
  state layouts reject unknown/legacy fields. Any protocol, state or catalog
  DTO change bumps the relevant schema/version, regenerates committed schema
  snapshots with `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`, changes
  plan hashes where bound, rejects old state typed, and records migration/
  rollout notes. No compatibility aliases or silent migration layers.
- **G10 — Self-hosted parity; no SaaS or vendor logic in the repository.**
  Every capability must work self-hosted without phone-home, license gates or
  mandatory external services. Hosted multi-tenant API/UI/identity/billing/
  quota/compliance services remain separate consumers of generic ports and
  protocol.
- **G11 — State layout discipline.** Private state (`private/` 0700/0600) holds
  keys, credentials, leases and sensitive state; shared operational state
  (`shared/` 2770/0660) uses atomic temp+rename, locks and non-destructive
  cleanup. New state is versioned, bounded, rebuildable where possible and
  documented in the state layout specification.
- **G12 — Verification before effect.** Verify identity, signatures, trust,
  revocation, manifests, closure digests, plans and content before import,
  activation, materialization or credential release. On mismatch, quarantine
  and never activate.
- **G13 — Compatibility and upstream honesty.** Do not claim a Nix/feature
  behaviour until it is live-tested and recorded; detect flavour/features at
  runtime, gate experimental behaviour explicitly and document limits in the
  verification matrix and roadmap.
- **G14 — Planning does not implement.** Documents in this set are proposed;
  no code, config, schema or protocol may be described as implemented until an
  accepted ADR and implementation spec exist and the slices pass the quality
  gate.

## Capability map

Proposed capability names are illustrative planning names; final ids,
operation names and descriptor schemas are decided in the corresponding ADR
and implementation spec. Existing capability ids and semantics are not
changed by this document.

| Proposed direction | Proposed capability/adapter surfaces | Generic ports and adapters (boundary) | Reuses existing foundation |
|---|---|---|---|
| [Supply-chain provenance](../spec/supply-chain-provenance.spec.md) | `provenance.verify`, `provenance.attest`, `provenance.log` (illustrative) | Attestation predicate/format, issuer trust and transparency-log storage/witness/external interop adapters | Store-path trust/manifests, build evidence/`RebuildVerify`, GitOps plan/source pinning, signed audit, policy/approvals |
| [Agent operations](../spec/agent-operations.spec.md) | Agent operation plan/observe/explain/apply operations; plan-hash-bound grants | Runbook descriptor registry/validation, plan execution, simulation and approval ports over catalog operations | Capability catalog, CLI/MCP adapter, policy/approvals/audit, GitOps/build plan hashes, agent credentials |
| [Store over Iroh and remote environments](../spec/store-over-iroh-and-remote-environments.spec.md) | `store.lazy`/streaming, lightweight client sessions, optional non-core remote-store adapter, remote env sessions | Lazy NAR/tree source, verified staging/materialization, Nix store protocol bridge, environment descriptor adapters | `store-path-v1`, cache HTTP frontend, Iroh/identity/trust, distributed build, GC leases |
| [Attested secrets and workload identity](../spec/attested-secrets-workload-identity.spec.md) | `secrets.release`, lease/rotate/revoke; workload identity descriptors | Secret release, workload attestation, delivery and external vault/identity adapters | Identity/trust, closure/generation digests, secret backend descriptors, policy/approvals/audit, `env_files` isolation |
| [Generation checkpoints and disaster recovery](../spec/generation-checkpoints-disaster-recovery.spec.md) | `checkpoint.*`/`recovery.*` plan, verify, restore, drill | Snapshot/restore adapters, encryption/key-provider adapter, checkpoint store, drill runner | Generations/rollback, rollout authority/plan hash, integrations state, store-path distribution, state layout, audit |
| [Nix SBOM and impact analysis](../spec/nix-sbom-and-impact-analysis.spec.md) | Read-only SBOM export, vulnerability query, impact/blast-radius preview | Nix derivation/closure graph extractor, SBOM/vulnerability source and format adapters, topology impact adapter | Closure graphs/diff preview, fleet graph/topology, GitOps plan/rollout waves, inventory, audit |
| [Elastic federated builders](../spec/elastic-federated-builders.spec.md) | Extends `build.*` with provisioning/attestation/capacity/metering descriptors | Ephemeral builder provisioner, builder attestation, capacity/cost-event sink adapters | Build adapter SPI/plans/leases/fencing, quotas/fairness, `RebuildVerify`, federation, store-path distribution |
| [Nix evolution adoption](../spec/nix-evolution-adoption.spec.md) | Runtime Nix flavour/feature descriptors on capabilities/adapters; feature-gated capability surfaces | Nix CLI/flavor probe, feature fixtures, build-system adapters for external build systems | Build adapter contract, store-path CA parsing, capability feature labels, flake/lockfile tools, verification matrix |
| [Distributed evaluation cache](../spec/distributed-eval-cache.spec.md) | `eval.cache` lookup/store/status/serve/purge (working names) | Content-addressed evaluation entry store, key/profile normalization, evaluator-profile adapter, serving/eviction adapter | Single-batch/parallel evaluation, flake/lockfile, build adapter purity/IFD classification, Nix evolution feature profile, node protocol, cache mechanics, provenance/audit |
| [Flake-input mirror and registry](../spec/flake-input-mirror-and-registry.spec.md) | `inputs.mirror` fetch/serve/verify/status; signed source bundles and private registry (working names) | Open source-format/transport adapters, signed content-addressed bundle store, registry descriptor/allowlist/revocation | Flake/lockfile pinning, evaluation source snapshots, generic artifacts and store-path transport, node protocol/Iroh, trust/revocation, policy/audit |
| [Pre-rollout verification environments](../spec/pre-rollout-verification-environments.spec.md) | `verification` scenario/run/status/evidence and gate (working names) | Verification scenario/check descriptors; shared ephemeral runtime/provisioner port, check/evidence adapters | Elastic federated builders provisioner lifecycle, rollout gates/canary, health verdicts, VM verification, GitOps plan/authority, store-path distribution, provenance/attestation, audit |
| [Fleet static analysis](../spec/fleet-static-analysis.spec.md) | `analysis` run/check/explain/report (working names; preflight input to plan/check/CI) | Fact-extractor and rule-pack descriptors/adapters; open fact/rule/diagnostic model | Fleet graph/topology, evaluator/single-batch evaluation, DAG/`dependsOn`, integrations declarations, GitOps plan/preflight, policy/audit |
| [Service-aware rolling upgrades](../spec/service-aware-rolling-upgrades.spec.md) | Service/workload graph and cohort planning; extends rollout operations | Workload/systemd graph adapter, open drain/traffic-controller adapters, typed workload-control adapter | Rollout waves/canary/gates/health verdicts, deployment locks, GitOps plan/state/pull permits, DAG rollouts, integration dependencies (ADR-089 boundary), audit |
| [Fleet bisect and change attribution](../spec/fleet-bisect-and-change-attribution.spec.md) | `attribution`/`bisect` explain/search/plan/sandboxed run (working names) | Read-only history/evidence readers, regression-oracle adapter, pre-rollout environment oracle, report store | Generation/rollout/audit/health history, closure diff, flake/lock updates, SBOM/impact, pre-rollout verification, provenance, offline bundles |
| [Capability zero-trust access](../spec/capability-zero-trust-access.spec.md) | `access` service descriptors, ephemeral leases, status/revoke (no shell/PTY) | Service/protocol/connector descriptors, access authorizer/evaluator, client loopback forwarder, optional recording adapter | Node protocol/Iroh identity, policy/approvals/agent credentials/signed audit, workload identity, `nod exec` argv-only boundary, no new listener |
| [Hardware and node attestation](../spec/hardware-node-attestation.spec.md) | `attestation` challenge/verify/status/quarantine and consumer gates (working names) | Open attestor/verifier descriptors and adapters (TPM 2.0/UEFI/Secure Boot/etc.), trust-anchor/endorsement/revocation store, evidence store | Node identity/trust/revocation, supply-chain provenance, attested secrets, elastic builder admission, rollout/pull gates, recovery, offline bundles |
| [Offline and air-gapped operations](../spec/offline-airgap-operations.spec.md) | `offline` bundle export/import/inspect/status, spool sync, existing pull-permit alignment | Bundle porter adapters (directory/removable/Iroh explicit tickets), entry validators, audit/evidence spool, authority/lease expiry | GitOps pull permits/authority/desired-state queue, store-path distribution, flake input mirror, recovery checkpoints, signed audit forwarding, trust/delegation |
| [Nix-aware update automation](../spec/nix-update-automation.spec.md) | `updates` discover/propose/verify/submit/status (working names) | Update discovery/advisory adapters, open proposal-sink port (forge adapters non-core), verification/plan/impact ports, bounded scheduler | Flake/lockfile management, input mirror, evaluation cache, SBOM/impact/advisory sources, pre-rollout verification, static analysis, GitOps plan, provenance, policy/approvals/audit |
| [Trust domains and delegation](../spec/trust-domains-and-delegation.spec.md) | Trust-domain/tenant scopes; delegation create/revoke/status, scoped agents, audit export (working names) | Domain descriptors/anchors, delegation evaluator, domain-scoped state/key/evidence adapters, audit export port | Existing tenant/trust-domain binding, node identity/trust, policy composition/approvals/agent credentials/audit, coordinator authority/leases, federation/cache peers, provenance, secrets, offline |

The only new cross-cutting capability concept is the *evidence, attestation and
policy layer* shared by provenance, SBOM/impact, recovery, secret release,
hardware/node attestation and provenance-gated distribution. It must be one set
of ports/models extended by adapters, not parallel verification stacks.

### Shared extension boundaries for the additional directions

To avoid duplicating primitives across the proposed directions, these shared
contracts are owned once and consumed elsewhere:

- **Evidence, attestation and policy:** hardware/node attestation defines the
  shared attestation gate/claims contract; secret release, builder acceptance/
  provenance, verification environments, rollout gates and recovery consume it
  and keep their own lease/statement/gate logic. Provenance remains the
  statement/log/policy layer; verification evidence remains scenario/gate
  evidence; none of them copies another's trust stack.
- **Access, identity and agents:** capability zero-trust access uses node
  identity/Iroh, existing policy/approvals/agent credentials and optional
  workload identity/domain delegation. It adds no SSH/shell/PTY/new listener;
  streams are declared service descriptors over existing Iroh with
  loopback-only client forwarding.
- **Pinned inputs, evaluation and updates:** flake-input mirror and
  distributed evaluation cache share lockfile/source-snapshot digests with
  flake/lockfile and GitOps source pinning; update automation composes those
  with SBOM/impact, static analysis, pre-rollout verification and GitOps plan
  preview. Git/GitHub/forge/GitLab specifics stay in non-core adapters.
- **Provisioning, facts and traffic:** pre-rollout verification reuses the
  elastic-builder runtime/provisioner descriptor and lifecycle; fleet static
  analysis feeds service graphs, preflight gates and update summaries; service-
  aware upgrades reuse health verdicts/probes and use open traffic/ingress
  adapter descriptors. No vendor provisioner/ingress/service-mesh enums in core.
- **Offline, domains and authority:** offline bundles compose signed input
  mirrors, store closures, GitOps pull permits/authority/desired state,
  checkpoints, trust/revocation updates and evidence; trust domains scope
  existing grants/policies/leases/audit and delegation for caches/builders/
  coordinator/peers. Neither introduces consensus/CRDT/multi-writer state.
- **No duplication of guardrails:** each proposed spec references G1–G14 here;
  shared schema/version, state layout, audit, observability and out-of-band
  boundary rules apply to every new descriptor, protocol feature and state
  document.

## Dependency graph and sequencing

```text
Core trust and evidence chain:
(a) Supply-chain provenance ──┬──> (f) SBOM and impact analysis ──> (n) attribution
                              ├──> (g) Elastic federated builders (emit provenance)
                              ├──> (c) Store over Iroh / remote environments (policy gate)
                              └──> (d) Attested secrets and workload identity
(a) / (f) / (d) ─────────────────> (e) Generation checkpoints and disaster recovery

Input, evaluation and analysis:
(h) Nix evolution adoption ──────> feature profiles for (i), (a), (c), (f), (g)
(j) Flake input mirror/registry ─> pinned sources for (i), (r), (q)
(i) Distributed evaluation cache ─> deterministic evaluation data for (r), (n)
(l) Fleet static analysis ───────> facts for (m), preflight for (k), (r)

Verification, operations and trust:
(k) Pre-rollout verification ────> gates/tests for (m), (r), (n) sandbox oracle
(p) Hardware/node attestation ───> evidence for (d), (a), (g), (k), recovery
(s) Trust domains and delegation ─> scoped policy/grants for (o), (q), (g), (c)
(o) Capability zero-trust access ─> consumes (d), (s), policy/approvals
(q) Offline/air-gap operations ──> composes (j), (c), (e), (s) and pull permits
(m) Service-aware upgrades ──────> consumes (k), (l), health/rollout primitives
(r) Nix-aware update automation ─> composes (j), (i), (f), (l), (k), plan preview
(n) Fleet bisect/attribution ────> reads rollout/health/audit + (f), (k) optional
(b) Agent operations ────────────> policy/approval/audit facade over mutating capabilities
```

| Dependency | Meaning |
|---|---|
| (a) → (f) | SBOM/impact consumes provenance/attestation evidence as optional confidence input; it must still work from closure graphs alone. |
| (a) → (g) | Elastic builders emit standard provenance/attestation envelopes; provenance does not depend on builders being ephemeral. |
| (a) → (c) | Store/remote-environment materialization can require valid provenance under policy; provenance transport and verification exist independently. |
| (a) → (d) | Secret release can bind leases to attested closure/generation identity and provenance policy checks. |
| (a)/(f)/(d) → (e) | Recovery checkpoints bind verified closures, advisories/impact metadata and secret references; secrets are restored through the secret path, not copied into checkpoints. |
| (h) → (a)/(c)/(f)/(g) | Feature detection/gating lets plans and adapters reject or adapt CA/dynamic/lazy-tree/external-build behaviours fail-closed. |
| (h)/(j) → (i) | Evaluation cache keys use the validated evaluator feature profile and pinned source/lock digests; no cache reuse across incompatible profiles or unpinned inputs. |
| (j) → (i)/(r)/(q) | Input mirror supplies lock-pinned source bundles consumed by the evaluation cache, update discovery and offline bundles; it does not replace lockfile parsing. |
| (f)/(l)/(k) → (m) | Service-aware planning consumes impact/static facts and optional pre-rollout verification evidence; it adds no second health or rule engine. |
| (l) → (k)/(m)/(r) | Static analysis facts/preflight findings feed scenario selection, workload graph inputs and update proposal summaries; static reporting is not runtime proof. |
| (k) → (m)/(r)/(n) | Pre-rollout environments provide verification evidence/gates for service-aware upgrades and updates, and the sandbox oracle for automated bisect; they never mutate live hosts. |
| (p) → (a)/(d)/(g)/(k) | Hardware/node attestation supplies a shared verified-evidence/gate contract consumed by provenance, secret release, builder admission, verification and rollout gates; each consumer keeps its policy. |
| (s) → (c)/(g)/(o)/(q) | Trust domains/delegation scope existing policies, grants, leases and audit for cross-domain caches, builders, coordinator/peers, access and offline updates; no shared multi-writer authority. |
| (o) → (d)/(s) | Access streams bind actor/workload identity/approval and domain delegation; no shell/PTY/SSH/new listener is introduced. |
| (q) → (j)/(c)/(e)/(s) | Offline bundles compose input mirror/store-path/checkpoints/permits/trust updates and refuse conflicts; no CRDT/multi-writer merge. |
| (r) → (i)/(j)/(f)/(l)/(k) | Update automation composes evaluation/source/SBOM/static/verification evidence and GitOps plan preview; proposals never auto-write/merge/deploy. |
| (n) → (f)/(k)/(q)/(c) | Attribution/bisect reads existing history/impact/closure/input data and uses isolated verification environments only for sandboxed bisect. |
| (b) → all mutating capabilities | Agent plans are a policy/approval/audit facade over existing typed operations; they add no second execution path. |

### Recommended first bets

The ordering below is a proposal for discussion, not a schedule. Dates,
effort and release targets are deliberately omitted.

1. **Nix evolution adoption foundation (h, slices 1–2).** Lowest protocol risk:
   it strengthens the existing adapter capability/feature contract, gives
   operators honest visibility into Lix/CppNix feature limits, and unblocks
   every later model that depends on CA/dynamic/lazy-tree/external-build
   semantics. Proof is mostly fixture/VM and typed-refusal testing.
2. **Supply-chain provenance foundation (a, slices 1–2; observe-only policy
   first).** Directly extends implemented build evidence, signed manifests,
   `RebuildVerify`, GitOps source pinning and audit. It creates the shared
   evidence model that later gates distribution, secret release, recovery and
   federated builders need. Start with offline verification and shadow
   evaluation to avoid enforcement churn.
3. **Nix SBOM and impact analysis read-only path (f, slices 1–2).** Read-only
   and offline-first over existing closure graphs, diff preview, fleet graph
   and topology; provides immediate user value across all segments and feeds
   blast-radius/recovery previews without mutating authority.
4. **Agent operations planning/observe/explain (b, slices 1–2).** High leverage
   for agent-native use, but keep it to declarative descriptors, read-only
   planning/explanation and existing policy/approval/audit bindings before any
   apply orchestration; this also exercises the catalog/evidence outputs from
   (a) and (f) without adding shell access.
5. **Then evaluate (c) lazy store/remote environments and (g) elastic
   builders** based on user demand and Nix feature maturity. Both are
   high-value but carry protocol, Nix-compatibility and data-plane risk; (c)
   starts with verified lazy streaming over existing `store-path-v1` and keeps
   a Nix remote-store adapter separate/non-core, while (g) starts with
   scheduling/metering/attestation descriptors before any provisioner adapter.
6. **Attested secrets (d) and checkpoints/DR (e)** last among the new trust
   layers because they depend on stable closure/generation identity,
   provenance, integration reconciliation (ADR-088/089) and recovery drills; their
   blast radius and approval requirements are the highest. Their descriptor and
   port designs can be reviewed earlier, but implementation starts after the
   identity/evidence primitives are proven.
7. **Input and evaluation foundations (j) flake-input mirror and (i)
   evaluation cache** can be planned after (h) gives validated evaluator
   profiles and lock/source digests exist; both are read-mostly, self-hosted
   and reusable by updates/offline work. Start with local verification/export
   and bounded stores before shared serving.
8. **Read-only fleet analysis and attribution (l) static analysis and (n)
   read-only attribution**, then **pre-rollout verification (k)**. These reuse
   plan/facts/health/audit/closure data, produce reviewable findings/evidence
   and provide the verification/oracle boundary needed before **service-aware
   upgrades (m)** and **update automation (r)** execute anything.
9. **Higher-blast-radius trust and access directions later:** **(p) hardware/
   node attestation**, **(s) trust domains/delegation**, **(o) capability
   zero-trust access** and **(q) offline/air-gapped operations**, sequenced by
   demand and trust maturity. (q) can start early for air-gapped users once
   input mirror/store distribution/pull permits/trust-domain primitives exist;
   (p) feeds policy-required gates in (d)/(g)/(k)/(a); (s) must precede
   cross-organisation federation/access/offline delegation; (o) stays
   no-shell/no-SSH/no-new-listener and follows workload identity/domain policy.
10. **Operational automation (m) service-aware upgrades and (r) update
   automation** follow once (k)/(l) graphs/evidence, (f) impact and existing
   GitOps plan/rollout primitives are stable; both remain review/gate-driven
   and add no consensus/vendor scheduler/forge logic in core.

Rationale: first bets are read-mostly, reuse implemented foundations, produce
verifiable evidence and tighten fail-closed boundaries without changing
existing wire/state semantics unnecessarily. Higher-blast-radius features
follow once the evidence, policy and compatibility foundations are stable.

### Graduation and sequencing

A direction in this backlog graduates to work only through this sequence:

1. **Review this direction** with maintainers/users; resolve the open product
   decisions listed in each spec and this document.
2. **Write and accept an ADR** in `docs/adr/` recording context, decision,
   rejected alternatives, breaking changes and limits. ADR status must be
   `Accepted` before implementation is claimed.
3. **Write/update implementation specification(s)** in `docs/spec/` with
   normative contracts, schemas, state versions, error codes, config/module
   options, CLI/catalog/MCP operations and migration notes. Update existing
   specs instead of duplicating them; cross-link shared rules here.
4. **Implement in bounded slices** behind off-by-default configuration and
   feature negotiation; each slice adds unit/property/integration/failure/
   VM proof as appropriate and updates the verification matrix.
5. **Synchronize documentation and release notes**: regenerate schema
   snapshots, update `docs/reference/configuration.md`, `docs/agent-guide.md`
   (if machine guidance changes), `roadmap.md`, `README.md` and `CHANGELOG.md`
   only after checks pass.
6. **Record limits honestly** in the verification matrix and roadmap;
   untested Nix flavour/feature combinations remain explicit limits.

## Cross-cutting product and business notes (architecture-relevant)

These notes constrain architecture and interfaces; they are not marketing
claims.

### Segments and value

| Segment | Primary augmentation value | Architectural implication |
|---|---|---|
| Private Nix users / small self-hosted setups | Lightweight store/cache/build/dev client, simpler verified distribution, safe agent assistance, simple recovery | A minimal client/session path must not require a NixOS daemon, full fleet config or GitOps scope; defaults off; single-node and few-node setups remain first-class. |
| Teams and MSPs | Shared builders/cache, policy/approvals/audit, trust domains/namespaces, integration reconciliation, SBOM/impact preview and restore drills across managed fleets | Multi-customer-like separation uses existing namespaces/trust domains and explicit grants, not SaaS tenancy; provider/integration additions stay adapter-driven. |
| Enterprises and regulated environments | Signed provenance/attestations, SBOM/CVE impact evidence, policy gates, federated quotas/audit, tested recovery and attestable operations | External PKI, transparency log, scanner/DB, vault, TPM/TEE attestation, IdP/MFA and checkpoint storage integrate through open adapters; no vendor lock-in or compliance certification claims in core. |

### Open-core boundary

- The core repository stays fully functional self-hosted, with no license
  gate, phone-home or mandatory hosted dependency. New capabilities added
  here keep self-hosted parity and generic ports.
- Hosted/multi-tenant concerns—API/UI, OIDC/SSO/SCIM/RBAC, billing/quotas,
  hosted gateways/relays, hosted artifact/build services, managed vault,
  policy-signing service and compliance dashboards—belong to a separate future
  control-plane service consuming nod's protocol, ports and
  `nod-coordinator` library (as recorded in the roadmap).
- Architecture must keep that boundary possible: namespace/tenant identifiers
  where needed, injectable signing/identity/storage/attestation adapters,
  usage/metering event exports instead of pricing logic, and no vendor SDK or
  cloud-specific assumptions in domain/application.

## Cross-cutting risks

| Risk | Mitigation |
|---|---|
| Feature sprawl and duplicated primitives | Guardrails G2/G3; mandatory relationship sections; reuse ports/state/protocol; one evidence model shared across directions. |
| Verification theatre or overclaiming | Guardrail G12/G13; shadow/observe modes first; explicit confidence/limits; only claim after live fixtures/VM proof and matrix entries. |
| Huge CRDT/multi-writer temptation for recovery/elastic builders | Keep coordinator authority, disjoint scopes and single-writer state per invariant; explicit limits documented; no consensus claims. |
| Key compromise / trust-chain weak links | Existing identity lifecycle, revocation, trust anchors and signed audit; separation of keys by purpose; no secrets in metadata; revocation always wins; optional witness/quorum adapters evaluated explicitly. |
| Upstream Nix/Lix divergence | Feature detection and fixtures first; typed unsupported errors; adapter isolation; no version-string-only assumptions. |
| Cross-org confidentiality in federated builders/secrets | Explicit grants/quotas, data classification in descriptors, policy-gated inputs, provenance without private source leakage, no default sharing. |
| Migration/state breakage | Schema/version bumps, plan-hash binding, typed refusals, migration notes and rollout ordering in every implementation spec; no silent compatibility layer. |
| Out-of-band bootstrap assumed solved | Recovery/DR specs state the boundary; drills test what nod can do and document external steps for unreachable hardware/key loss. |
| Offline divergence mistaken for sync | Single authority/epoch/pull-permit semantics remain; conflicts are refused typed, never merged; no CRDT/consensus claim; expired authority fails closed. |
| Access proxy drifting into shell/SSH/proxy | Declared service descriptors only, no shell/PTY/SSH/arbitrary target, no new inbound listener, loopback-only client forward; `nod exec` stays argv-only/no-PTY/MCP-excluded. |
| Attestation or static analysis overclaim | Open adapter descriptors, explicit TCB/coverage/TOCTOU/unknown-data limits, observe/off defaults, live-tested adapter claims only in verification matrix. |
| Update/analysis automation noise or auto-writes | Off by default, draft/proposal-only core, approvals/plan/verification evidence gates, open sink adapters, bounded rate/attempts/retention; no automatic merge/deploy. |
| Cross-domain trust leakage | Explicit domain descriptors/grants/revocation/epoch, fail-closed default deny, per-domain state/keys/evidence/audit isolation, one domain per node baseline and documented shared-host limits. |

## Proposed direction specifications (document index)

All are **Proposed — planning only; no implementation claimed** (2026-12-29):

1. [Supply-chain provenance and verifiable attestations](../spec/supply-chain-provenance.spec.md)
2. [Agent-native Nix operations](../spec/agent-operations.spec.md)
3. [Store over Iroh and remote environments](../spec/store-over-iroh-and-remote-environments.spec.md)
4. [Attested secrets and workload identity](../spec/attested-secrets-workload-identity.spec.md)
5. [Generation checkpoints and disaster recovery](../spec/generation-checkpoints-disaster-recovery.spec.md)
6. [Nix SBOM and impact analysis](../spec/nix-sbom-and-impact-analysis.spec.md)
7. [Elastic federated builders](../spec/elastic-federated-builders.spec.md)
8. [Nix evolution adoption](../spec/nix-evolution-adoption.spec.md)
9. [Deterministic shared evaluation cache](../spec/distributed-eval-cache.spec.md)
10. [Signed flake-input mirror and private registry](../spec/flake-input-mirror-and-registry.spec.md)
11. [Pre-rollout verification environments](../spec/pre-rollout-verification-environments.spec.md)
12. [Fleet static analysis](../spec/fleet-static-analysis.spec.md)
13. [Service-aware rolling upgrades](../spec/service-aware-rolling-upgrades.spec.md)
14. [Fleet bisect and change attribution](../spec/fleet-bisect-and-change-attribution.spec.md)
15. [Capability-based zero-trust access](../spec/capability-zero-trust-access.spec.md)
16. [Hardware and node attestation](../spec/hardware-node-attestation.spec.md)
17. [Offline and air-gapped operations](../spec/offline-airgap-operations.spec.md)
18. [Nix-aware update and security automation](../spec/nix-update-automation.spec.md)
19. [Trust domains and delegation](../spec/trust-domains-and-delegation.spec.md)

## Open questions

1. **F5–F9 mapping.** The roadmap names "next features (F5→F9)" as planned
   without itemising them in this repository. Owners should confirm whether
   the secret-lease and backup/recovery proposals correspond to specific F5–F9
   items or sit beside them.
2. **First-bet priority.** The recommended ordering weights safety and reuse;
   if private-user value (lightweight remote environments, SBOM) should lead,
   confirm the trade-off before ADRs are written.
3. **Proposed naming.** Capability namespaces (`provenance.*`, `agent.*`,
   `store.lazy`, `secrets.*`, `checkpoint.*`/`recovery.*`, `sbom.*`/`impact.*`,
   `build.provision`, `nix.*`, `eval.cache`, `inputs.mirror`, `verification.*`,
   `analysis.*`, `service_rollout.*`, `attribution.*`/`bisect.*`, `access.*`,
   `attestation.*`, `offline.*`, `updates.*`, `domain.*`/`delegation.*`) are
   working labels; final ids must be checked against existing ids and catalog
   naming in each ADR.
4. **Default enforcement posture.** Whether provenance/SBOM become
   default-required policy gates later or remain explicit policy switches;
   recommended default for all first slices is off/observe-only with fail-closed
   opt-in.
5. **Interop targets.** Which external formats/services (transparency logs,
   SPDX/CycloneDX versions, vulnerability feeds, OCI/SPIFFE conventions,
   external build systems) should receive first adapters—kept adapter-only and
   decided by demand.
6. **Packaging boundary for the lightweight client and remote-store adapter.**
   Whether they ship in this repository as non-core adapters/binaries or
   separate crates/projects must be decided before design freeze; the core
   boundary (no Nix remote-store dependency in core) is fixed.
7. **Evaluation-cache trust and evaluator equivalence.** Recommended default:
   local recompute on miss, node/cache signer allowlists, validated evaluator
   profile in the key, no cross-flavour/version reuse without live-tested
   equivalence; decide whether optional cache-node serving reuses cache-node
   storage/eviction accounting only.
8. **Flake-input bundle/transport ownership.** Recommended default: reuse
   generic artifact/input-mirror content-addressed data + node protocol/Iroh
   with optional opt-in read-only HTTP adapter, lock-pinned snapshots only, no
   public registry; decide first source-format fixtures and retention.
9. **Verification environment runtime boundary.** Recommended default: reuse
   the elastic-builder provisioner/runtime descriptor and lifecycle port; the
   in-repo test adapter proves the boundary, real microVM/container adapters
   stay non-core; default isolated network/no production secrets.
10. **Static-analysis rule-pack execution model.** Recommended default:
    deterministic declarative rules over validated facts in domain plus
    policy-gated non-core rule-pack adapters with conformance fixtures—no
    scripting/arbitrary code; observe-only default, deny explicit.
11. **Trust-domain baseline.** Recommended default: flat explicit domains with
    explicit non-transitive grants, one domain per node/state root; cross-domain
    secret release not granted by the primitive; decide whether shared-host
    multi-domain coordinators need a separate later ADR.
12. **Access recording and forge/update adapter defaults.** Recommended default:
    metadata-only access audit and no content recording unless explicitly
    configured with bounded encrypted adapter/redaction limits; update
    automation produces local proposals and never auto-writes/merges/deploys,
    with forge adapters non-core.
