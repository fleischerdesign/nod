# nod — Customer-Held Deployment Authority Specification

> **Status:** Normative implementation specification for ADR-091 — accepted
> 2026-12-31; implementation not started (no implementation is claimed).
> **Date:** 2026-12-31 (ADR-091 proposed 2026-12-30, accepted 2026-12-31)
> **Related:** [product plan](../architecture/product-plan.md),
> [implementation roadmap](../architecture/implementation-roadmap.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md) (accepted),
> [gitops pull permits](gitops-pull-permits.spec.md),
> [coordinator authority](coordinator-authority-and-harness.spec.md),
> [node protocol and trust](node-protocol-identity-and-trust.spec.md),
> [trust domains and delegation](trust-domains-and-delegation.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md).
>
> Normative keywords **MUST**, **MUST NOT**, **SHOULD** and **MAY** have their
> usual meaning. Names marked *(proposed)* do not exist in the current code or
> schema snapshots; existing contracts are named exactly as implemented.
> ADR-091 section 4 is the closed remote-path decision; this specification
> gives its normative enumeration, contracts, state, operations and proof plan.

## Context and motivation

Whoever can authorize a deployment effectively has root on the device. A hosted
service must be unable to deploy anything the customer has not signed, even if
the service is fully compromised.

This does not hold today for a hosted coordinator. Under ADR-079 a target
requires the authenticated peer to equal the permit signer, and with
`authority.kind = "coordinator"` that signer is the configured coordinator. Its
operator would hold deployment authority. Automatic rollback of a pull target
also depends on the coordinator, which issues a separate rollback permit.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Signed pull permits** (`gitops-permit-v2`): `GitOpsPermit`,
  `GitOpsPermitAck`, target verification order, private `pull-permits.json`
  queue, worker execution, health verdicts and `pull_status` in
  [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md) (ADR-079, amended by
  ADR-084/085/087).
- **Store-path distribution** (`store-path-v1`): closure digest
  (`BLAKE3` of canonical closure graph), verified path/chunk/NAR pull,
  `[store.trust].trusted_nodes` and `StoreClosureRef` (ADR-084). A target
  verifies the closure digest from the customer authorization before activation.
- **Remote trust and identity**: Ed25519 `NodeId`/`Signature`, handshake,
  trust anchors, enrollment/revocation/rotation lifecycle, `SignedRequest`,
  signed `PolicyUpdate`/`TrustUpdate`/revocation processing and audit
  (ADR-064/068).
- **Authority and coordinator boundary**: `AuthorityConfig`/`AuthorityKind`
  (`platform`, `coordinator`, `local_gitops`), desired-state authority/leases,
  coordinator worker and the rule that core remains SaaS-agnostic (ADR-068/069).
- **Local activation and health**: `exec.activate`, `exec.rollback`,
  `exec.health`, `HealthVerdict` (`Healthy`, `Degraded`, `DegradedPreExisting`,
  `Unverified`, `PendingReboot`), deployment lock and durable activation record
  (ADR-083, ADR-085, ADR-087, ADR-090).
- **Catalog, CLI and MCP**: operations declared once in
  `crates/nod-application/src/catalog.rs`, read-only MCP filtering and standard
  envelope/exit-code contract (ADR-047).

This direction adds a customer-held deployment authorization layer between
scheduling (coordinator permit) and execution (target pull worker). It does not
add multi-tenant SaaS, hosted signing, a new transport or a second deployment
pipeline. [Supply-chain provenance](supply-chain-provenance.spec.md) is a
separate proposed evidence layer; the trusted-builder release statement in this
specification is the minimum signed input the customer signer checks and can
later be referenced by provenance without depending on it.

## Goals and non-goals

### Goals

1. Separate *scheduling* (when a target acts, coordinator permit) from
   *authorization* (what may run on it, customer signature).
2. A customer-held target accepts an activation action only with a valid permit
   and a valid, unexpired, release-ordered `ReleaseAuthorization`.
3. No other remote path bypasses that rule; the closed list from ADR-091
   section 4 is enforced before policy evaluation.
4. Local rollback after a failing health verdict works without a new signature
   and without a reachable coordinator in customer-held mode.
5. Existing self-hosted, coordinator, platform and local-GitOps setups keep
   their behaviour unchanged by default.
6. The hosted service cannot sign, substitute builder evidence, deploy unsigned
   work, remotely roll back or issue emergency remote commands.

### Non-goals and limits

- A compromised or withheld service can still withhold or delay updates and see
  metadata (including target names, closure digests, timing and read-only
  status). Expiry and release ordering limit this; they do not prevent it.
- A signature over a closure digest does not prove the build is trustworthy.
  The customer must choose a trusted builder and review its signed statement.
- No threshold/multi-signature policy, P-256/phone hardware key or phone wallet
  in version 1. The wire format is extensible for them; v1 accepts Ed25519 only
  and exactly one signature entry.
- No hosted signing, hosted key escrow or hosted recovery path. Losing all
  customer keys requires physical re-provisioning.
- No managed mode (service holding deployment authority) in this milestone; if
  offered later it is an explicit opt-in with permanent UI disclosure.
- **DEC-3 remains open:** who operates the trusted builder for customers without
  their own builder. This specification fixes the trusted-builder statement
  contract and verification boundary, not the builder's operator, isolation or
  quota model.

## Design decisions (accepted 2026-12-31)

- **Mode:** explicit opt-in via `authority.kind = "customer_held"` *(proposed
  `AuthorityKind::CustomerHeld` variant; serialized `customer_held`)*. The
  existing `[authority]` block keeps scheduling/delivery coordinator identity in
  `coordinator_node_id`. Existing modes are untouched.
- **Two signatures:** coordinator-signed `GitOpsPermit` schedules; customer
  `ReleaseAuthorization` authorizes targets, closures, digests and actions.
- **One document per release:** a customer signs one authorization with one
  entry per target; a target reads only its own entry.
- **Release order:** `release` is a customer-controlled positive counter
  persisted per target; lower is rejected, equal is accepted only for the same
  target binding (retry/catch-up), and a downgrade to an older closure is a new
  higher release number.
- **Validity:** default 30 days, chosen in days by the signer, capped by local
  policy `max_validity_days` (default 30); expiry is enforced at acceptance and
  again before activation; validity must cover the expected offline window.
- **Signatures:** canonical document has an explicit algorithm id per signature
  entry; v1 accepts `ed25519` only and exactly one authorized signature entry;
  unknown algorithms, unknown fields and version-1 multi-entry documents fail
  closed. Future P-256/phone hardware keys and multi-signature/threshold
  policies are additive later.
- **Local rollback:** enabled by default in customer-held mode on a `Degraded`
  health verdict; no new signature, no coordinator. The single setting is
  `[gitops.pull].local_rollback` (default true in customer-held mode; ADR-098
  supersedes the earlier proposed `authority.local_rollback` field). A
  non-customer-held target follows the same setting; existing pull targets keep
  the M2.4 default (derived from `nod.deviceProfile.enable`, false otherwise).
- **Coordinator contact loss:** not an unhealthy verdict by default; offline
  devices keep running. Optional local service/health checks stay separate.
- **Closed remote paths:** ADR-091 section 4 enforced fail-closed before policy;
  policy may narrow, never widen. Unknown/future paths refused.
- **Signing software:** first surface is a local CLI/reference signer plus a
  small desktop-oriented local application; phone wallet deferred. The signer
  verifies a builder-signed statement, displays only its content, and signs
  exactly its targets/digests.
- **Keys:** two customer keys at setup (primary + offline backup); public keys
  only in target configuration; rotation/recovery via a normal authorization
  signed by a current primary or backup key; no hosted recovery.
- **Trusted builder:** builder signs summary, targets and digests; hosted
  service cannot substitute the statement; signer obtains digests from a
  trusted builder. Operator location is DEC-3.
- **Managed mode:** may be offered later only as explicit opt-in with permanent
  UI disclosure; not part of this milestone.

## Configuration and strict validation

### Node configuration (`node.toml`)

Existing `[authority]` fields (`kind`, `coordinator_node_id`, `tenant`) remain.
New fields are proposed and are only meaningful with
`kind = "customer_held"`:

```toml
[authority]
kind = "customer_held"
coordinator_node_id = "<64 lowercase hex>" # scheduler + delivery peer
authorization_keys = [                      # 2..=16 distinct Ed25519 public keys
  "<primary public key 64 hex>",
  "<backup public key 64 hex>",
]
max_validity_days = 30                      # 1..=365, default 30

# Existing pull executor activation remains required:
[gitops.pull]
enabled = true
actions = ["switch"]                        # non-empty subset of switch,test,boot only
local_rollback = true                       # default true in customer-held mode (ADR-098)
```

Field contract:

| Field | Type | Default | Rule |
|---|---|---|---|
| `authority.kind` | enum (`platform`, `coordinator`, `local_gitops`, new `customer_held`) | required | `customer_held` is off unless selected; other kinds reject customer-held fields |
| `authority.coordinator_node_id` | 64 lowercase hex Ed25519 public key | required in `customer_held` | scheduling/delivery peer only; MUST be valid NodeId hex and MUST NOT be an authorization key, trust anchor, configured peer node id, local node identity or enrollment trust anchor |
| `authority.authorization_keys` | list of 64 lowercase hex public keys | none/empty outside mode | non-empty and **2..=16** distinct keys in mode; each valid Ed25519 public key; separate namespace from node identity keys; MUST NOT overlap local node id, coordinator, trust anchors, configured peers or enrollment anchors |
| `authority.max_validity_days` | integer | 30 | 1..=365; local policy cap; a document with `expires_at - issued_at` exceeding this is rejected |
| `gitops.pull.enabled` | boolean | false | MUST be true in customer-held mode |
| `gitops.pull.actions` | list | `["switch"]` | MUST be a non-empty unique subset of `switch`, `test`, `boot`; `rollback` is rejected in customer-held mode |
| `gitops.pull.local_rollback` | boolean | true in customer-held mode (otherwise derived from `nod.deviceProfile.enable`; false for existing pull targets) | local rollback on failing `Degraded` health verdict; single setting owned by ADR-098, supersedes `authority.local_rollback` |

Strict cross-field validation fails (typed `NodError::Config`) when:

1. `kind = "customer_held"` without a valid `coordinator_node_id`, without
   non-empty `authorization_keys` in `2..=16`, with duplicate keys, or with
   `max_validity_days` outside `1..=365`.
2. `coordinator_node_id` equals any authorization key, local node identity,
   `trust.trust_anchors`, any `[peers.*].node_id`, `enrollment.trust_anchor`, or
   `coordinator.trust_anchor`; if `enrollment.coordinator_node_id` is set in
   customer-held mode it MUST equal `authority.coordinator_node_id` and is
   treated as the delivery peer pin, not a trust anchor (and the coordinator
   MUST NOT also appear in any anchor/peer list above).
3. Any authorization key overlaps the local node identity, coordinator,
   trust anchors, configured peer node ids or enrollment pins, or appears in
   `trust.trust_anchors` after a signed trust update (updates introducing such
   overlap are refused).
4. `gitops` declares a local coordinator scope (`targets`, `all`, `tag` or
   `role`) or `gitops.pull.enabled` is false; `integrations.reconcile = true`;
   the node is a builder (`build.execute`, `build.pull_mode` or builder role) or
   enables remote store serving (`store.serve` / `[store.serve].enabled`).
   These would expose a remote path outside ADR-091 section 4 or act on a
   repository outside the authorization check.
5. `customer_held` fields (`authorization_keys` non-empty, `max_validity_days`
   explicitly set) are present with another `authority.kind`.
6. Required pull-executor preconditions from ADR-079 are missing: node identity,
   `[transport.iroh] enabled = true`, `desired.gitops`, `store.pull`,
   `exec.health`, `exec.status`, and `exec.activate`; `exec.rollback` is also
   required when `gitops.pull.local_rollback = true` (local capability
   invocation, not a remote grant).
7. Unknown fields anywhere under `[authority]`, `[gitops.pull]` or protocol
   documents are rejected by strict parsing.

### Delivery peer boundary

In customer-held mode `authority.coordinator_node_id` is accepted as a
**delivery/scheduling peer** for handshake and the closed message set without
being stored in `TrustState.anchors` or treated as a trust anchor
*(proposed delivery-peer acceptance path; today peer handshake acceptance uses
`IdentityState::trust.accepts_node` and configured peers/coordinator/enrollment
pins feed `NodeConfig::peer_trust_anchors`)*. The delivery peer is still subject
to revocation/identity lifecycle, tenant/trust-domain binding, transport
authentication and the closed list; it receives no trust-anchor privileges
(no policy/trust/revocation signing, no authorization signing). A peer that
would be accepted only because of the delivery peer is refused for every path
outside the closed list before policy evaluation.

### NixOS module options

Expose the same strict options under `modules/nixos/default.nix` *(proposed
option extension; names follow existing camelCase module style)*:

| Module option | Type/default | Maps to |
|---|---|---|
| `nod.node.authority.kind` | enum adds `"customer_held"` | `authority.kind` |
| `nod.node.authority.authorizationKeys` | list of node-id-hex strings, default `[]` | `authority.authorization_keys` |
| `nod.node.authority.maxValidityDays` | int 1..=365, default 30 | `authority.max_validity_days` |
| `nod.node.gitops.pull.localRollback` | bool or null; explicit value maps to `gitops.pull.local_rollback`; module derives default true in customer-held mode and from `config.nod.deviceProfile.enable` otherwise (ADR-098) | `gitops.pull.local_rollback` |
| `nod.node.gitops.pull.actions` | existing enum list; module assertion rejects `rollback` when kind is `customer_held` | `gitops.pull.actions` |

Module evaluation MUST assert the same preconditions as the Rust validator
(non-empty/at least-two keys in customer-held mode, no rollback action, required
`store.pull`/`exec.health`/`exec.status`/`exec.activate`/`exec.rollback`,
`gitops.pull.enabled = true`, no coordinator scope, no integrations
reconciliation, no builder/remote-serving configuration, no overlap with trust
anchors/peers/coordinator). The generated TOML MUST omit customer-held fields
when another kind is selected and MUST omit `null` values as today.

Existing setups with other `authority.kind` values, or no `[authority]`, are
byte-for-byte behaviour-compatible: no protocol feature is required, no new
state is written, and no validation is added beyond the existing contract.

## Protocol and wire contracts

### Optional protocol feature

Add optional `nod-node/1` feature **`release-authorization-v1`** *(proposed
name)* alongside existing optional `store-path-v1`, `gitops-permit-v2` and
`build-graph-v2`; `capabilities-v1` remains required. Peers without the feature
remain handshake-compatible for existing non-customer-held traffic but MUST NOT
send or receive customer-held authorization documents.

- `GitOpsPermit` gains optional field `release_authorization:
  Option<ReleaseAuthorization>` *(proposed field)*. When absent the field is
  omitted from canonical JSON so existing `gitops-permit-v2` permits keep their
  exact signing bytes and old peers continue to parse them. When present, the
  permit is a feature-gated extension: the sender MUST check the negotiated
  session contains `release-authorization-v1` and refuse before sending with
  `capability.version_mismatch`. A server receiving it on an unnegotiated
  session returns `capability.version_mismatch` and closes the stream with no
  state change or side effect.
- The coordinator's permit signature covers all permit fields except
  `signature`, including `release_authorization` when present. The customer
  authorization signature covers the authorization document separately.
- A customer-held target MUST reject a permit lacking the negotiated feature
  or lacking `release_authorization` before queueing or side effects. An old
  coordinator offering only `gitops-permit-v2` cannot authorize a
  customer-held target; it receives a rejected `GitOpsPermitAck` or a protocol
  feature error before any state change.
- Schema snapshots (proposed additions; update with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`):
  `docs/reference/schemas/protocol/release_authorization.schema.json`,
  updated `gitops_permit.schema.json`, and
  `docs/reference/schemas/protocol/builder_release_statement.schema.json` for
  the builder statement contract. Catalog input/output snapshots for the new
  operations in [CLI, catalog and MCP](#cli-catalog-and-mcp) are added in the
  same change.

### `ReleaseAuthorization` version 1

Strict canonical JSON, `deny_unknown_fields` on the document and every nested
object:

```json
{
  "schema_version": 1,
  "authorization_id": "<1..=256 trimmed control-free text>",
  "nonce": "<64 lowercase hex>",
  "release": 1,
  "revision": "<1..=256 trimmed control-free text>",
  "tenant": null,
  "trust_domain": null,
  "entries": [
    {
      "target_host": "web-01",
      "closure": "/nix/store/<valid store path>",
      "closure_digest": "<64 lowercase hex BLAKE3>"
    }
  ],
  "actions": ["switch"],
  "issued_at": "2026-12-31T00:00:00Z",
  "expires_at": "2027-01-30T00:00:00Z",
  "signatures": [
    {
      "signer": "<64 lowercase hex Ed25519 public key>",
      "algorithm": "ed25519",
      "signature": "<128 lowercase hex>"
    }
  ]
}
```

| Field | Rule |
|---|---|
| `schema_version` | MUST be `1`; any other version fails closed (`authorization.unsupported_version`) |
| `authorization_id` | non-empty trimmed text, 1..=256 bytes, no control characters; unique id for logs/status/audit, no security decision depends on it alone |
| `nonce` | 32-byte `Nonce` as 64 lowercase hex; fresh random per signing event; document identity/replay diagnostics, not a single-use gate that would break retries |
| `release` | `u64 > 0`; customer-controlled release counter; strict ordering rules in [Target verification](#target-verification-and-release-rules) |
| `revision` | 1..=256 trimmed control-free text; informational source revision, matches builder statement |
| `tenant`, `trust_domain` | optional strings (or absent/null) matching existing permit binding rules; when local identity binding is configured they MUST equal it; when local binding is unset they MUST be absent/null |
| `entries` | 1..=4096 entries; each unique `target_host` (duplicate host rejected); `target_host` 1..=256 trimmed control-free text; `closure` a valid Nix store path; `closure_digest` 64 lowercase hex BLAKE3 closure digest |
| `actions` | non-empty unique subset of `switch`, `test`, `boot`; `rollback` is invalid here; sender SHOULD emit sorted order, target treats as a set |
| `issued_at`, `expires_at` | RFC 3339 timestamps (`Timestamp`); `expires_at > issued_at`; validity duration MUST be <= local `max_validity_days * 86400` seconds; `expires_at` MUST be in the future at verification (`now < expires_at`, strict); `issued_at` MUST NOT be more than 60 s in the future (`MAX_CLOCK_SKEW_SECS`) |
| `signatures` | non-empty list; in v1 MUST contain exactly one entry, with `signer` a valid Ed25519 public key 64 lowercase hex, `algorithm = "ed25519"`, `signature` 128 lowercase hex; signer MUST be in configured `authorization_keys` |
| unknown fields | MUST be rejected at every level; fail closed, no forward-compatible ignoring |

All fields are part of the canonical document: unset optional bindings
(`tenant`, `trust_domain`) are encoded as JSON `null`, and an omitted optional
field deserializes to `null` and is signed as `null` so signer and target
derive identical bytes.

**Canonical encoding and domain separation:** signing bytes are the existing
canonical JSON profile (UTF-8, sorted object keys, no insignificant whitespace,
integer numbers only, strict duplicate/limit checks) with the top-level
`signatures` field removed, prefixed by the ASCII domain separator
`nod.release-authorization.v1\0` (bytes `6e 6f 64 2e ...` including NUL). The
authorization digest used in state/status/audit is BLAKE3-256 of those same
domain-separated bytes, encoded 64 lowercase hex; it is stable across signature
re-issuance and excludes signatures. The signature entry signs those bytes
with Ed25519 over the 32-byte public key `signer`. Domain separation MUST be
applied before hashing/signing and is distinct from permit signing bytes
(`canonical_json_without_fields(permit, ["signature"])`, no prefix) and from
the builder-statement domain below.

**Algorithm and multi-signature policy:** v1 accepts only algorithm id
`"ed25519"`; any other algorithm id is rejected
(`authorization.unsupported_algorithm`), even if a signature is present. A
document with more than one signature entry, or zero entries, is rejected
(`authorization.signature_count`) in v1. The `signatures` list is part of the
version-1 schema so multi-signature/threshold verification can later be added
under a new capability/feature without changing the wire shape; old targets
fail closed rather than ignoring extra entries. Unknown fields fail closed.
Future algorithms are additive only after validation and MUST use explicit
algorithm ids (for example a P-256 id), not reuse `ed25519`.

### Trusted-builder release statement (contract; operator is DEC-3)

The signer MUST NOT display a summary taken from the hosted service. It
verifies a statement signed by a builder key the customer pins locally, then
displays only fields from that verified statement. The statement is a local
document exchanged by the customer signer and trusted builder (not a new
operator-controlled wire message in this specification):

```json
{
  "schema_version": 1,
  "statement_id": "<1..=256 trimmed text>",
  "builder": {
    "node_id": "<64 lowercase hex Ed25519 public key>",
    "label": "<optional 1..=256 text>"
  },
  "issued_at": "2026-12-31T00:00:00Z",
  "tenant": null,
  "trust_domain": null,
  "revision": "<1..=256 text>",
  "summary": "<1..=4096 text: what changes in plain language>",
  "prepared_by": "<1..=256 text>",
  "actions": ["switch"],
  "targets": [
    {
      "target_host": "web-01",
      "closure": "/nix/store/<valid store path>",
      "closure_digest": "<64 lowercase hex BLAKE3>"
    }
  ],
  "checks": [
    {"name": "<1..=128 text>", "status": "passed|failed|skipped|unknown", "detail": "<0..=512 text>"}
  ],
  "undo": {"available": true, "description": "<0..=512 text>"},
  "signatures": [
    {"signer": "<builder key 64 hex>", "algorithm": "ed25519", "signature": "<128 hex>"}
  ]
}
```

- Fields/limits: same bounded/trimmed/control-free rules, unique `targets`.
  `checks` bounded to 64 entries; `undo` required so the signer can tell the
  customer whether and how the release can be undone. `summary` is signed
  builder content, not a hosted-service field.
- Canonical signing bytes: same canonical JSON profile excluding `signatures`,
  prefixed `nod.builder-release-statement.v1\0`; statement digest BLAKE3 of
  those bytes. `signatures` v1 has exactly one entry with algorithm `ed25519`
  whose `signer` equals `builder.node_id` and verifies with a builder key pinned
  in the signer's local trust configuration. Unknown fields, unknown algorithm,
  wrong signer, tampered summary/target/digest/action/check/undo, unsupported
  version or invalid signature fail closed; no signing proceeds.
- The hosted service MAY relay or store the statement bytes but MUST NOT
  generate, modify or substitute the summary/targets/digests signed by the
  builder; the signer verifies the signature against its pinned builder key
  and ignores any unsigned hosted-service display fields.
- The signer constructs `ReleaseAuthorization` entries and actions from the
  verified statement (plus customer-selected `release`, `issued_at`,
  `expires_at`, `authorization_id`, `nonce`) and shows all target count/names,
  summary, checks, preparer and undo state before confirmation. It MUST refuse
  to sign if the statement does not verify or contains no valid target matching
  the intended release.
- The builder operator, isolation and quota model for customers without their
  own builder are **open in DEC-3**; no default operator is claimed here. The
  contract above is the same whether the builder is customer-run or operated by
  another trusted party.

## Target verification and release rules

### Permit verification order (customer-held mode)

All existing ADR-079 checks remain; the customer-held mode inserts authorization
checks and refuses rollback permits. A target MUST verify in this order before
any queue persist, event or activation, failing with the listed stable code:

1. **Feature/closed gate:** session negotiated `release-authorization-v1` and
   the message/capability is on the closed allow-list for customer-held mode;
   otherwise fail `capability.version_mismatch` (feature) or
   `authorization.remote_path_closed` (closed path) before policy/side effects.
2. **Pull runtime configured:** existing `gitops.pull_not_configured`.
3. **Rollback refused:** `permit.action == rollback` fails
   `authorization.rollback_refused`, regardless of local `gitops.pull.actions`
   and regardless of any authorization.
4. **Authorization present:** missing `release_authorization` fails
   `authorization.missing`.
5. **Permit structure/signature/time:** existing `gitops.permit_invalid`,
   `gitops.permit_signature`, `gitops.permit_expired` (including 60 s clock
   skew) and local action check `gitops.permit_action_not_allowed`.
6. **Authorization structure and signature:** schema/version/unknown fields and
   bounds (`authorization.invalid`/`authorization.unsupported_version`),
   signature count/algorithm (`authorization.signature_count`/
   `authorization.unsupported_algorithm`), cryptographic signature and signer
   membership in current `authorization_keys`
   (`authorization.signature_invalid`/`authorization.signer_unauthorized`).
7. **Authorization binding and time:** tenant/trust-domain matches local
   binding (`authorization.binding_mismatch`); validity bounds
   (`authorization.invalid`/`authorization.validity_exceeded`); not future
   beyond 60 s (`authorization.not_yet_valid`); not expired, strictly
   `now < expires_at` (`authorization.expired`).
8. **Per-target entry and action:** exactly one entry for local target host
   (`authorization.target_mismatch`), closure equals permit `expected_closure`
   (`authorization.closure_mismatch`), digest equals permit
   `expected_closure_digest` (`authorization.digest_mismatch`), permit action
   is in authorization `actions` (`authorization.action_not_allowed`).
9. **Existing permit identity/binding/authority:** tenant/trust-domain binding
   (`gitops.permit_binding`), authenticated peer equals permit signer and
   signer is the configured scheduling coordinator/delivery peer
   (`gitops.permit_signer`), target host (`gitops.permit_target_mismatch`),
   duplicate permit id (`gitops.permit_duplicate`), epoch/sequence
   (`gitops.permit_stale_epoch`/`gitops.permit_stale_sequence`), nonce replay
   (`policy.replay`).
10. **Release order:** `release >= highest accepted` and equal-release binding
    rule below; failures `authorization.release_downgrade` or
    `authorization.release_conflict`.
11. **Persistence before side effects:** persist authorization acceptance state
    (highest release and binding) first, then persist the queued permit and
    return `GitOpsPermitAck::accepted` with echoed epoch/sequence. Rejections
    never enter the private queue and emit rejection event/audit.

The worker repeats authorization verification before activation (feature,
signature, signer membership, binding, entry/host/closure/digest/action,
expiry, release order and permit checks) under the private pull runtime lock;
`exec.status`/health read-only paths remain allowed. If authorization expires
or is no longer valid while queued, the worker fails at stage `authorization`
with the code and does not activate.

### Release ordering, replay and downgrade

- Initial persisted highest release for a target is `0`. `release` MUST be
  `>= 1`.
- Higher release: accepted; persist it and its binding before activation.
- Equal release: accepted only when the local target entry matches the persisted
  binding for that release (`target_host`, `closure`, `closure_digest`,
  `actions`, plus tenant/trust-domain binding). This permits retries, duplicate
  permits/new permits for the same release and late catch-up.
- Equal release with a different closure/digest/actions/target binding fails
  `authorization.release_conflict`; it MUST NOT replace the binding or activate.
- Lower release: fails `authorization.release_downgrade` before any side
  effect; replaying an old authorization or old permit cannot restore an older
  closure.
- A deliberate downgrade is authorized by a **new higher release number**
  pointing to an older closure. The target compares release numbers, not
  closure age.
- Re-signing the same release with a new `authorization_id`/nonce/expiry but the
  same binding is allowed while valid; newer expiry replaces acceptance
  metadata only after signature/time verification.
- Replaying the identical valid authorization for the current release is
  idempotent; it does not lower state or force a second activation when the
  current closure already equals the target (worker skip rule).
- Once a higher release is accepted, it remains the floor even if activation
  fails or local rollback restores an older generation. Recovering to an older
  closure later requires a new higher release.
- Acceptance state and permit queue are private and durable; corrupt or
  unsupported state fails closed (`authorization.state_invalid`/
  `gitops.pull_state_invalid`) without activation.

### Expiry and issuance semantics

- The signer chooses a validity in whole days; default **30 days**. The
  reference signer/CLI emits `expires_at = issued_at + days`, with default 30
  and a warning/requirement when the chosen validity does not cover the
  target's expected offline window.
- Local policy `max_validity_days` caps the duration (default 30, range 1..=365).
  Policy may require a shorter validity by configuring a lower cap; signers may
  always sign for fewer days. A document exceeding the cap is rejected
  (`authorization.validity_exceeded`). A signed policy layer may tighten policy
  (for example deny actions or require a lower cap where policy supports it)
  but MUST NOT raise the cap above local configuration; if a future policy
  schema expresses validity bounds it is a versioned addition and cannot widen
  local limits.
- `issued_at` in the future by up to 60 s is tolerated for clock skew; beyond
  that reject `authorization.not_yet_valid`. `expires_at` is strict: `now >=
  expires_at` rejects `authorization.expired` at acceptance and again in the
  worker before activation.
- The target does not extend or renew authorizations. A target offline longer
  than validity cannot catch up and needs a newly signed authorization with a
  valid release/order (equal same-binding reissue or higher release).
- Clock skew follows existing `MAX_CLOCK_SKEW_SECS` (60 s); no coordinator
  contact is required to evaluate expiry.

## State, persistence and backup

### Authorization state file *(proposed)*

New private file `<state-dir>/private/release-authorizations.json` with schema
version `1` (`RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION = 1`, proposed),
mode `0600` in `0700` private dir:

```json
{
  "schema_version": 1,
  "target_host": "web-01",
  "highest_release": 5,
  "highest_release_binding": {
    "target_host": "web-01",
    "closure": "/nix/store/<valid store path>",
    "closure_digest": "<64 lowercase hex BLAKE3>",
    "actions": ["switch"],
    "tenant": null,
    "trust_domain": null
  },
  "last_authorization": {
    "authorization_id": "...",
    "authorization_digest": "<64 lowercase hex>",
    "release": 5,
    "revision": "...",
    "signer": "<64 hex public key>",
    "algorithm": "ed25519",
    "issued_at": "...",
    "expires_at": "...",
    "accepted_at": "..."
  },
  "local_rollbacks": [
    {
      "permit_id": "...",
      "release": 5,
      "status": "succeeded|failed|skipped",
      "previous_closure": "/nix/store/...",
      "detail": null,
      "finished_at": "..."
    }
  ],
  "updated_at": "..."
}
```

- `highest_release_binding` is required when `highest_release > 0`; validation
  rejects non-monotonic/incoherent fields, duplicate target entries, wrong
  schema version, missing/corrupt required fields, or target-host mismatch with
  `authorization.state_invalid`.
- `local_rollbacks` is bounded (for example 64 recent records; proposed) and
  contains no secrets; it is informational/audit, not authority for activation.
- Persistence MUST be atomic and crash-safe: write to a unique temp file in the
  private dir, `fsync` file, rename over the target, `fsync` directory; mode
  `0600`. Before replacement, keep the previous valid document as
  `release-authorizations.json.bak` (also `0600`/atomic). The primary file is
  authoritative: a corrupt/missing primary fails closed
  `authorization.state_invalid`; the backup is never used to silently lower
  `highest_release` or authorize activation. Operator recovery from backup is
  an explicit local-root action and can only be safe if the restored
  `highest_release` is not lower than a previously accepted release.
- Acceptance transaction order under the pull runtime lock and a state lock:
  1. verify everything;
  2. write authorization state (advancing highest release/binding) atomically;
  3. write `pull-permits.json` queue atomically;
  4. emit acceptance event/audit/ack.
  If the process crashes after step 2 and before step 3, no permit is queued and
  no activation occurs; the coordinator can resend the same release/permit (or
  a new permit) and equal-release rules accept it. It must never persist the
  permit queue before the authorization state, so a crash cannot leave a permit
  eligible to execute without a persisted release floor.
- A crash between acceptance and activation or during activation resumes using
  the existing durable activation record/lock and idempotent replay (ADR-085/087):
  the worker re-verifies the authorization and permit, and either completes or
  reports failure without mixing generations. Local rollback state (below) is
  recorded after the rollback attempt; crash during local rollback follows the
  same durable activation/replay rules and must not activate a different
  closure.

### Pull permit state migration

`PullPermitState` remains schema version `2` for non-customer-held nodes
(`crates/nod-domain/src/permit.rs`). Proposed extension for customer-held mode:
add optional `release_authorization` to `GitOpsPermit` and optional
`local_rollback` to `PullPermitExecutionRecord`; bump
`PULL_PERMIT_STATE_SCHEMA_VERSION` to `3` for persisted state written by the
extended format. To preserve existing self-hosted behaviour:

- The new binary accepts v2 state when customer-held mode is disabled, treats
  missing optional fields as absent, and writes v3 on the next save.
- In customer-held mode, a v2 state with pending permits is refused fail-closed
  (`gitops.pull_state_invalid`/`authorization.state_invalid`) so legacy
  un-authorized permits can never execute; an empty v2 queue may be upgraded to
  v3. Operators must drain/clear old pending permits before enabling the mode.
- Older binaries reject v3/unknown fields fail-closed; no compatibility shim
  silently accepts an authorization-bearing permit without verification.

## Local rollback contract

In customer-held mode, local rollback is a target-local decision after
activation:

- **Trigger:** only a post-activation `HealthVerdict::Degraded` (the existing
  `HealthVerdict::is_failure()` predicate). `DegradedPreExisting`, `Unverified`,
  `PendingReboot` and `Healthy` do not trigger rollback. A health probe error
  is recorded as a failed health observation, not invented as a verdict.
- **Scope:** activation actions `switch`, `boot` and `test` that reached the
  activation step. Pre-activation failures (`policy`, `pull`, `authorization`,
  `activation` command failure) never trigger local rollback.
- **Captured previous state:** before invoking activation, the target persists
  in private state the pre-activation closure/generation to restore (for
  `switch`/`boot` the generation/profile active before this activation; for
  `test`, the active closure/profile, since `test` does not persistently switch
  generations). This capture is local and does not require a signature or
  coordinator.
- **Action:** when `gitops.pull.local_rollback = true` (default true in
  customer-held mode; ADR-098), invoke the local rollback/restore capability
  without a remote permit, authorization document or coordinator connection;
  restore the captured pre-activation
  closure/generation under the existing deployment lock/durable activation
  flow. No new customer signature is required because that closure was already
  installed/authorized. For `test`, restore/re-apply the previously active
  closure without moving the profile generation to an unrelated previous
  generation.
- **Coordinator independence:** no coordinator contact, status poll, permit,
  signature, policy update or network reachability is required. Loss of
  coordinator contact after activation is not an unhealthy verdict by default
  and MUST NOT trigger rollback by itself; optional local service/health checks
  remain separate.
- **Recording:** record result status `failed` at stage `health` with the
  `Degraded` verdict and a structured local-rollback outcome (attempted,
  succeeded/failed/skipped, previous closure, detail); emit audit
  `rollback` and status/event detail; persist a bounded record in
  `release-authorizations.json` and result history. A successful local rollback
  records that the target is back on the previous closure; it does not lower
  `highest_release` (see release floor).
- **Failure:** if rollback fails, record the failure and stop; do not loop,
  retry indefinitely or fall back to a remote rollback permit (which is refused
  in this mode). If `gitops.pull.local_rollback = false`, record the `Degraded`
  failure and do not attempt rollback; there is still no remote rollback
  permission.
- **Non-customer-held modes:** unchanged in M1.2 — coordinator-signed rollback
  permits and existing behaviour remain; revisiting that default is out of
  scope.

## Closed remote paths (ADR-091 section 4)

In customer-held mode the node protocol server enforces this closed list before
policy evaluation; policy can deny/narrow allowed paths but cannot widen them.
A disallowed known message/capability fails with
`authorization.remote_path_closed` (or the existing feature error where
applicable) and no side effect; unknown/future messages fail closed with the
protocol error/`authorization.remote_path_closed` and close the stream.

| Path | Behaviour in customer-held mode | Stable outcome |
|---|---|---|
| `GitOpsPermit` `switch`/`test`/`boot` | requires negotiated `release-authorization-v1`, valid permit (ADR-079 checks), valid customer `ReleaseAuthorization`, target entry/action, current key set, release order and expiry; worker rechecks | accepted/queued or rejected with `authorization.*`/existing `gitops.permit_*`; no side effect on rejection |
| `GitOpsPermit` `rollback` | refused always, even if local actions list includes it and even with a valid-looking authorization | `authorization.rollback_refused` |
| `OperationRequest` capabilities `exec.status`, `exec.health`, `exec.probe`, `exec.generations`, `exec.events` | allowed as read-only requests, still subject to existing remote policy, approval if policy requires, identity/revocation checks and explicit policy grants; policy can deny | existing `policy.*`/auth/capability errors; no deployment side effects |
| All other capabilities (`exec.activate`, `exec.rollback`, `exec.command`, `provider.run`, `git.sync`, `source.import`, `exec.build`, `store.pull`, `store.serve`, `exec.store`, `exec.logs`, `coordinate.*`, `cache.*`, `build.*`, any unknown/future capability) | refused remotely before policy evaluation; local pull worker invoking these locally is unaffected | `authorization.remote_path_closed` |
| `PolicyUpdate` | allowed only when signed by a key in current `authorization_keys` (existing version/tenant/domain/expiry/nonce/freshness checks retained); not accepted from trust anchors or delivery peer unless also an authorized key (overlap rejected) | `authorization.signer_unauthorized`/existing policy errors; accepted audited as `policy` |
| `TrustUpdate` (trust anchors) | allowed only when signed by an authorization key; resulting anchors MUST NOT include coordinator or authorization keys; existing monotonic version/binding/nonce checks retained | `authorization.signer_unauthorized`/existing auth errors; audited `identity` |
| `KeyRevocation` (revocation list) | allowed only when issuer is an authorization key; existing signature/version/binding/expiry checks retained (replaces the trust-anchor issuer check for this mode) | `authorization.signer_unauthorized`/existing identity errors; audited `identity` |
| `DesiredStateUpdate` | may be verified and recorded in authority state (existing signer/lifecycle/binding checks; delivery/scheduling coordinator authority) but MUST NOT trigger activation, rollback, mode change or key change | recorded/acknowledged or existing authority errors; never activation |
| `LeaseRenew`, `LeaseRevoke` | may be verified and recorded in authority state; MUST NOT cause activation | recorded/acknowledged or existing authority errors |
| `BuildLease`, `BuildClaim`, `BuildProgress`, `BuildCancel`, `BuildStepResult`, `BuildStepResultAck`, all build messages | refused; such a device is not a builder; validation rejects builder configuration | `authorization.remote_path_closed` |
| `ConfigUpdate`, `KeyRotation`, enrollment messages, `Heartbeat`, `Presence`, `CapabilitiesGet`, `CapabilitiesUpdate`, `AuditForward` inbound, event subscriptions/unknown messages, `Store*`/store-path serving messages (`StoreClosurePageRequest`, `StorePathManifestRequest`, `StorePathChunkRequest`, chunk/manifest/page responses) | refused inbound/fail closed; no remote path outside the table (outbound local pull/audit operations are unaffected unless configured) | `authorization.remote_path_closed` or protocol error; stream closed before side effects |
| Any unknown/future message or capability | refused fail-closed, never ignored | `authorization.remote_path_closed`/protocol error |

The delivery/scheduling coordinator peer is accepted for handshake and the
table's permitted rows only; it is not a trust anchor. Policy may narrow the
five read-only capabilities (or require approvals per existing policy rules);
it cannot add a capability, signer or message outside this table. Signatures
and audit/status for the read-only paths follow existing remote security rules;
authorization acceptance/execution/rollback are audited as below. For
compatibility, old peers without the negotiated feature are refused for permits
before any queue or activation side effect; existing non-customer-held nodes
retain their current behaviour.

Existing `PolicyUpdate`, `TrustUpdate` and `RevocationList` documents keep
their current canonical fields, signing bytes and Ed25519 signature encoding;
their existing `signer`/`issuer` 64-hex value is checked against the current
`authorization_keys` set instead of trust anchors in customer-held mode (the
key remains a distinct authorization-key namespace in configuration). Future
signature algorithms for these documents require a versioned message/feature;
v1 customer-held mode uses Ed25519 only.

## Error codes, audit and observability

### Typed error codes

Add a typed authorization error enum mapped to a new
`NodError::Authorization { code, detail }` variant *(proposed; mapped in the
catalog contract to `ErrorKind::Refused`/protocol `policy`, exit code 3)*.
Existing codes remain unchanged and are reused where listed. All details are
bounded, sanitized and contain no secret/key material.

| Code | Condition |
|---|---|
| `authorization.missing` | customer-held permit has no `release_authorization` |
| `authorization.invalid` | malformed/structurally invalid authorization (bounds, duplicate target, invalid store path/digest/action, missing fields, unknown fields) |
| `authorization.unsupported_version` | `schema_version != 1` |
| `authorization.unsupported_algorithm` | signature algorithm not `"ed25519"` in v1 |
| `authorization.signature_count` | v1 document does not have exactly one signature entry |
| `authorization.signature_invalid` | Ed25519 signature verification fails |
| `authorization.signer_unauthorized` | signer key is not in current configured `authorization_keys` (or policy/trust/revocation update signer is not an authorization key) |
| `authorization.binding_mismatch` | authorization tenant/trust-domain does not match local binding |
| `authorization.target_mismatch` | no (or duplicate/ambiguous) target entry for local host |
| `authorization.closure_mismatch` | authorization entry closure differs from permit expected closure |
| `authorization.digest_mismatch` | authorization entry closure digest differs from permit expected digest |
| `authorization.action_not_allowed` | permit action not in authorization `actions` |
| `authorization.expired` | `now >= expires_at` at acceptance or worker recheck |
| `authorization.not_yet_valid` | `issued_at` more than 60 s in the future |
| `authorization.validity_exceeded` | validity duration exceeds configured `max_validity_days` or is not positive |
| `authorization.release_downgrade` | `release` lower than persisted highest accepted release |
| `authorization.release_conflict` | equal release with different target binding (host/closure/digest/actions/binding) |
| `authorization.rollback_refused` | rollback permit in customer-held mode (or rollback action requested) |
| `authorization.remote_path_closed` | capability/message outside ADR-091 section 4 closed list |
| `authorization.state_invalid` | corrupt/unsupported/incoherent authorization state, or invalid v2 customer-held transition |
| `authorization.local_rollback_failed` | local rollback after `Degraded` failed (also recorded in state/audit; no remote fallback) |

Reused existing codes include `capability.version_mismatch` (feature not
negotiated), `gitops.pull_not_configured`, `gitops.permit_invalid`,
`gitops.permit_signature`, `gitops.permit_expired`, `gitops.permit_binding`,
`gitops.permit_signer`, `gitops.permit_target_mismatch`,
`gitops.permit_action_not_allowed`, `gitops.permit_duplicate`,
`gitops.permit_stale_epoch`, `gitops.permit_stale_sequence`,
`gitops.pull_state_invalid`, `gitops.pull_closure_unavailable`,
`gitops.pull_health_failed`, `policy.denied`, `policy.replay`,
`policy.approval_*`, `store.*`, `trust.*`, `authority.*`, and `auth.*`
(existing token/credential errors; not the new authorization namespace).

Configuration errors use `NodError::Config` with messages naming the field and
rule (no new wire code needed); schema snapshot tests assert code stability for
new codes.

### Audit, events and metrics

- Audit: accepted authorization (id/digest/release/signer public key, no
  private data), rejected authorization with code, local rollback
  (`AuditOperation::rollback()`), policy/trust/revocation updates
  (`policy`/`identity`), permit execution (`deploy`/`rollback`) and key/config
  mode changes. Add an open audit operation id `authorization` *(proposed
  `AuditOperation::authorization()`)* for acceptance/rejection summaries; no
  private key/signature material is logged beyond public key ids/signature
  metadata as existing audit permits. Existing `gitops_permit_*` events remain;
  add proposed `release_authorization_accepted`/`release_authorization_rejected`
  and `release_authorization_local_rollback` events with bounded fields.
- Metrics/status may expose counters for authorizations accepted/rejected,
  local rollbacks succeeded/failed and highest release per local node (no
  high-cardinality target names or secrets). `pull_status` remains compatible;
  new status operation below exposes authorization state.

## CLI, catalog and MCP

All daemon-facing operations are defined once in the catalog
(`crates/nod-application/src/catalog.rs`) and derive MCP tools; signing/key
material commands are local CLI-only and MUST NOT be added as MCP tools or
daemon operations. New names are proposed.

| Surface | Name / CLI | Classification and contract |
|---|---|---|
| Catalog/MCP/CLI read-only status | `release_authorization_status` *(proposed catalog id; CLI `nod authority status [--flake PATH] [--node-config PATH] [--json]` proposed)* | `Effect::ReadOnly`, `ScopeRequirement::None`, `Idempotency::Pure`, `open_world: false`, `long_running: false`, `streaming_events: false`, `mcp_exposed: true`, available in MCP read-only mode, `approval: unsupported`, capability `release_authorization_status`, required node capability `exec.status`. Input `{}`; output `{enabled, authority_kind, coordinator_node_id, authorization_keys: [public hex ids], max_validity_days, local_rollback, highest_release, highest_release_binding?, last_authorization?, local_rollbacks[], state_schema_version}`. Public keys only; never private key material, paths to keys or credentials. Read-only; no approval; no mutation audit (query may be policy-gated). |
| Catalog/MCP/CLI verify | `release_authorization_verify` *(proposed)* | `Effect::ReadOnly`, `ScopeRequirement::None`, `Idempotency::Pure`, `open_world: false`, `mcp_exposed: true`, read-only MCP allowed, `approval: unsupported`, capability `release_authorization_verify`, no state mutation/side effects. Input `{document: ReleaseAuthorization, now?}`; output `{valid, release?, authorization_digest?, checks[]}` or typed `authorization.*` error. Verifies structure/signature/algorithm/binding/expiry/entry against local key set/binding/max validity and reports release order status without consuming/recording it. No secrets; document caller-supplied only. |
| CLI offline verify/status | `nod authority status` (read-only) and `nod authority verify --document PATH [--json]` *(proposed)* | Local CLI can evaluate status/verification without daemon where possible; same read-only semantics; no approval; no audit write. |
| CLI local signing/keygen *(proposed)* | `nod authority keygen --key-out PATH --public-key-out PATH [--label ...]`, `nod authority sign --statement PATH --key PATH --release N [--valid-days 30] [--out PATH]` | **CLI-only, offline/local workstation, not catalog/MCP**, never served by daemon or hosted service. Reads builder statement, verifies it against locally pinned builder key(s) and prints summary/targets/digests before confirmation; signs canonical authorization; default validity 30 days; writes private key files with `0600`/explicit permissions and never prints/logs private key bytes or embeds them in state/audit/MCP. Refuses non-`ed25519`/unknown fields/statement verification failure. Keygen at setup creates primary and backup key pairs per guidance. |

MCP exposes no shell/exec/ssh/repl/dashboard or signing/keygen tools; credentials
and private keys never cross the catalog/MCP boundary. `authority_status`/
`release_authorization_status` and verify classify as read-only so
`nod mcp --read-only` lists them; no approval assertions are required for
read-only queries; a policy may still deny them through existing local policy.
CLI `nod authority status --json` emits the standard envelope with operation
`release_authorization_status`; human output shows mode, public key fingerprints,
max validity, highest release/binding, last authorization summary, local
rollback configuration/last outcome and state schema version. New input/output
schemas are committed under `docs/reference/schemas/` via the existing schema
snapshot process.

## Signing workflow, keys, rotation and recovery

1. **Setup:** the customer generates two Ed25519 key pairs locally (primary
   and backup). Private keys stay offline/in customer-controlled storage; only
   public keys are placed in target `[authority].authorization_keys`. A fresh
   device/image must be verified or have keys inserted locally (first
   installation is root of trust); never accept keys from the hosted service.
2. **Builder statement:** the trusted builder (operator per DEC-3; customer may
   run its own) builds the release and signs a
   `BuilderReleaseStatement` containing the plain-language summary, targets,
   closure paths/digests, actions, revision, checks, preparer and undo
   information. The statement is obtained from/verified against the customer's
   pinned builder key; the hosted service can relay bytes but not substitute
   them.
3. **Confirmation:** the local CLI/reference signer or desktop application
   verifies the statement and shows, in order: what changes in plain language,
   which and how many systems, results of available checks, who prepared the
   release, whether it can be undone, and closure digests as detail. It does
   not show unsigned hosted-service text. The customer chooses/confirms the
   release number and validity (default 30 days, must cover offline window),
   and confirms with the key they hold (fingerprint/OS credential; phone
   deferred).
4. **Signing:** the signer constructs `ReleaseAuthorization` from the verified
   statement, fills `release`, `issued_at`, `expires_at`, `authorization_id`,
   `nonce` and signs the domain-separated canonical bytes with exactly one
   configured key (primary, or backup for recovery). It never signs
   automatically from the hosted service; an optional customer-run CI signer is
   permitted only in customer infrastructure and holds its own key, accepting
   that this CI then holds deployment authority.
5. **Delivery and execution:** the signed authorization is delivered to the
   hosted coordinator/service (which attaches it to a coordinator-signed permit
   and schedules it) or directly to targets via any transport. The target
   verifies both signatures and executes as above; coordinator can withhold or
   delay but cannot alter or forge.
6. **Rotation/recovery:** rotation and lost-key recovery use a normal release
   authorization signed by a current primary or backup key and carrying the new
   public key set in the deployed config (NixOS module/`node.toml`). Keep new
   and old keys in the config during overlap until pending authorizations for
   the old key are terminal; then remove the old key in a later release signed
   by a remaining key. Losing the primary is recovered with the offline backup;
   losing both requires physical re-provisioning. The hosted service has no
   recovery path. Key-set changes or turning the mode off require a release
   authorized by a current key or local root access. Guidance for backup
   storage (offline encrypted media/paper recovery of the key file, never
   uploaded) is documented with the signing tool.
7. **Unusual releases:** downgrades, many targets, and key-set changes are
   highlighted in the signer; an urgent fix uses the same path and shorter
   summary, never a bypass. The publisher of the signing application itself
   could ship a malicious version; open source, reproducible builds and
   independent verification tools reduce but do not remove that risk.

The desktop-oriented local app is the first GUI surface; phone wallet/hardware
key support is deferred until algorithm/key validation (P-256 etc.) is
completed and is additive to the wire format. No hosted signing or automatic
hosted key use occurs in any flow.

## Hosted service boundary and limits

A hosted service/coordinator MAY: schedule rollouts within its own permit
authority, deliver permits and customer-signed authorizations, relay
builder-signed statements without modification, read permitted read-only
status/health/events, store metadata, and withhold/delay/reorder delivery
within release/expiry rules.

A hosted service MUST NOT: create or alter a valid `ReleaseAuthorization` or
builder statement signature; deploy an unsigned closure or unauthorized target
entry/action; substitute its own summary/statement for the trusted builder's;
force remote rollback (refused); issue emergency remote commands (`exec.command`,
`exec.activate`, `exec.rollback` or other closed capabilities are refused);
change authorization keys or turn the mode off without an authorized release;
recover lost customer keys; or claim customer-held mode while holding signing
keys. It can still withhold or delay updates, read metadata (target names,
digests, timing), and choose when an authorized release runs; alerting and
operations must not depend on it alone. **Managed mode** (service holds
deployment authority) may be offered later only as explicit opt-in with
permanent UI disclosure and is not part of the customer-held default or this
milestone. No emergency remote commands exist through the hosted service.

## Migration and compatibility

- **Default/off:** `authority.kind = "customer_held"` is opt-in. Existing
  self-hosted, coordinator, platform and local-GitOps modes keep their
  configuration, protocol, state and rollback behaviour unchanged (except the
  additive optional protocol field/state schema when upgrading, see below).
- **Wire:** `release-authorization-v1` is an optional feature; old peers remain
  handshake-compatible and non-customer-held permits omit the new field so
  their canonical signing bytes/signatures are unchanged. A customer-held target
  refuses an old coordinator/permit that lacks the feature/authorization before
  queueing or side effects (`capability.version_mismatch`/`authorization.missing`).
  A new coordinator MUST NOT send an authorization-bearing permit to a peer
  that did not negotiate the feature (`capability.version_mismatch`); mixed
  versions fail closed with no fallback to unsigned deployment.
- **Config/module:** strict TOML rejects unknown fields/customer-held fields
  under other kinds; NixOS module adds the options and assertions. Upgrade
  materializes keys/config only via the deployed system (or local root), never
  from coordinator push.
- **State:** add `release-authorizations.json` schema v1; `pull-permits.json`
  transitions to schema v3 per the migration rule above. Enabling customer-held
  mode with legacy pending permits requires draining/clearing the queue (fail
  closed otherwise). Corrupt/unsupported state fails typed, never silently
  resets release floor. Backup `.bak` is not an automatic downgrade path.
- **Schemas/catalog/CLI/MCP:** regenerate and commit protocol/catalog schema
  snapshots; new operations are additive; existing `pull_status` remains.
  `authority.kind` plan authority string `customer_held` is added to rollout
  authority mapping *(proposed)*; plans in existing modes are unchanged.
- **Old binaries:** reject new schema/feature/unknown fields fail-closed;
  downgrading from customer-held mode requires local root or an authorized
  release/config change. No compatibility shim accepts unsigned customer-held
  activation.
- **Trust/builder:** trusted builder statement contract is fixed here; its
  operator location (DEC-3) and any future operated-builder isolation/quota
  model are migration items for that decision, not silently assumed.

## Proof and verification plan (negative tests)

Each slice MUST pass the repository quality gate (`cargo test`, `cargo clippy
--all-targets -- -D warnings`, `cargo fmt --check`) and add its own tests;
schema snapshots are regenerated with `UPDATE_SCHEMAS=1 cargo test --test
schema_snapshots`; proof is recorded honestly (no implementation claim until
checks pass). Required negative and adversarial cases:

1. **Closed remote paths (every ADR-091 section 4 row):** tests for permit
   `switch`/`test`/`boot` with invalid/missing/expired/wrong authorization;
   permit `rollback` refused; each of the five read-only capabilities allowed
   only with policy and refused when policy denies/approval required; every
   other named capability and unknown capability refused before policy; policy
   update / trust update / revocation list signed by a non-authorization key
   refused, signed by an authorization key accepted with existing monotonic/
   binding checks; desired state and leases recorded but never causing
   activation; build leases/build messages refused; unknown/future message,
   capability, inbound config/rotation/enrollment/store-path serving/audit
   message refused and stream closed before side effects.
2. **Negative document tests:** missing authorization; schema version; unknown
   top-level/nested fields; invalid bounds/duplicate target/invalid store
   path/digest/actions including `rollback` in actions; wrong algorithm id,
   zero/two+ signature entries; tampered signature/fields; signer not in key
   set/removed key; wrong tenant/trust-domain; wrong target host; wrong closure;
   wrong digest; action not authorized; expired/not-yet-valid/over-cap validity;
   each maps to the stable code above.
3. **Ordering/replay/downgrade:** lower release rejected even with valid
   signature; equal release same binding accepted for retry/catch-up, equal
   release different closure/digest/actions/binding rejected; higher release
   pointing to older closure accepted; replay old authorization/permit after
   higher release rejected; duplicate permit and nonce replay still handled by
   existing rules; release floor survives failed activation and local rollback;
   signing reissue with same binding/new expiry accepted only while valid.
4. **Crash/state tests:** crash between authorization acceptance and permit
   queue persistence; crash between queueing and activation; crash during
   activation/rollback (existing durable replay/idempotence); corrupt/truncated
   authorization state fails closed; backup not auto-used to lower release;
   v2 pending queue in customer-held mode refused; worker re-verification fails
   if authorization expires before activation; no generation mixing.
5. **Adversarial VM — fully compromised coordinator:** coordinator key and
   host service compromised; attempted unsigned activation, wrong closure/
   digest/target/action, replay/downgrade, remote rollback, remote
   activate/rollback/command/provider/git/source/store capability, build lease,
   unauthorized policy/trust/revocation update and unknown message/capability
   all fail with no activation; an authorized rollout still works and
   local rollback on `Degraded` still works.
6. **Offline rollback VM:** coordinator unreachable after activation; failing
   `Degraded` health verdict triggers local rollback back to captured previous
   closure without signature/permit/contact; health after rollback observed;
   audit/status record; `gitops.pull.local_rollback = false` records failure
   without remote fallback; contact loss alone does not trigger rollback;
   `DegradedPreExisting`/
   `Unverified`/`PendingReboot` do not trigger rollback.
7. **Signing workflow/trust boundary:** builder statement tamper (summary,
   targets, digests, actions, checks, undo, signer, algorithm, unknown fields)
   rejected; unknown/unpinned builder rejected; hosted-service-substituted
   summary/targets not displayed or signed; signer displays only verified
   statement content; private key never appears in outputs/audit/state/MCP;
   keygen/sign file permissions; backup-key recovery and rotation keep/replace
   keys as specified; lost both keys requires reprovision; no hosted signing
   or recovery path.
8. **Compatibility/migration:** old peer without feature refused before side
   effects; old target/new coordinator non-customer-held permit bytes unchanged;
   customer-held transition with pending legacy queue fails closed; invalid
   config/module overlap/delivery-peer/trust-anchor/build/integration/scope
   combinations fail evaluation; old state/feature fails typed; unknown
   algorithm/field never ignored.

## Risks, limits and open items

- **DEC-3 (open):** trusted-builder operator/location for customers without
  their own builder; operated-builder untrusted-code isolation, separation,
  quotas and provenance interaction remain unresolved. The signer's trusted
  builder statement contract and "hosted service cannot substitute it" rule
  are normative here regardless of operator.
- **Future additive work:** multi-signature/threshold policies (wire list
  reserved; v1 exactly one entry), P-256/phone hardware keys (explicit
  algorithm ids; validate before adding), phone wallet, HSM/key services and
  managed mode (explicit opt-in + permanent UI disclosure). Additions MUST use
  new features/schema versions and fail closed on old nodes.
- **Residual limits:** a compromised coordinator can withhold/delay, choose
  timing and read metadata; expiry/freshness limit but do not prevent it. A
  release document reveals all listed target names to each target. A
  compromised builder can sign a bad release; the customer must pin and review
  the builder statement. Signing application supply chain cannot be fully
  solved; open source/reproducible builds help. Root/local physical access can
  change keys/config/state; first installation is the root of trust. Non-
  customer-held local rollback default remains unchanged in M1.2 and is a
  future revisit. Names marked *(proposed)* and exact file/module/schema
  identifiers require alignment during implementation; code-level plumbing
  such as the delivery-peer acceptance path and policy/trust signer path is
  unverified beyond the existing contracts cited in the relationship section.
