# ADR-058: Per-Agent Credentials, Actor Binding and Private Identity State

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-051 (governance policy, approvals and actor audit), ADR-048 (daemon runtime and control protocol), ADR-049 (MCP adapter)
- **Related:** ADR-060 (daemon-mediated approvals and state layout), ADR-061 (signed audit chain), ADR-062 (CLI policy coverage and MCP surface), [agent-credentials-and-auth.spec.md](../spec/agent-credentials-and-auth.spec.md)

## Context

Until H1, every CLI or MCP invocation acted with a single OS actor
(`uid`, `user`, `groups`). Policy could distinguish logged-in humans but not two
automations sharing the same service account, and an agent integration had no
credential of its own to rotate or revoke. A shared user token or a long-lived
OS login would keep working until the account itself changed, could not be
scoped to one agent name, and left audit entries unable to tell which automation
performed an operation. Credential material also had to stay in daemon-private
state rather than the group-readable shared directory.

## Decision

### 1. Per-agent credential domain model

`nod-domain::agent` owns the pure credential model:

- `AgentCredential { id: Uuid, agent: String, owner_user: Option<String>,
  token_hash: String, created_at, revoked_at }`; plaintext tokens are never
  persisted.
- Agent names match `[a-z0-9][a-z0-9._-]{0,63}`. Active agent names are unique
  among active credentials; duplicate ids or active names are rejected.
- A token has the form `nod_<uuid>_<base64url-32-random-bytes>`. The store
  persists only `sha256:<hex>` of the plaintext token; verification is a
  constant-time comparison. `token_id(token)` parses the UUID prefix.
- `AgentRegistry` implements add, revoke (by active name or id), rotate (hash
  replaced in place so the old token is invalid immediately) and
  `resolve_token` (unknown/malformed/revoked tokens are `InvalidToken`).
- A credential may be bound to an `owner_user`. Resolution checks the
  presented base OS user against that binding and fails with
  `OwnerMismatch` (`auth.owner_mismatch`) instead of silently accepting a
  token copied to another account.

The infrastructure adapter in
`infrastructure::state::agent_store` persists the registry atomically at
`<state-dir>/private/agents.json` (version 1, mode `0600` inside the `0700`
private directory) with a mutex around read/modify/write. Random token bytes
come from the OS adapter; plaintext is returned once from `add`/`rotate` and
never written to disk, logs or audit.

### 2. Actor identity carries the resolved agent

`Actor` gains `agent: Option<String>`. `AgentService::resolve_actor` takes the
base process/peer actor and an optional token, resolves the token through the
credential store, verifies the owner binding against the base OS user and
returns an actor with `agent = Some(credential.agent)` while keeping the OS
identity fields.

Policy actor patterns gain `agent:<name>` and `agent:*` in addition to `*`,
`user:<name>`, `uid:<n>` and `group:<name>`. `Actor::same_identity` compares
the OS identity (uid or user) and the agent identity: a human and an agent on
the same OS user are the same identity, while two distinct agents on one OS
user are distinct identities. This keeps self-approval and requester/approver
distinctness meaningful for agent-driven approvals.

The resolved agent actor flows into policy evaluation, approvals, audit entries
(`actor.agent`) and principal conversion: `Principal::from_actor` yields a
`LocalAgent` principal carrying the agent name, owner user and groups.

### 3. Credential administration and token presentation

Agent credentials are administered over the local daemon control socket
(ADR-048):

- Control methods `agent.add`, `agent.list`, `agent.revoke`, `agent.rotate`,
  plus `auth.resolve`. Mutating agent methods map to the `agents_manage`
  policy capability; mutations and approvals are audited as `agent` /
  `approval` operations.
- `nod agent add|list|revoke|rotate` is a CLI-only admin surface; it is not a
  catalog operation and is not exposed through MCP.
- A client presents the token through `NOD_AGENT_TOKEN`. CLI commands resolve
  it through the local daemon's `auth.resolve` method; `nod mcp` resolves it per
  tool call through the same method (ADR-062). Invalid or revoked tokens fail
  closed with `auth.invalid_token`; owner mismatches fail with
  `auth.owner_mismatch`; an unavailable daemon fails with `auth.unavailable`.
- `nod daemon` run mode does not resolve its own service token from the
  environment; it runs with the daemon OS/service account.

Token material is authentication only, never authorization: every operation
still evaluates the capability/actor/window policy (ADR-051, ADR-059), plan
binding and approvals (ADR-060).

## Consequences

- Each automation can receive its own credential, bound to an owning OS user
  and revocable or rotatable without disturbing other agents or human users.
- Audit entries and approval distinctness distinguish agents sharing one
  service account, making accidental self-approval between two agents visible
  and rejectable.
- Only token hashes live on disk; the token is shown once and cannot be
  recovered from daemon state.
- Existing OS-user policy rules continue to match an agent-backed actor through
  its OS fields, while `agent:` patterns can target specific automations.
- Credential administration requires a running local daemon; an unavailable
  daemon fails closed instead of silently creating local credential files.

## Rejected alternatives

- **Shared user login or SSH key per automation** — cannot be per-agent scoped,
  rotated atomically, or attributed distinctly in audit and approvals, and SSH
  is not a nod transport (ADR-065, ADR-067).
- **Store plaintext tokens or encrypt them reversibly** — a leaked state file
  would leak usable credentials; one-way hashes plus one-time display keep the
  at-rest exposure to an offline guessing problem only.
- **Make agent credentials catalog/MCP operations** — credential issuance is
  host administrator activity and should stay on the daemon control surface;
  exposing it to agents would blur authorization and administration.
- **Include the agent name in the token without a store lookup** — a token
  would be self-describing and impossible to revoke without a separate secret;
  hashed registry lookup enforces revocation and rotation.
- **Bind tokens to the agent alone without owner checking** — a token copied to
  another OS user would silently assume that user's OS groups; owner binding
  makes the failure explicit.

## Implementation

`domain/agent.rs`, `domain/actor.rs`, `application/agent.rs`,
`infrastructure/state/agent_store.rs`, `infrastructure/control/auth.rs`,
`node/local_api.rs`, `commands/agent.rs`, `commands/wiring.rs` and
`src/main.rs` token resolution. See
[agent-credentials-and-auth.spec.md](../spec/agent-credentials-and-auth.spec.md).
