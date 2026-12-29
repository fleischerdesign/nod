# nod — Provider Settings Validation and HTTP Provider Specification

> Gherkin feature specification for ADR-055
> (`../adr/055-provider-settings-validation-and-http-provider.md`): core JSON
> Schema validation of provider settings, the manifest-driven generic HTTP
> provider, HTTP error/condition mapping and provider conformance. Scenarios
> are observable with fake providers, a local Python HTTP test server and the
> `nod` binary; no external network is required.

---

## Feature: Core settings schema validation

```gherkin
@provider @settings @schema @adr-055
Feature: The core validates provider settings against the handshake schema

  Scenario: a missing or empty schema allows any settings
    Given the handshake `settings_schema` is null or `{}`
    When settings are validated
    Then any settings value is accepted

  Scenario: settings must satisfy a JSON Schema 2020-12 object schema
    Given a handshake schema requiring `state` and typing `retries` as an integer with minimum 1
    When settings contain a valid state and retries
    Then validation succeeds
    And when `state` has the wrong type or `retries` is below minimum
    Then validation fails with `NodError::Provider`
    And the message contains `settings/state` or `settings/retries`

  Scenario: root-level failures use the settings prefix
    Given settings that are not an object for an object schema
    When validation fails
    Then the message starts with `settings:` or names the root path

  Scenario: malformed schema shapes are rejected
    Given a non-object schema, a schema whose `type` is not `object`,
    or a `required` value that is not an array of strings
    When validation runs
    Then it fails with `NodError::Provider`
    And an uncompilable schema is a provider error

  Scenario: validation runs before provider operations
    Given a provider with a schema
    When reconcile runs observe, plan or apply
    Then settings are validated first
    And invalid settings fail before any provider operation is sent

  Scenario: provider test validates settings
    When `nod provider test <provider> --settings settings.json` runs
    Then invalid settings fail the test with the settings path in stderr
    And `nod provider schema <provider>` prints the handshake schema
```

---

## Feature: Generic HTTP provider configuration

```gherkin
@provider @http @adr-055
Feature: The HTTP provider is driven entirely by its settings

  Scenario: settings require baseUrl and resources
    Given settings with `baseUrl` and a `resources` map
    When the provider parses settings
    Then it accepts the configuration
    And a missing baseUrl, non-string baseUrl or missing resources is a config error

  Scenario: optional bearer token and literal headers
    Given `tokenEnv` names an environment variable
    When a request is made
    Then the provider sends `Authorization: Bearer <value>`
    And a missing token variable is a config error
    Given `headers` contains string pairs
    Then those literal headers are sent on every request

  Scenario: each resource kind configures four HTTP operations
    Given `resources.<kind>` with list, create, update and delete objects
    Then each operation requires a method and a path
    And paths substitute `{id}` with the URL-encoded resource id
    And the method is upper-cased

  Scenario: field and shape settings
    Given a resource kind configuration
    Then `idField` defaults to `id`
    And `listField` is an optional dot path to a list array
    And `ownedField` is an optional dot path to an ownership marker
    And `ownedValue` defaults to `nod`
    And `includeIdInBody` defaults to true
```

---

## Feature: HTTP provider observe, plan, apply and ownership

```gherkin
@provider @http @ownership @adr-055
Feature: The HTTP provider round-trips resources through a REST API

  Scenario: list returns an array or an object at listField
    Given the list response is an array
    Then resources are read from the array
    And given the list response is an object
    Then resources are read from the array at listField
    And a missing or non-array value is a protocol error

  Scenario: attributes omit bookkeeping fields
    Given an item with id and marker fields
    Then observed attributes omit the id field and owned field
    And the item id is read from idField

  Scenario: ownership marker determines owned
    Given ownedField is configured and the item value equals ownedValue
    Then the observed resource is owned
    And when the value differs or is absent the resource is unowned
    And when ownedField is not configured every observed resource is owned false

  Scenario: create, update and delete bodies
    Given a create or update change
    Then the body carries the resource attributes
    And it carries the id field when includeIdInBody is true
    And it carries the marker field when ownedField is configured
    And a delete sends no body to the delete path with `{id}` substituted

  Scenario: plan marks changes
    Given desired and observed resources
    When the provider plans
    Then a missing desired resource is a create with owned true and destructive false
    And a changed desired resource is an update carrying the observed owned flag
    And an observed resource outside desired is a delete with destructive true and the observed owned flag
    And a desired kind not configured in settings is a config error

  Scenario: unowned changes are refused
    Given a change with owned false
    When apply runs
    Then the provider reports a failed entry with a config error
    And the core refuses the change before apply
    And `nod provider test` rejects a destructive change on an unowned resource
```

---

## Feature: HTTP error and condition mapping

```gherkin
@provider @http @errors @adr-055
Feature: HTTP failures map to provider errors and conditions

  Scenario Outline: status codes map to provider error kinds
    Given an HTTP response with status `<status>`
    When the provider classifies the failure
    Then the error kind is `<kind>`

    Examples:
      | status | kind         |
      | 401    | auth         |
      | 403    | auth         |
      | 429    | rate-limited |
      | 500    | transient    |
      | 503    | transient    |
      | 400    | config       |
      | 404    | config       |

  Scenario: 429 carries Retry-After as retry_after_secs
    Given a 429 response with an integer Retry-After header
    Then the provider error includes `retry_after_secs`
    And the core maps a top-level rate-limited error to NodError::RateLimited with the retry hint
    And a non-numeric Retry-After omits the hint

  Scenario: stale update/delete reports a per-change conflict
    Given the remote item changed after the core observation
    When apply receives an update or delete with stale `expected` state
    Then the provider refetches the list, writes nothing and returns ok false with error kind `conflict`
    And the core reports the change as failed, not applied and not a condition

  Scenario: apply reports per-change failures and conditions
    Given an apply change fails with auth or rate-limited
    Then its applied entry has ok false, message and an error object
    And apply conditions contain the kind and message
    And duplicate conditions with the same kind and message are emitted once
    And conditions do not carry retry_after_secs; the retry hint is on the error object

  Scenario: transport and protocol failures
    Given a transport error or invalid JSON response
    Then it is a transient error
    And a malformed response shape is a protocol error
```

---

## Feature: Packaging, conformance and contract tests

```gherkin
@provider @http @conformance @adr-055
Feature: The HTTP provider ships as a package and passes conformance

  Scenario: the flake builds nod-provider-http
    Given the flake package `nod-provider-http`
    Then it installs an executable `nod-provider-http` and `provider.json`
    And the `providers` check verifies the package and manifest

  Scenario: the manifest declares protocol and sandbox
    Given `providers/http/provider.json`
    Then name is `http`, version is `0.1.0`, protocol is 2
    And kinds is an empty list (open provider, any kind)
    And ownership is `marker`
    And it has a sandbox fixture for `http.item` `conformance`

  Scenario: provider test checks strict manifest agreement
    Given a manifest next to the provider
    When `nod provider test` runs
    Then it checks name, protocol, kinds (id, description, canonical schema), operations, required permissions and ownership
    And a differing kind descriptor or schema fails the test
    And there is no capability-equality exception

  Scenario: contract tests exercise CRUD and rollback
    Given a local Python stdlib HTTP test server
    When the HTTP provider runs through the reconcile use case
    Then create, observe-owned, update, delete and rollback are exercised
    And custom ids, array lists and includeIdInBody false are exercised
    And auth headers, tokenEnv, 401 and 429 mapping are exercised
    And invalid settings fail schema validation
    And `nod provider test --write` creates, verifies idempotency and cleans up the sandbox
    And the test wrapper uses `/bin/sh` because `/usr/bin/env` is absent in the Nix sandbox
```
