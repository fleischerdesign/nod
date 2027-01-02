# ADR-100: Trusted-Builder Operation and Build Location (DEC-3)

- **Status:** Accepted — product decision (2027-01-02)
- **Date:** 2027-01-02
- **Deciders:** product decision 2027-01-02, delegated by the maintainer. The
  maintainer delegated product decisions to the lead session on 2027-01-02
  ("Da kannst du doch entscheiden, du weißt doch was für Nod wichtig ist und in
  welche Richtung es sich noch entwickeln wird.."). Recorded as a decision
  taken under that delegation, not as a verified market or pilot need.
- **Resolves:** `DEC-3` (build location and trusted-builder operation for
  customers without their own builder)
- **Related:** ADR-091 (customer-held deployment authorization), [customer-held
  deployment authority specification](../spec/customer-held-deployment-authority.spec.md)
  § "Trusted-builder release statement", ADR-095 (intent-compiled configuration
  overlays; untrusted code isolation), [implementation
  roadmap](../architecture/implementation-roadmap.md), [product
  plan](../architecture/product-plan.md), [business
  plan](../architecture/business-plan.md)

## Context

DEC-3 asks where builds run for customers without their own builder, aligned
with customer-held signing (ADR-091), the trusted-builder statement contract in
[customer-held-deployment-authority.spec.md](../spec/customer-held-deployment-authority.spec.md)
§ "Trusted-builder release statement", untrusted-code isolation, operated
builders, quotas and provenance.

The contract for builder-signed statements and device verification already
exists: a customer-pinned builder key signs the release statement with summary,
targets, closure digests, checks and undo information; the local signer verifies
it and signs only its targets/digests; the hosted service may relay or store
statement bytes but must not modify or substitute them. What remained open was
the operator, isolation and quota model for customers without their own
builder.

Boundary conditions fixed before this decision:

- The hosted service must not be able to deploy unsigned work; customer-held
  signing is the default.
- Pilots run on isolated instances (one per pilot, no multi-tenancy yet).
- The business model starts with setup projects and monthly support; the hosted
  service follows after pilots.
- One person maintains nod today; there is no shared build farm.

## Decision

### 1. Core boundary

nod core provides local/offline signing and verification tooling and GitOps
pull/health/rollback. Core has no tenant or builder service and never runs
customer builds inside a hosted control plane. The hosted service never holds
customer signing keys and never signs or substitutes builder statements.

### 2. Phase 1 (now, for demo and pilots): one customer-appointed trusted builder

Every release is built by a customer-appointed trusted builder.

- **Customer-owned builder/CI is the default and preferred route:** the
  customer's own NixOS builder, CI runner or a Nix consultancy.
- **Customer without a builder:** one dedicated, single-customer builder per
  pilot, operated by the maintainer or a consultancy as part of a setup/support
  engagement. This is not a shared multi-tenant build service, consistent with
  one isolated instance per pilot.

Isolation, trust and quota model for that dedicated builder:

- a separate machine or VM per customer;
- no shared Nix store or build cache with another customer;
- coordinator/signer/control-plane secrets and customer application secrets are
  never present on the builder;
- repository evaluation, imports and IFD are treated as untrusted code under a
  dedicated unprivileged user/sandbox;
- outbound network is restricted to declared inputs/substituters;
- CPU, RAM, wall-clock and disk bounds apply to builds;
- builds run only from a pinned Git revision and `flake.lock`;
- the builder produces the closure and closure digests and signs the
  trusted-builder release statement with its own Ed25519 builder key; the
  customer pins that key in the local signer (`--builder-key`); the service may
  store/relay statement bytes but never modify or sign them.

Provenance: builder node id, revision, and the signed
summary/targets/`closure_digest`/checks/undo of the existing contract; the
operator keeps build logs and activity under its retention policy.

Reproducibility is not assumed or claimed. The customer reviews the signed
statement and may compare it against a build of its own.

### 3. Operated cache is allowed; it does not make the service a builder

An operated binary cache may serve public/store closures by digest in pilots
(no untrusted execution, no secrets). It does not replace builder trust and does
not make the service a builder.

### 4. Phase 2 deferred: shared multi-tenant operated builder

A shared multi-tenant operated builder is not offered now.

Trigger to start: at least two pilot customers need builds and have no own
builder or consultancy, and a paid operating model supports it.

Before implementation, an accepted spec/ADR update must define:

- per-build ephemeral isolation (VM/microVM or equivalent) with no persistent
  state;
- isolated stores and caches, no secrets and restricted network;
- hard per-build and per-tenant quotas (CPU, RAM, wall time, disk, concurrency);
- per-customer or per-build builder keys and signed statements;
- provenance (builder identity, revision, evaluator/Nix version, closure
  digests, checks);
- audit and abuse controls;
- an external security review.

Untrusted repository, block or agent code must never execute in the
coordinator, signer or control plane.

### 5. Contract unchanged

This resolves DEC-3 and the "operator is DEC-3" / "DEC-3 remains open" items in
ADR-091 and the customer-held specification without changing the
trusted-builder statement contract, wire formats, schemas or existing code.
`nod authority statement-sign` remains the local/test helper.

## Rejected alternatives

- **Shared multi-tenant build farm now.** Isolation, cost, trust and operations
  are not ready, and one maintainer cannot operate it safely.
- **No guided builder route for non-Nix device makers.** Blocks the demo and
  pilots: a customer without a builder would have no route to a signed release.
- **Service-held customer signing keys or default managed mode.** Violates
  ADR-091 and the customer-held guarantee.
- **Service signing builder statements for customer builders.** Violates the
  trust boundary: the service cannot vouch for builds it could alter or forge.
- **Treating reproducibility as a substitute for trust.** Reproducibility is not
  assumed or guaranteed; the customer reviews the signed builder statement.

## Consequences and limits

- Pilots without a builder need a dedicated operated builder arranged per
  engagement; no hosted build farm is claimed.
- An operated binary cache is allowed in pilots but does not replace builder
  trust or make the service a builder.
- The trigger and requirements for a future shared multi-tenant builder are
  recorded; it is not offered now.
- Builder-statement trust is unchanged: the customer pins the builder key and
  reviews the signed statement; the service only stores/relays bytes.
- The external security review (M4.2) later covers the dedicated-builder model
  and the hosted-service boundary.
- No new core code, wire format, schema, catalog operation or configuration is
  introduced by this decision; reproducibility is not claimed.

## Documentation impact

- ADR-091 and the customer-held specification: DEC-3 open items point to this
  ADR; the statement/wire/schema contract is unchanged.
- [Product plan](../architecture/product-plan.md), [implementation
  roadmap](../architecture/implementation-roadmap.md) (DEC-3/DEC-6 and
  M4.3/pilot entry criteria) and [business plan](../architecture/business-plan.md)
  cross-reference this decision.
