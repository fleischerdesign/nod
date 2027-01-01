# ADR-097: Device Profile Module

- **Status:** Accepted — implemented in M2.3 (`nod.deviceProfile`)
- **Date:** 2026-12-31
- **Deciders:** maintainers
- **Related:** ADR-021 (day-0 provisioning and scaffolding), ADR-029
  (post-activation health verdicts), ADR-091 (customer-held deployment
  authorization), ADR-092 (remote device enrollment), ADR-096
  (self-installing device image),
  [device images and profiles specification](../spec/device-images-and-profiles.spec.md),
  [remote enrollment specification](../spec/remote-enrollment.spec.md),
  [product plan](../architecture/product-plan.md),
  [implementation roadmap](../architecture/implementation-roadmap.md)

## Context

The device path needs a way to turn one container image and a few settings
into a complete NixOS system. At 7.2.1 any NixOS configuration can be deployed,
but a user who knows containers and not Nix still has to write a NixOS module
and systemd unit to run an image. P2/P3 of the product plan call for a small
typed profile module, digest pinning, templates as thin layers over profiles,
and no inbound port requirement.

M2.1/M2.2 (ADR-096 and ADR-092) delivered the self-installing image and
enrollment. M2.3 is the profile module only: container health, automatic
rollback, readable Nix errors and offline catch-up are M2.4 and are not claimed
here. The hosted build-location decision (DEC-3) does not gate this slice: the
module only evaluates a NixOS system and uses the registry/image paths the
operator already configures; it adds no build service or hosted authority.

## Decision

### 1. One pure NixOS module, off by default

Add `modules/nixos/device-profile.nix`, imported by
`modules/nixos/default.nix`, with options under `nod.deviceProfile`. It is a
pure NixOS module: `nix eval` and `nixos-rebuild` work without any nod-specific
tool, and the rendered host uses upstream `virtualisation.oci-containers` plus
`systemd.services.podman-*` so an operator can read and take over the
configuration by hand.

`nod.deviceProfile.enable` defaults to `false`. While disabled the module emits
no settings and the system toplevel drv path is identical to a configuration
with the module disabled via `disabledModules`. Setting
`nod.deviceProfile.containers` while disabled fails an assertion instead of
silently doing nothing.

When enabled, assertions require:

- at least one container in `nod.deviceProfile.containers`;
- `virtualisation.oci-containers.backend = "podman"` (the module sets
  `mkDefault "podman"`; Docker is not supported in this slice);
- all image, credential-path, environment, state-directory, port and volume
  rules below.

Assertion messages name the setting (`nod.deviceProfile...`) and give a hint,
following the existing `nod.deviceImage` style. No `.nod.toml` key can
override profile settings; the profile lives in the host's NixOS
configuration.

### 2. Image reference and delivery mode

`nod.deviceProfile.image` has `name`, `tag`, `digest` and `archive`.

- **Pulled on the device (default).** `name` is a fully qualified lowercase
  image name without tag or digest (`<registry>/<repository>`, max 255
  characters). The registry part is `localhost[:port]`, a dotted domain with
  optional port, or `host:port`; path segments are lowercase.
  `digest` is required and must be `sha256:<64 lowercase hex>`; the assertion
  hint names `skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>`.
  The container image passed to upstream `oci-containers` is
  `name@sha256:<digest>` (never `tag@digest`), `pull = "missing"`, no
  `imageFile`.
- **Archive mode (opt-in).** `archive` is an in-store OCI/docker archive
  (`types.pathInStore`, converted to its store-path string). It maps to
  upstream `imageFile`, `pull = "never"`, and image reference `name:tag`.
  `tag` is required and must follow Docker tag grammar
  `^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$`. `digest` must be null. Archive mode
  uses no registry login.
- Exactly one of `digest` and `archive` must be set. `tag` is metadata in pull
  mode and is never used to pull; moving a tag cannot change a pulled rollout.

The profile does not rewrite image names or configure registry mirrors; the
fully qualified name is used as given, and Podman's registry configuration
remains the host's concern. Closing the `image` decision:
**Podman** is the runtime here (not Docker) and runs as **root** (no rootless
mode in this slice); pulled-by-digest is the default, and a store archive is
the explicit offline/closure route. A profile does not silently put images
into the host closure.

### 3. Registry credentials and environment

`registryAuth` is optional and only allowed for pulled images. It contains
`registry` (default: the registry part of `image.name`), `username`, and
`passwordFile`, and maps to upstream `login.registry`, `login.username` and
`login.passwordFile`.

`passwordFile` is a runtime path string, not a Nix path: its type rejects Nix
path literals (`./pw`) as a type error and requires an absolute path with safe
characters, and an assertion refuses any path under `/nix/store`. The password
is read at service start by upstream `podman login --password-stdin`; it never
enters the Nix store, evaluation output or logs. It works with any secret
backend that materializes a file at runtime (sops/agenix, a hand-placed file, a
systemd credential such as `LoadCredentialEncrypted`, or a test file under
`/run/secrets`). The password (`auth.json`) is written only to the runtime
root auth file by Podman.

`environment` is an attrs of non-secret strings applied to every profile
container; names must match `^[A-Za-z_][A-Za-z0-9_]*$`. Values intentionally
appear in the Nix store, generated unit and discovery output. `environmentFiles`
is a list of runtime path strings with the same rules as `passwordFile`
(absolute, safe characters, not under `/nix/store`, Nix path literals
rejected); the upstream `--env-file` option reads them at service start. No
profile secret is delivered by nod itself.

### 4. Containers, ports, volumes, restart and limits

`containers` is an attrs of submodules (default `{}`). Each container name
must match `^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$` (up to 32 characters) and becomes
the upstream service name `podman-<name>` (`podman-<name>.service`).

| Option | Contract |
|---|---|
| `command` | `null` or list of strings, mapped to upstream `cmd` (image default when null). |
| `entrypoint` | `null` or string, mapped to upstream `entrypoint`. |
| `ports` | List of `{ container = <1..65535>; host = <1..65535> or null (default `container`); protocol = "tcp" (default) \| "udp"; address = <IPv4 literal, default "127.0.0.1"> }`. Only allowed with `network = "bridge"`. No duplicate `(address, host, effective protocol)` is allowed. |
| `volumes` | Attrs `<name>` (must match `^[a-z][a-z0-9_-]{0,62}$`) to `{ path = <absolute container path, not `/`, no `:`>; readOnly = false (default) }`. Container paths must be unique per container. Volume host directory is `<stateDir>/<container>/<volume>`, mounted at `path` with `:ro` when `readOnly`. |
| `user` | `null` or `{ uid = 0..4294967294; gid = 0..4294967294 }`, mapped to `-u uid:gid`. Null uses the image default. |
| `network` | `"bridge"` (default), `"host"` or `"none"`, mapped to upstream `networks` (`[]`, `["host"]`, `["none"]`). Only `bridge` accepts `ports`. |
| `restart` | `"always"` (default), `"on-failure"` or `"never"`. |
| `resources.memoryMiB` | `null` or `16..1048576`, mapped to upstream `extraOptions = ["--memory=<n>m"]`. |

Published ports default to host loopback (`127.0.0.1`) and publishing a port
never modifies `networking.firewall`; a port meant for the network must opt in
with an explicit address such as `0.0.0.0`. `network = "host"` and `"none"`
cannot publish ports. No arbitrary host paths, devices, privileged flags,
capabilities, socket mounts or labels are exposed by the profile.

`stateDir` defaults to `/var/lib/nod-profile`; it must match
`^/[A-Za-z0-9._/-]+$`, must not be `/`, and must not be under `/nix/store` or
`/var/lib/nod` (the nod daemon owns the latter). tmpfiles creates `stateDir`
(0755 root), each per-container directory `<stateDir>/<container>` (0755 root)
and each volume directory (0750, owned by the container's `uid:gid` or root).
The profile has no dependency on `nod.deviceImage` and does not change
`nod.healthChecks`.

Restart configuration is written onto `systemd.services.podman-<name>`:

- `serviceConfig.Restart` at `mkOverride 90` (stronger than upstream's default,
  still overridable by an explicit `mkForce`): `always` → `always`,
  `on-failure` → `on-failure`, `never` → `no`.
- `always`/`on-failure`: `RestartSec="2s"`, `RestartSteps=6`,
  `RestartMaxDelaySec="60s"`, `startLimitIntervalSec=0` so systemd never gives
  up retrying. Detecting restart loops and turning them into a health verdict
  is M2.4.
- `never`: `Restart=no` and no backoff/start-limit settings.

### 5. Rust mirror and shared fixture

`nod_domain::config::NodConfig` gains a strict camelCase
`DeviceProfileConfig` mirror (`#[serde(default)]`, submodule mirrors, enums for
network/restart/protocol, `BTreeMap` maps, no floats, `archive` as
`Option<String>`, `memoryMiB` renamed like `espSizeMiB`). Nix assertions
remain the validation authority. `tests/fixtures/device-profile.nod.json` is
shared: the Rust tests deserialize and round-trip it (including unknown-field
and invalid-enum rejection and missing-field defaults), and `module-eval`
compares it against `builtins.toJSON` of the evaluated
`config.nod.deviceProfile`.

No CLI, catalog, MCP, daemon or protocol/schema changes are part of M2.3.

### 6. Proof

- `module-eval`: disabled toplevel drv path equals the baseline with
  `disabledModules = [ ./modules/nixos/device-profile.nix ]`; the full fixture
  checks rendered upstream `oci-containers` fields, backend, login, restart
  fields and tmpfiles, and no extra firewall ports; shared fixture JSON
  equality; archive mode `imageFile`/`pull = "never"`/`name:tag`; one negative
  fixture per assertion message; `builtins.tryEval` proves a `./pw` path
  literal for `passwordFile` is refused.
- `tests/nixos/vm-device-profile.nix` (flake check `vm-device-profile`): two
  offline nodes (a CNCF distribution registry with test TLS and runtime
  htpasswd, and a KVM device with firewall on and no nod daemon). It proves:
  boot without secrets fails login and retries without staying failed; writing
  runtime secrets starts the pinned digest and serves the app on loopback with
  uid 1000, memory limit and persistent volume ownership; another node reaches
  an explicitly published port but not the loopback default; `podman kill`
  restarts with incremented persistent counter; moving the tag to other
  content and removing the local image still pulls the original digest;
  specialization to v2 runs the new image and keeps data; switching back to
  the booted v1 with the registry stopped starts offline from the local image;
  archive specialization loads the store archive offline; random secrets are
  absent from the journal, `systemctl show` and `/etc`, and
  `/run/containers/0/auth.json` is root-only 0600; the nod package is not in
  the system closure.

## Consequences

- A host enabled with `nod.deviceProfile` gets a complete Podman-backed
  system from one pinned image and a few settings, with readable upstream
  configuration and no nod-specific evaluation tool.
- The default path pulls image content on the device; the offline path loads
  an explicitly built store archive. Updating a pulled image always requires
  a new digest in the NixOS configuration; a moved tag cannot change it.
- Credentials are runtime files only; profile secrets cannot be written as Nix
  path literals or store strings.
- Honest limits of M2.3:
  - `x86_64-linux` only (module works on other Linux systems only where Podman
    and upstream modules do; proof and support are x86_64-linux);
  - no docker-compose or multi-file orchestration (multiple containers are an
    attrs set of independent units, no dependencies/ordering controls);
  - no rootless Podman and no Docker backend in this slice;
  - no IPv6 bind addresses and no arbitrary host paths/devices/privileged/
    capability options;
  - no image pruning, garbage collection or automatic image cleanup;
  - no nod-delivered credential storage (no sops/agenix integration in core);
  - no container health mapping, automatic rollback, restart-loop health
    verdict, offline rollout catch-up or readable Nix-error rewriting (M2.4);
  - no generated forms/UI, existing-repository intent overlays or enrollment
    profile resolution (CFG-4/CFG-5); the off-by-default CFG-3
    `device-container` template and intent compiler cover greenfield intent
    data over `nod.deviceProfile`, while the enrollment `profile` reference
    remains opaque;
  - no bit-for-bit image reproducibility claim.
- Compatibility: `nod.deviceProfile` is an opt-in NixOS option surface; a future
  breaking change to image/volume/restart semantics requires a new ADR and
  migration notes. Templates (P3) are thin NixOS modules over this profile,
  not new core paths.

## Rejected alternatives

- **Use Docker as the default or support both backends.** Podman is rootful,
  daemonless and already upstream's NixOS container backend; supporting Docker
  would double the test matrix for no M2.3 requirement.
- **Rootless Podman in the first slice.** It needs user/linger, subuid/subgid
  and rootless networking credentials; rootful with runtime credential files
  is the simpler first proof.
- **Pin by tag or accept `tag@digest`.** Tags move and `tag@digest` is not a
  valid image reference; the pulled reference is always
  `name@sha256:<digest>`, and `tag` is metadata only.
- **Put container images into the host closure by default.** That grows every
  host closure and couples image builds to Nix builds; the default pulls on
  the device, and archive mode is explicit.
- **Pull a locally loaded archive by name/tag from a registry.** Archive mode
  uses `imageFile` + `pull = "never"` so a stopped or absent registry cannot
  change what runs.
- **Let the profile read secrets from Nix paths or store strings.** That would
  copy credentials into the world-readable store; path literals are a type
  error and `/nix/store` paths are asserted against.
- **Publish ports on all interfaces or open the firewall automatically.**
  Containers must not silently widen network exposure; loopback is the
  default and firewall configuration stays explicit.
- **Expose arbitrary host paths, devices, privileges or capabilities.** Those
  are host-level concerns outside the profile contract; named volumes under
  `stateDir` cover persistent data.
- **Build a bespoke systemd runner instead of upstream `oci-containers`.**
  Upstream already provides Podman unit generation, login, image load and
  readable configuration; a fork would be harder to take over by hand.
- **Claim health, rollback or readable Nix errors in M2.3.** Those are M2.4
  deliverables and are not implied by a running container unit.
