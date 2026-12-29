# nod — Hardware and Node Attestation Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md),
> [ADR-057](../adr/057-real-nixos-vm-verification.md),
> [ADR-058](../adr/058-per-agent-credentials-and-actor-binding.md),
> [ADR-060](../adr/060-daemon-mediated-approvals-and-state-layout.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [attested secrets and workload identity](attested-secrets-workload-identity.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [elastic federated builders](elastic-federated-builders.spec.md),
> [pre-rollout verification environments](pre-rollout-verification-environments.spec.md),
> [trust domains and delegation](trust-domains-and-delegation.spec.md),
> [offline/air-gap operations](offline-airgap-operations.spec.md),
> [generation checkpoints/DR](generation-checkpoints-disaster-recovery.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [health verdicts](health-verdicts.spec.md).

## Context and motivation

`nod` has node identity, enrollment, trust anchors and revocation (ADR-064/068),
signed permits/leases and audit, and proposed workload identity/provenance/
secret release. Those mechanisms establish *which node key* is talking and
*what policy* applies, but a node or builder's key alone does not prove what
platform/firmware/OS state that node is running. Operators in regulated or
high-assurance environments need to decide whether a node is trustworthy enough
for a sensitive action:

- release short-lived secrets only to a node whose measured boot/secure-boot/
  TPM state matches policy;
- accept build outputs or provenance from an attested builder/verification
  runtime;
- gate rollout/pull permits or recovery restores on node platform state;
- confirm that the node is running the expected closure/generation/configuration
  and has not silently drifted/replayed old evidence.

`nod` currently has no hardware/node attestation model: no open attester/
verifier contract, no challenge/nonce/freshness semantics, no trust-policy/
allowlist/revocation of measurements/attestation roots, no binding to node
identity plus closure/generation, no quarantine state and no consumer gate.
TPM 2.0, measured boot, UEFI Secure Boot and future attestation technologies
must be adapters behind open descriptors—not domain enums or vendor SDKs.

The proposed direction is **hardware and node attestation** through open
attester/verifier descriptors and ports: evidence collection/verification with
trust policy/allowlists/revocation, binding to node identity and verified store
closure/generation, replay/nonce/freshness semantics, failure/quarantine
behavior, out-of-band enrollment/bootstrap boundary, and consumer gates that
integrate with attested secrets, provenance/build acceptance, recovery and
rollout without duplicating them.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Node identity, enrollment, trust anchors and revocation** (ADR-064/068,
  [node-protocol-identity-and-trust.spec.md](node-protocol-identity-and-trust.spec.md))
  remain node Ed25519 identity, enrollment/rotation/revocation and peer trust.
  Attestation adds a verified platform/node state bound to that identity; it
  does not create a second node identity/CA or replace node keys.
- **Attested secrets and workload identity**
  ([attested-secrets-workload-identity.spec.md](attested-secrets-workload-identity.spec.md))
  owns workload identity assertions, secret release leases, delivery channels,
  expiry/renewal/revocation and approval/MFA policy. Hardware/node attestation
  supplies verified evidence/claims through the shared attestation gate port;
  the secret direction decides whether a release requires it and keeps all
  secret handling/delivery rules. It does not duplicate lease/secret logic.
- **Supply-chain provenance**
  ([supply-chain-provenance.spec.md](supply-chain-provenance.spec.md)) owns
  provenance statements, predicate schema, trust policy, transparency log and
  gates. Attestation evidence can be referenced/embedded as claims in provenance
  statements and gates can require it; it does not implement a second statement
  format/log/policy engine. Conversely provenance can prove build output
  linkage; attestation proves/claims node/platform state—they are complementary.
- **Elastic federated builders**
  ([elastic-federated-builders.spec.md](elastic-federated-builders.spec.md))
  already proposes a builder attestation port/boundary and runtime descriptor.
  Hardware/node attestation defines the shared open attester/verifier evidence
  contract/ports; builder admission consumes it through its `BuilderAttestorPort`
  integration rather than defining a second hardware enum/protocol.
- **Pre-rollout verification environments**
  ([pre-rollout-verification-environments.spec.md](pre-rollout-verification-environments.spec.md))
  can require attested runtime/node state for verification executability; it
  consumes this attestation gate and does not collect hardware evidence itself.
- **Store-path distribution and generations/rollout** (ADR-084, ADR-015/078/079,
  [store-path-distribution.spec.md](store-path-distribution.spec.md)):
  verified closure digests/generations/plan hashes are the subject that
  attestation binds to. Attestation does not alter store verification; it
  verifies that the node claims/runs a closure/generation and gates actions
  through policy.
- **Policy, approvals, state layout and signed audit** (ADR-051/060/061,
  governance/approvals/audit specs): trust policy/allowlists/revocation,
  quarantine overrides and consumer gates use existing policy/approval/audit
  and private/shared state conventions—no second policy engine or audit log.
- **Recovery checkpoints** ([generation-checkpoints-disaster-recovery.spec.md](generation-checkpoints-disaster-recovery.spec.md))
  can require attested nodes before restore/activate; checkpoint/restore logic
  remains there. **Trust domains** scope anchors/policies per domain.
- **Offline operations** deliver trust anchor/revocation updates and attestation
  evidence bundles with monotonic epochs/expiry; this direction defines the
  evidence/policy semantics, not bundle transport.

Existing limits preserved: no vendor TPM/TEE/cloud attestation SDK or enum in
domain/application, no OIDC/IdP/billing/SaaS, no public discovery/DHT/SSH, no
new inbound listener, no consensus/multi-writer state, no secrets in evidence/
logs/state/audit, strict schemas/typed errors, and out-of-band hardware
provisioning/enrollment ownership stays external.

## Goals and non-goals

### Goals

1. Define **open attester/verifier descriptors and ports** so hardware/node
   evidence collection and verification (TPM 2.0 quote/event log, measured boot,
   UEFI Secure Boot state, future technologies) are adapters, not domain enums;
   the core owns canonical evidence/challenge/policy/state envelopes only.
2. Provide **challenge/nonce-based evidence flow** with replay protection,
   freshness/expiry, trust-anchor/endorsement allowlists and revocation; verify
   evidence against a configured policy before trusting any claim.
3. **Bind attestation state to node identity and verified closure/generation**
   (and optional workload/plan context), invalidating when identity or
   closure/generation changes so attestation cannot silently cover a different
   system than the one attested.
4. Expose a shared **attestation gate/claims contract** consumed by secret
   release, build/provenance acceptance, rollout/pull gates, verification
   environments and recovery—without implementing those consumers' logic here.
5. Define **failure/quarantine behavior**: clear node attestation states,
   fail-closed typed denials under requiring policy, observe mode, visible
   quarantine/expiry/revocation and recovery paths (re-attestation/approval,
   out-of-band re-enrollment boundary).
6. Specify **honest limits**: no hardware support in core without tested
   adapter; attestation is only as strong as TCB/measurements/policy; cannot
   prove absence of runtime compromise after attestation (TOCTOU); no vendor/
   compliance claim; no guarantee for unreachable/untrusted hardware.
7. Integrate with existing configuration/CLI/catalog/MCP/schema/observability
   conventions and reuse private/shared state/audit patterns.

### Non-goals and limits

- No TPM/TEE/Secure Boot/UEFI implementation or vendor SDK in core; production
  attestors/verifiers are non-core adapters (an in-repo test/software adapter
  may exist as a boundary proof, clearly non-production). No domain enum of
  hardware technologies.
- Not a new identity/CA/enrollment system; node identity/trust/enrollment stays
  ADR-064/068. Hardware endorsement/endorsement-key/TPM ownership and Secure
  Boot key provisioning are **out-of-band** operator/vendor/firmware workflows
  and must be documented as such; nod does not provision hardware trust roots.
- Not a secret vault/lease, provenance log/predicate engine, build scheduler,
  rollout engine, recovery/backup system or compliance certification product;
  consumers keep their own policies/state/logic and consume attestation claims/
  decisions.
- No guarantee that verified boot state remains true after verification
  (runtime compromise/root/daemon/hypervisor or user action can change state);
  freshness/re-attestation policy bounds the window; no attestation of a
  non-cooperating compromised host. No protection against physical attacks
  beyond what the configured adapter/TCB actually measures.
- No default hardware trust anchors embedded in core and no network lookup of
  vendor roots; operators configure trust/allowlists/revocations via adapters/
  policy/offline bundles. No public discovery/DHT.
- No claim that a particular TPM/UEFI/measured-boot stack works until live-
  tested in the verification matrix; no compliance claims (for example FIPS/
  Common Criteria) in core.
- No unbounded evidence/replay cache/attestation state; no secrets or private
  keys in evidence; no multi-writer attestation state consensus.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G3 (open descriptors), G12 (verification before effect) and G13 (honest
compatibility) are central.

### Domain model and ports

Pure domain types (working names):

- **`AttestorDescriptor` / `VerifierDescriptor`** — open validated descriptors
  for evidence kinds/verification adapters: descriptor id/version, evidence
  schema/format ids, supported claim kinds/schema versions, platform/feature
  labels (for example TPM 2.0/UEFI/measured boot as data labels, not core
  enums), trust-anchor/endorsement schema descriptors, freshness/nonce
  requirements, limits (evidence bytes/claims), adapter package/path/version
  reference. Registered by adapters; duplicate/invalid ids fail typed; unknown
  descriptors fail closed.
- **`AttestationChallenge`** — verifier/consumer-issued nonce and binding:
  `challenge_id`, random single-use nonce (by policy), target node id, purpose
  descriptor (open validated purpose id, e.g. secret-release/build/rollout),
  requested claim/evidence descriptors, optional expected closure/generation/
  plan digest, issued_at/expires_at, verifier identity/signature where required.
  Challenges are bounded/expiring and never reusable.
- **`AttestationEvidence`** — canonical signed/opaque bounded envelope: version,
  evidence type/descriptor id/version from an adapter, attester node id,
  challenge nonce/ref, bindings (node id, optional closure/generation/subject
  digests), adapter-encoded evidence payload digest + bounded inline bytes or
  content-addressed artifact ref (bounded size), claimed claims list/opaque
  blob validated by verifier descriptor, issued_at/metadata, attester signature
  (node/attester key). Core treats adapter encoding opaquely but validates
  envelope/bounds/bindings; no secret/private key material; payload limits and
  metadata secret-like key rejection.
- **`AttestationClaim`** — normalized verified output from a verifier adapter:
  open validated `claim_kind_id`/version, subject/value digest or bounded
  canonical value (e.g. verified measurement digest(s), secure-boot state claim,
  platform/endorsement identity), evidence/verifier refs, confidence/limits
  metadata; policy compares claims against trusted allowed values/digests
  defined via descriptors/policy (core does not interpret PCR bit layouts).
- **`AttestationPolicy`** — trusted verifier descriptors/keys/trust anchors/
  endorsement allowlists, accepted claim kinds/required values/digests per
  purpose/role/domain, required bindings (node identity, closure/generation/
  plan/workload context), freshness/max age/nonce rules, revocation/trust store
  epoch, failure mode (`observe|require` per consumer), quarantine rules,
  approval/override mode, limits. Scoped by tenant/trust domain.
- **`AttestationResult/Decision`** — verified/denied/unavailable/expired/
  revoked with typed reason codes, verified claim refs, verifier/trust anchor
  refs, subject binding digest, freshness metadata, verification timestamp
  (trusted clock policy), evidence refs.
- **`NodeAttestationState`** — persisted per-node/domain bounded record: node
  id, descriptor/verifier ids/versions, claim set digest/values refs, bound
  closure root+digest/generation, purpose/scope, verified_at/expires_at,
  state (`unattested|verified|expired|failed|revoked|quarantined`), trust-store
  epoch, last challenge/evidence refs, reason codes; signed where shared and
  atomic/versioned. No secrets/private keys; measurement values may be
  sensitive-ish so storage classification/access policy applies.

Ports:

- `AttestorPort` — collect evidence for a challenge/purpose on the target node
  via configured adapter descriptor; returns bounded `AttestationEvidence`
  (adapter may call hardware/OS interfaces outside domain); failure typed.
- `VerifierPort` — verify evidence encoding/signature/challenge/chain/bindings
  against descriptor/trust anchors/revocation and return normalized claims or
  typed failure; adapter-specific crypto/parsing stays outside core.
- `TrustStorePort` — provide trust anchors/endorsement allowlists/revocation
  state and monotonic trust-store epoch; adapters/config/offline bundles supply
  data; no default vendor roots in core; revocation wins.
- `AttestationStatePort` — read/write/expire/quarantine node attestation state
  following state layout; bounded replay/nonce cache; consumers query
  `AttestationGatePort` (pure policy evaluation over verified claims/state).
- Consumer ports: existing secret release (`attested secrets`), builder
  admission/provenance, rollout/pull gate, verification environment, recovery
  gate ports call this shared gate; no consumer-specific attestation stack.
- Existing identity/trust, policy/approvals/audit, clock, observability and
  transport ports. Node protocol optional messages for challenge/evidence/
  status as below.

### Open descriptors and protocol contracts

- **Technology neutrality**: evidence type/verifier descriptors are validated
  data; core never branches on `"tpm2"`/`"uefi"`/vendor names. An adapter
  descriptor declares how evidence is collected/verified, claim kinds/values,
  trust-anchor requirements and supported freshness mechanisms (nonce, counter,
  wall-clock policy). New attestation technologies plug in as non-core
  adapters/conformance tests; unknown evidence/claim descriptors fail typed.
- **Challenge/nonce protocol**: challenge is randomly generated (bounded CSPRNG
  boundary in adapter/application), single-use, bound to node id/purpose/
  expected subject/expiry. Evidence must echo the exact challenge/nonce and
  node/challenge binding; verifier rejects missing/mismatched/expired/replayed
  nonces and stale evidence beyond policy. Optional monotonic counters/other
  freshness mechanisms are verifier-adapter claims checked by policy; no
  assumption that every hardware supports counters.
- **Binding contract**: evidence/claims/verifier decision include the node id
  and the subject binding presented in the challenge (verified closure root+
  digest/generation/plan/workload context where applicable). Consumers check
  binding matches the action's actual verified closure/generation (from store-
  path verification/rollout state); a mismatch fails closed. Any closure/
  generation change invalidates prior binding for actions requiring binding;
  policy may allow a bounded re-attestation window only if explicitly configured
  and documented, never silently.
- **Node protocol**: optional feature (working name `node-attestation-v1`)
  negotiated alongside existing features; bounded canonical JSON messages for
  challenge delivery, evidence response, status/claims query and revocation
  notice, signed/tenant-trust-domain bound with nonce/expiry. Large evidence
  payloads use bounded inline limit or existing generic artifact/content-
  addressed storage with digest reference; no new data-plane protocol, no new
  inbound listener/SSH/discovery. Mixed peers omit feature and requiring
  consumers fail typed.
- **Trust anchors/endorsements**: trust store data schema is adapter-described,
  versioned, bounded and signed/imported by policy; core validates envelopes/
  epochs/revocation lists without embedding vendor root certificates/endorsement
  keys. Trust-store updates monotonic by epoch (offline bundle/direction) and
  old/stale trust data refused under policy.

### State, consistency and idempotency

- **Attestation state records**: persisted per node/domain in versioned bounded
  state with atomic temp+rename, schema validation and expiry enforcement;
  write-ahead/sign where shared; conflicts (same node/subject different
  claim result at newer/equal epoch) fail typed or replace under explicit
  freshness/epoch policy—never silently average/merge. Records are inspectable/
  auditable; state loss triggers re-attestation, not implicit trust.
- **Nonce/replay cache**: bounded time-indexed cache of outstanding/used
  challenges/nonces per node/verifier/purpose; expired entries pruned;
  overflow fails closed (new challenges refused/limited) rather than unbounded
  growth or accepting replay. Evidence/challenge ids idempotent: repeated
  evidence for same challenge yields same result/replay rejection; challenge
  reuse rejected typed.
- **Expiry/revocation semantics**: `verified` state has hard expiry
  (`expires_at`) from policy/freshness; expired/revoked/trust-epoch-changed
  state transitions to `expired`/`revoked` and is never treated as verified;
  consumers re-check at action time (gate is not cached forever). Revocation
  of trust anchors/endorsement/verifier/node identity invalidates affected
  state; revocation precedence over allowlists; offline revocation freshness
  explicit. Revocation/expiry cannot recall secrets already delivered or
  actions already taken (honest limit).
- **Quarantine**: failed/mismatched/replayed/revoked/expired evidence under
  requiring policy moves node/purpose state to `failed`/`quarantined` with
  reason/evidence refs; sensitive consumers deny typed; observe mode records
  without blocking. Quarantine persists until policy-defined recovery:
  successful re-attestation with new challenge/trust state or explicit
  approval/override (audited) or out-of-band re-enrollment for identity/key
  loss; no automatic timeout clearance without re-verification.
- **No consensus/global mutable trust DB**: each node/domain/coordinator owns
  its configured trust store/attestation state; sharing of verified claims
  across nodes uses signed evidence/statements/offline bundles under trust
  policy, not shared multi-writer state. Trust-store epoch visible in decisions.
- **Limits/bounds**: evidence bytes/claims/challenges cached/attestation records/
  rate per node/purpose/retries bounded; preflight disk bounds; failure leaves
  no partial verified state.

### Trust, security, policy, approvals and audit

- **Threat model**: forged/replayed evidence; compromised attester node or
  malicious adapter; stolen attester key; dishonest/malicious verifier or
  poisoned trust store; revoked/misconfigured allowlist; weak/stale policy or
  TOCTOU after attestation; measurement/event-log tampering or incomplete TCB
  coverage; challenge nonce reuse/predictability; evidence payload containing
  secrets/large data; cross-node/tenant evidence replay (evidence from node A
  presented as node B); closure/generation swap after attestation; compromised
  node root bypassing local evidence collection; privacy leakage of measurement/
  hardware identifiers; denial-of-service via frequent attestation/replay-cache
  exhaustion.
  Mitigations: random single-use bounded challenges bound to node/subject/
  purpose, signature/trust-anchor verification, adapter/alias descriptors
  validated and non-core, trust-store/revocation epoch + fail-closed policy,
  exact node/closure/generation binding and re-check at action time, short
  freshness windows, bounded replay cache/rate limits, secret-free evidence
  schema/validation, tenant/domain scoping, audit, and explicit TCB/TOCTOU/
  hardware-coverage limits. Companies wanting stronger runtime guarantees
  combine with runtime/workload attestation adapters under explicit policy.
- **Verification before effect**: consumers invoke the attestation gate
  immediately before sensitive action (secret release lease, build admission/
  provenance acceptance, rollout/pull activation, recovery restore, verification
  runtime use); require fresh valid verified state/evidence matching subject,
  identity and purpose. Missing/invalid/expired/revoked evidence fails closed
  typed under requiring policy; observe mode records. No silent downgrade to
  identity-only trust.
- **Policy/approvals**: trust anchors/allowlists/claim requirements/freshness/
  quarantine/recovery overrides are policy-controlled and scoped by tenant/
  trust domain; overrides require explicit single-use approvals bound to node/
  subject/purpose/evidence/expiry and are audited; roles/labels selectors not
  grants. Policy changes bump/reload per existing composition/reload; stale
  policy/trust state fails typed. No break-glass implicit.
- **Out-of-band enrollment/bootstrap boundary**: initial node identity
  enrollment (ADR-064/068), hardware ownership/endorsement keys/TPM provisioning,
  Secure Boot key/custom-PK enrollment, BIOS/firmware updates, physical access
  and hardware replacement are operator/firmware/vendor workflows outside nod.
  Nod assumes configured trust anchors/attestation adapters/provisioned
  hardware; documentation/specs state this honestly. Re-enrollment after TPM
  loss/clear or hardware replacement requires out-of-band operator action and
  new attestation; old node identity/evidence revoked explicitly.
- **Audit**: challenge issued, evidence accepted/rejected, claims verified,
  state verified/expired/revoked/quarantined/recovered, policy/trust-store
  changes, overrides and consumer denials emit signed audit entries through
  existing audit with actor chain/correlation/purpose/node id/evidence/claim
  digests/reason codes and bounded detail; never secret values/private keys;
  measurement/hardware ids only as needed/classified in audit, not metrics.
- **Privacy/classification**: measurements/hardware identifiers/claims may leak
  configuration/hardware inventory; classify/limit access/redact in logs and
  reports per policy; evidence storage private/shared per sensitivity; no
  public publication default; offline bundles carry evidence/anchors under
  domain policy.

### CLI, catalog, MCP and schemas

- Working read-only operations: `attestation_status`/`attestation_show`
  (state/claims/expiry/bindings), `attestation_verify` (verify evidence bundle
  offline/local), `attestation_challenge_status`; mutating
  `attestation_refresh`/`attestation_challenge` (request evidence),
  `attestation_quarantine`/recovery or policy/trust-store import operations
  policy/approval/audit classified in `application/catalog.rs` (single source).
  CLI can verify supplied evidence offline against local anchors/policy without
  daemon where possible; node collection/consumption follows daemon protocol.
- Standard envelope/exit-code contract; JSON schemas committed/regenerated with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`. MCP exposes catalog-
  derived read-only status/verify tools and policy-gated lifecycle/refresh
  where appropriate; no shell/exec/SSH/repl tools, no hardware raw commands.
- Consumer integration changes only where needed in existing operations/policy
  inputs (for example optional attestation requirement in secret release,
  builder admission, rollout/pull gate, recovery, verification env); plan
  hashes include attestation policy where bound via versioned schemas.

### NixOS module and configuration

- Strict, off-by-default `[attestation]` node config and matching module options
  configure enablement, attester/verifier adapter descriptors (paths/packages),
  evidence/claim kinds allowed, trust-anchor/endorsement/revocation file/
  adapter references, freshness/TTL/challenge limits, purpose/role policy
  bindings (or refs to policy), failure mode (`observe|require` per consumer),
  state/limits and optional hardware adapter packages. Reuses existing
  identity/trust anchors/state layout rather than duplicating node keys/trust.
- Unknown fields, duplicate/invalid descriptor ids, escaping paths, invalid
  trust schema/epoch, contradictory modes/limits and secret-like keys fail
  config/module evaluation typed. Module options stay generic; no `tpm2`/
  vendor-specific enums or package assumptions in core module beyond adapter
  descriptor references.
- Rollout compatibility: disabled/observe needs no protocol change; enabling
  collection/verification/protocol requires negotiated feature/schema/adapter
  support and typed refusal otherwise; state/evidence schema changes reject
  old records typed, no silent migration.

### Observability and errors

- Stable typed `attestation.*` errors (for example `attestation.disabled`,
  `attestation.unavailable`, `attestation.unsupported`,
  `attestation.challenge_invalid`, `attestation.replay`,
  `attestation.evidence_invalid`, `attestation.verification_failed`,
  `attestation.trust_unknown`, `attestation.policy_denied`,
  `attestation.binding_mismatch`, `attestation.expired`,
  `attestation.revoked`, `attestation.quarantined`, `attestation.approval_required`,
  `attestation.limit`, `attestation.version_mismatch`) mapped into existing
  `NodError`/protocol contract with bounded, secret-free details.
- Events for challenge/evidence/verification outcome, state transitions,
  revocation/quarantine/recovery, policy/trust-store changes and consumer gate
  denials; metrics for attestation attempts/success/failure/expiry by verifier/
  claim kind (bounded labels), active verified/quarantined nodes gauge per
  domain (bounded), latency; no measurement values/hardware serials in metric
  labels (digests only in bounded audit/state).
- Progress/cancellation for challenge/evidence exchange; failures leave no
  partial verified state; conditions visible for quarantined/expired status.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Descriptors, challenge/evidence/claims model and policy evaluation

- Implement pure domain types/descriptors for attester/verifier/evidence/
  challenge/claims/policy/state/decisions, canonical encoding/signature/
  binding validation, trust-store/revocation epoch model, replay/freshness
  semantics and fake ports/adapters.
- Proof: unit tests for descriptor/evidence validation/bounds, challenge nonce
  binding/replay/expiry, claim allowlist/policy evaluation/revocation precedence,
  binding mismatch, secret-like key rejection, quarantine/state transitions,
  observe-vs-require fail-closed; property tests for canonical envelope/digest;
  fuzz harness for evidence decoding bounds.
- Acceptance: same challenge/evidence semantics deterministic; any replay/
  tamper/binding/policy/revocation failure fails typed; no hardware/vendor
  enums or crypto parsing in domain; no secrets in model.

### Slice 2 — Local attester/verifier contract, state/expiry/quarantine and protocol

- Implement an in-repo test/software attester/verifier adapter (clearly non-
  production boundary proof), node-local collection/verification orchestration,
  bounded state/nonce cache/expiry/revocation/quarantine persistence, optional
  node-protocol feature for challenge/evidence/status with signing/bounds/
  negotiation and audit/events.
- Proof: application/infrastructure tests for challenge/evidence round-trip,
  replay/nonce exhaustion, expiry/trust-epoch changes, revocation/quarantine/
  recovery, crash/restart state recovery, protocol codec/negotiation/mixed-peer
  refusal, rate/size limits, tenant binding; failure injection for adapter
  errors/timeouts/corrupt evidence; config/module/schema tests.
- Acceptance: only valid fresh non-replayed evidence yields verified state;
  expired/revoked/quarantined state never passes gate; restart doesn't lose
  required state or resurrect expired state; no new listener/vendor code.

### Slice 3 — Consumer gates: secrets, builders/provenance, rollout, verification,
recovery (with fakes)

- Define/integrate shared `AttestationGatePort` into existing/proposed consumer
  boundaries behind policy/opt-in: secret release (attested secrets), builder
  admission/provenance acceptance (elastic builders/supply-chain provenance),
  rollout/pull preconditions, pre-rollout verification runtime, recovery
  restore; ensure consumers keep their own lease/provenance/gate semantics and
  only consume claims/decisions.
- Proof: integration tests with fake consumers/fixtures for each gate:
  requires-valid/observe/deny/approval-override/expired/revoked/binding change,
  secret release denied without valid attestation and allowed with, builder
  admission/provenance evidence linkage, rollout accept/deny, recovery/
  verification gate; no duplicate lease/logic assertions; audit/approval
  binding; policy composition/reload tests.
- Acceptance: every consumer gate fails closed typed when required evidence is
  absent/invalid/stale/revoked/mismatched; observe mode records only; consumer
  logic/state unaffected when attestation disabled; no duplicated secret/
  provenance engines.

### Slice 4 — External hardware adapter boundary, offline trust updates, VM proof
and docs

- Specify external TPM 2.0/UEFI/Secure Boot/measured-boot adapter conformance
  fixtures (non-core; no vendor SDK in repo core), offline trust-anchor/
  revocation/evidence bundle integration, trust-store epoch propagation,
  privacy/classification, metrics/errors, VM/software-attestation end-to-end
  proof (including simulated evidence/replay/quarantine) and documentation of
  out-of-band enrollment/provisioning boundary and hardware limits.
- Proof: adapter conformance fixtures (offline cryptographic/evidence fixtures
  without real hardware requirement), VM test with test attester/verifier and
  consumer gate (verify/quarantine/revoke/expiry/approval), offline bundle
  update epoch/revocation refusal, leak scan (no secrets/keys in evidence/
  audit/logs), failure-injection matrix; verification-matrix entry states
  software/test adapter live-tested and hardware adapters unsupported/unclaimed
  until separate live tests.
- Acceptance: core contains no hardware implementation/vendor enums; all
  documented hardware/TOCTOU/out-of-band limits recorded; default off;
  schema/CLI/MCP/NixOS docs updated; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Hardware support in core vs adapters | Core defines open descriptors/envelopes/policy only; TPM 2.0/UEFI/Secure Boot/measured boot/future attesters are non-core adapters; in-repo software test adapter proves boundary; no hardware claim without live-tested adapter/matrix entry. |
| Evidence verification model | Verifier adapters validate signatures/chains/challenges and return normalized claims; policy compares claims against configured allowlists; core never parses PCR layouts/vendor structures. |
| Challenge/freshness/replay | Random single-use bounded challenge nonce bound to node/purpose/subject/expiry; bounded replay cache fails closed on exhaustion; optional adapter counters supported; short freshness windows; stale/expired evidence denied. |
| State binding and invalidation | Bind verified state to node identity + verified closure root/digest/generation (+plan/workload where configured); invalidate on identity/closure/generation change; re-check at action time, no long-lived trust cache. |
| Trust store/bootstrap boundary | No vendor roots in core; operators configure trust anchors/endorsements/revocations via config/adapters/offline bundles with monotonic epochs; initial identity/hardware enrollment/provisioning/re-enrollment is out of band, documented honestly. |
| Failure/quarantine behavior | Default off/observe for early slices; `require` explicit config/policy fails closed typed; failed/replayed/revoked/expired evidence quarantines; recovery only via fresh valid re-attestation or explicit approval override/audit/re-enrollment. |
| Consumer integration scope | One shared attestation gate/claims contract consumed by secrets/builders+provenance/rollout/verification/recovery; consumers keep own lease/statement/policy logic; no duplicate attestation stacks. |
| Privacy and limits | Evidence/claims classified; measurements/hardware ids bounded/private by policy, never secret keys in evidence/logs/metrics; TOCTOU/runtime compromise and hardware coverage limits documented; no compliance certification claims. |
