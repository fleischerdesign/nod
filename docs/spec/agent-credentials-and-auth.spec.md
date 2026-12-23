# nod — Agent Credentials and Token Authentication Specification

> Gherkin feature specification for ADR-058
> (`../adr/058-per-agent-credentials-and-actor-binding.md`) and H1: per-agent
> credential domain, private store, actor binding, daemon control methods,
> CLI administration and `agent:` policy patterns. Scenarios are observable
> against the domain/application service, the daemon control socket and the
> CLI; no real Nix or network is required.

---

## Feature: Credential and token model

```gherkin
@agent @credential @identity @adr-058
Feature: Agent credentials are hashed, unique and validated

  Scenario: agent names follow the strict identifier grammar
    Given an agent name
    When it is validated
    Then `[a-z0-9][a-z0-9._-]{0,63}` is accepted
    And empty, uppercase, leading-punctuation, whitespace-containing,
      control-character and over-64-character names are rejected

  Scenario: tokens have a parsable id prefix and random payload
    Given a credential id and 32 random bytes
    When a token is formatted
    Then it starts with `nod_<uuid>_`
    And the UUID prefix is recovered by the token parser
    And malformed tokens have no id

  Scenario: only a SHA-256 hash is stored
    Given a plaintext token
    When it is hashed
    Then the hash starts with `sha256:` and has 64 hex digits
    And verification matches the token hash in constant time
    And the hash does not contain the plaintext token

  Scenario: active agent names and credential ids are unique
    Given a registry with an active credential for `ci`
    When another credential is added for `ci`
    Then it is rejected as already having an active credential
    And reusing an existing credential id is rejected
    And an owner user that is empty or contains NUL is rejected

  Scenario: revoke and rotate change token validity immediately
    Given an active credential with token T
    When the credential is rotated to token T2
    Then T no longer resolves
    And T2 resolves to the same credential id and agent
    When the credential is revoked by agent name or id
    Then T2 no longer resolves
    And revoking an unreferenced or already-revoked credential is an error
```

---

## Feature: Actor resolution and policy patterns

```gherkin
@agent @actor @policy @adr-058
Feature: Resolved agents become first-class actor and principal identities

  Scenario: a token augments the base OS actor
    Given a base actor for OS user `alice` (uid 1000)
    And an active credential for agent `ci` owned by `alice`
    When the actor is resolved with the credential token
    Then the actor has uid 1000, user `alice` and agent `ci`

  Scenario: an invalid or revoked token fails closed
    Given an unknown, malformed or revoked token
    When it is resolved
    Then the failure code is `auth.invalid_token`
    And the actor is not returned

  Scenario: owner binding rejects another OS user
    Given an agent credential bound to owner user `alice`
    When a process running as `bob` presents the token
    Then the failure code is `auth.owner_mismatch`
    And the error names the bound owner

  Scenario: policy patterns match the agent dimension
    Given an actor with agent `ci`
    Then `agent:ci` matches
    And `agent:*` matches
    And `agent:other` does not match
    And an actor without an agent does not match `agent:*`
    And `agent:` with an empty or invalid name is not a valid pattern

  Scenario: identity comparison includes the agent
    Given the same OS user with no agent
    Then it shares identity with an agent-backed actor on that user
    And two different agents on the same OS user do not share identity
    And agent-backed actors on different OS users do not share identity

  Scenario: agent principals preserve owner and groups
    Given an actor with agent `ci`, owner `alice` and groups `ops`
    When converted to a principal
    Then the principal kind is `local_agent`
    And it carries id `ci`, owner_user `alice`, uid and groups
    And converting it back yields the same actor
```

---

## Feature: Private credential store and administration

```gherkin
@agent @store @daemon @adr-058 @adr-060
Feature: Credentials live in daemon-private state and are administered over the local socket

  Scenario: credentials are persisted privately
    Given a state directory
    When a credential is added
    Then `<state-dir>/private` has mode 0700
    And `<state-dir>/private/agents.json` has mode 0600 and version 1
    And the document contains the hashed credential, never the plaintext token
    And the only returned plaintext token is in the one-time issue result

  Scenario: agent management control methods are peer-authorized
    Given a running local daemon
    When a client calls `agent.add`, `agent.list`, `agent.revoke` or
    `agent.rotate`
    Then mutating methods require root/daemon UID or an `agents_manage`
      policy grant for the presenting peer
    And the audit log records agent administration as operation `agent`
      with the acting actor

  Scenario: agent token resolution over the control socket
    Given a running local daemon with an active agent credential
    When a client calls `auth.resolve` with the token in the request auth
    Then the daemon returns the resolved actor with its agent identity
    And invalid tokens return `auth.invalid_token`
    And owner mismatches return `auth.owner_mismatch`

  Scenario: CLI-only administration
    When `nod agent add ci --owner alice --socket PATH` runs
    Then it creates the credential, prints the one-time token and reports
      `owner=alice`
    And `nod agent list --socket PATH` prints metadata without token hashes
    And `nod agent rotate ci --socket PATH` prints a new one-time token
    And `nod agent revoke ci --socket PATH` marks the credential revoked
    And agent commands are not catalog operations and are not MCP tools

  Scenario: NOD_AGENT_TOKEN authenticates CLI and MCP clients
    Given `NOD_AGENT_TOKEN` is set to a valid token
    When a CLI command or MCP tool call resolves governance
    Then it calls the local daemon `auth.resolve` method
    And uses the returned agent actor for policy and audit
    And a token that cannot be resolved fails closed with `auth.*`
    And an unavailable daemon fails closed with `auth.unavailable`
```

---

## Feature: Errors

```gherkin
@agent @errors @adr-058
Feature: Agent authentication failures are typed and secret-free

  Scenario Outline: agent failures map to stable codes
    Given an agent failure `<failure>`
    When it is converted to an API error
    Then the error code is `<code>`
    And the error kind is `<kind>`

    Examples:
      | failure                 | code                 | kind   |
      | invalid/revoked token   | auth.invalid_token   | auth   |
      | owner binding mismatch  | auth.owner_mismatch  | auth   |
      | daemon unavailable      | auth.unavailable     | auth   |

  Scenario: no token or hash appears in logs or errors
    Given an agent failure
    Then the error message never contains the plaintext token or token hash
```
