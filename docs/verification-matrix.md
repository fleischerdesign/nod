# nod Verification Matrix and Coverage Gaps

This matrix maps the Iroh design verification matrix and edge-case checklist to
the tests and checks in the repository. Commands are run from the repository
root in the Nix dev shell unless noted.

## Matrix coverage

| Area | Coverage | Where |
|---|---|---|
| Protocol codec/framing/version skew/malformed/oversized | Deterministic property tests over generated envelopes, truncation, trailing bytes, oversized length prefixes, unknown message tags and unsupported versions; unit codec tests | `crates/nod-protocol/tests/property_invariants.rs`, `crates/nod-protocol/src/codec.rs` tests |
| Capability negotiation, deadlines, cancellation, in-flight limits | Property tests for version/feature negotiation, safe cancellation critical sections, peer/capability limiter bounds; existing semantics tests | `crates/nod-protocol/tests/property_invariants.rs`, `crates/nod-protocol/src/semantics.rs` tests |
| Idempotency journal, replay/consumed grants, audit outbox, signed requests/grants/approvals, revocation, policy conjunction | Deterministic property tests for journal retention/duplicates, audit batching/partial acks/tamper/backpressure, replay/grant bounds, artifact manifests, signed request/grant/approval tamper/expiry, revocation and policy conjunction | `crates/nod-domain/tests/property_state_machines.rs` |
| Generic opaque artifacts (`iroh-blobs`) | Opaque manifest/chunk property tests, large 2 MiB transfer with cancellation/resume, disk-full preflight, partial resume, signature/trust tests, optional HTTP source and generic-plane guard rejecting Nix closure tokens; no Nix store import/closure semantics | `crates/nod-domain/tests/property_state_machines.rs`, `crates/nod-infrastructure/tests/artifacts_integration.rs`, `crates/nod-application/tests/artifact_generic_guard.rs`, `crates/nod-application/src/artifacts.rs` tests |
| Core store-path distribution (ADR-084) | Shared `StorePathManifest`/closure graph canonical signing/hash/digest sensitivity, strict Nix path, canonical CA/derivation/NAR-hash/content-proof and Nix signature/revocation verification, source identity-lifecycle checks, limits/overflow and spool/plan metadata bounds, iterative Kosaraju SCC/dependency ordering/cycles, delta planning skipping valid paths and rejecting conflicts, manifest/chunk streaming/pagination, parallel bounded pull scheduling, capacity busy/rate-limited serving responses retry with bounded exponential backoff and capacity-busy paths requeue within path_timeout_secs after sibling paths (keeping successful sibling imports), disk-backed closure planning (100,000-entry deep/wide/cyclic test; SCC vectors bounded by closure limits), trust/denied source fallback+quarantine, hashed idempotent journal/cancel replay and failed-pull reopen/retry under the same key (ADR-086, including deterministic `gitops-deploy:...` key, completed replay, cancelled replay, live busy and stale resume), staging quota/refcount/TTL/crash recovery and non-destructive cross-process staging `.lock` cleanup, dual-filesystem disk preflight, GC-root lease/root/TOCTOU safety and cleanup, shared per-path export cache, 30-second stream writes/connection recovery, bounded denial events, published-root lifecycle/stale detection/`published.lock` merge/reconcile, `store-path-v1` protocol/feature negotiation/strict parsing, real-Iroh client/server grants/trust/wrong ticket/corrupt/offline/drop-mid-chunk resume/concurrent pulls, daemon-routed CLI/MCP `store_serve`, CLI Ctrl-C cancellation, config strict rejection of old artifact/store fields and identity/Iroh preconditions, catalog `store_pull`/`store_serve` schemas/policy/approval/audit/events/metrics/CLI/MCP | `crates/nod-domain/src/store_path/*` tests, `crates/nod-domain/tests/store_path_properties.rs`, `crates/nod-application/src/store_path/*`, `crates/nod-application/tests/store_path_service.rs`, `crates/nod-infrastructure/src/store_path/*`, `crates/nod-infrastructure/tests/{store_path_primitives,store_path_failure_injection}.rs`, `crates/nod-testkit/tests/store_path_iroh.rs`, `crates/nod-domain/src/node_config.rs` tests, `tests/{store_path_cli,cli_contract,mcp_server,schema_snapshots}.rs`, `crates/nod-protocol/tests/schema_snapshots.rs` |
| Cache engine (I10a) | FastCDC v1 determinism/min-max/reassembly/boundary shifts, BLAKE3 raw+encoded chunk verification, zstd/none compression, shared `StorePathManifest` (namespace external)/signing/Nix fingerprints/base32 and strict CA/content-proof verification, redb index schema v2 rejecting v1/atomic commit/rebuild/recreate, old v1 manifest rejection, upload txn TTL cleanup, quota fail-closed, conflict reject/quarantine, proof-of-possession, closure completeness, import/export, closure-aware pin/lease/grace GC dry-run + commit-before-delete, corruption detect/verify, export/delete tombstones, shared-pool physical ref safety, storage permissions/temp cleanup, domain cache config validation | `crates/nod-domain/src/cache/*` tests, `crates/nod-infrastructure/src/cache/*` tests, `crates/nod-infrastructure/tests/cache_engine_integration.rs`, `crates/nod-application/src/operations/cache.rs` tests |
| Cache HTTP + Nix protocol (I10a) | Opt-in listener off by default; `/nix-cache-info`, narinfo exact fields/Compression explicit/Sigs/FileHash/NarHash/References/base names/unknown-deriver/CA; GET/HEAD/Range/206/416/404/405; PUT NAR staging then narinfo atomic commit with verification/signing/idempotency/conflict; interrupted PUT/oversize body/rate limit cleanup; netrc/basic, bearer and agent-token auth scoped by namespace/read policy; no admin surface; graceful shutdown; real Nix `nix copy --to/--from`, `nix build --substituters`, `nix store sign`, zstd/none, trusted keys, auth/errors/permissions/cleanup in VM | `crates/nod-infrastructure/tests/cache_http_integration.rs`, `tests/nixos/vm-cache.nix` |
| Cache CLI/catalog/config/module (I10a) | Catalog operations `cache_status/push/verify/gc/pin/unpin/export/delete/rebuild_index` schemas, policy/approval/audit/event hooks, MCP classification; `nod cache …` CLI and `store push` reconciliation; strict `[cache]` node config + NixOS module mirroring (including limits `max_chunks` default 633102 and quota 1000000), schema snapshots, module-eval assertions | `crates/nod-application/src/catalog.rs`, `crates/nod-application/src/operations/cache.rs`, `src/commands/cache.rs`, `src/commands/cli_policy.rs`, `crates/nod-domain/src/node_config.rs`, `modules/nixos/default.nix`, `flake.nix`, `tests/cli_contract.rs`, `tests/mcp_server.rs`, `tests/schema_snapshots.rs` |
| Cache peer serving/staging/fetch (I10b1) | Tier 0 deterministic on-demand NAR export/chunking parity with upload scan over shared store-path primitives/`store-path-v1` cache scope, temporary GC-root lease lifecycle/crash cleanup/tamper refusal, zero persistent chunk duplication, explicit namespace grants/default-deny plus cache-only `[cache.peer].allow_store_paths`, rate/concurrency/export caps, bounded manifest metadata; Tier 1 hard quota/refcount/shared chunks/TTL/startup cleanup/purge-after-import/resume; multi-source fetch local-store skip, availability TTL/source selection, quarantine/backoff, corrupt/offline fallback, explicit upstream HTTP read-through, per-source manifest alignment, staging cleanup, metrics/events/audit; strict `[store.serve]` core/`[cache.stage]`/`[cache.fetch]`/`[cache.peer]`/peer grant config + NixOS module mirroring, CLI `cache peers`/`cache fetch`, catalog/MCP/classification, schema snapshots | `crates/nod-domain/src/cache/peer.rs`, `crates/nod-domain/src/cache/config.rs`, `crates/nod-application/src/cache_peer/*`, `crates/nod-infrastructure/src/cache/{staging,upstream_http,peer_directory,iroh_peer,nix_export}.rs`, `crates/nod-infrastructure/src/store_path/*`, `crates/nod-infrastructure/src/node_protocol.rs`, `crates/nod-infrastructure/tests/cache_peer_integration.rs`, `crates/nod-testkit/tests/cache_peer_iroh.rs`, `tests/nixos/vm-cache-peer.nix`, `flake.nix` |
| Cache rollout seeding + Tier 1b peer cache (I10b2) | TTL-bound availability records with fail-closed expiry/clock-skew clamping and offline/revocation purge; coordinator worker snapshot hints and hint port; earlier-wave Tier 0 preference with bounded per-peer chunks/concurrency, deterministic load demotion/fallback to Tier 1b/Tier 2/upstream, rollback previous-generation Tier 0 then Tier 2; Tier 1b hard quota, LRU/FIFO eviction, no pins, active-read-safe eviction, startup/crash/temp/corruption cleanup, shared 2770/0660 permissions, namespace isolation, export/delete/rebuild hooks; authorized prefetch (store/Tier 1b) policy/approval/audit/event/usage metering with zero import for Tier 1b; CLI `cache prefetch`/status/peers; catalog `cache_prefetch`, schemas, strict config + NixOS module mirroring/assertions | `crates/nod-domain/src/cache/{peer,config}.rs`, `crates/nod-domain/src/coordinator.rs`, `crates/nod-application/src/cache_peer/*`, `crates/nod-application/src/operations/cache.rs`, `crates/nod-coordinator/src/worker.rs`, `crates/nod-coordinator/tests/cache_availability.rs`, `crates/nod-infrastructure/src/cache/{peer_cache,availability,runtime,peer_directory}.rs`, `crates/nod-infrastructure/tests/cache_peer_integration.rs`, `crates/nod-testkit/tests/cache_peer_iroh.rs`, `modules/nixos/default.nix`, `flake.nix` |
| Cache build-through + key lifecycle (I10c-1) | Policy-gated build-through config/allowlists/trusted builders (`exec.build` + `store.serve`) with bounded global/per-builder concurrency, rate limits, timeout, recursion/in-flight guard, negative cache TTL/size, disk preflight, zero-trust builder manifest/provenance/trust/revocation/closure/chunk/NAR verification, conflict guard, Tier 2 ingest/signing/usage/audit/events/metrics, status surface; generic signer lifecycle persistence (`<cache>/keys/<namespace>.json` 0660 public-only), primary/overlap rotation, retirement, fail-closed revocation before serve/import/build-through, non-leakage, atomic persistence; catalog `cache_keys`/`cache_key_rotate`/`cache_key_retire`/`cache_key_revoke`, CLI `cache keys`, `cache fetch --deriver`, strict config/NixOS module mirror, schemas | `crates/nod-domain/src/cache/{keys,build_through,config,model,peer}.rs`, `crates/nod-domain/src/{capability,event}.rs`, `crates/nod-domain/src/ports/{cache,cache_peer}.rs`, `crates/nod-application/src/cache.rs`, `crates/nod-application/src/cache_peer/{mod,fetch,build_through}.rs`, `crates/nod-application/src/operations/cache.rs`, `crates/nod-application/src/catalog.rs`, `crates/nod-infrastructure/src/cache/{signer,key_state,build_executor,iroh_peer,runtime,storage}.rs`, `crates/nod-infrastructure/tests/{cache_keys_integration,cache_peer_integration}.rs`, `crates/nod-testkit/tests/cache_peer_iroh.rs`, `tests/nixos/vm-cache-build.nix`, `tests/nixos/vm-cache.nix`, `modules/nixos/default.nix`, `flake.nix` |
| Cache object storage + scrub/repair + hardening (I10c-2) | Optional S3-compatible object backend behind the cache storage port: strict `[cache.storage]`/`[cache.storage.s3]` config with 0600 credential-file or env-var reference pairs (no inline secrets), shared local+S3 storage conformance, conditional PUT `If-None-Match: *`, ETag/size verification, retries/backoff on 408/429/5xx and transport/timeout, multipart upload with part retry/abort, bounded read-your-writes HEAD checks, typed auth/not-found/timeout/ETag/truncation/error mapping, deterministic offline S3 test server and integration push/verify/narinfo/variant/rebuild-index/fetch/HTTP serve; non-destructive `cache scrub` and destructive approval-gated `cache repair` (dry-run, manifest object rewrite from embedded index, corrupt variant removal, corrupt/manifest chunk quarantine, isolated orphan cleanup, unavailable-path delete/tombstone, metrics/events/usage/audit), periodic opt-in daemon scrub, strict `[cache.scrub]` config/NixOS module mirror; failure injection (write failure/no orphans, GC commit-before-delete failure, crash-before-commit TTL cleanup, disk-full/truncated NAR fail-closed, key-state save rollback), property/model/fuzz harness (FastCDC, manifest canonical sign/tamper, narinfo edges, NAR verify/scan/variant parity, index rebuild, upload/GC/pin state machines, key parsing, seeded parser/HTTP fuzz) | `crates/nod-domain/src/cache/{storage,scrub,config,model,event,capability}.rs`, `crates/nod-domain/src/ports/cache.rs`, `crates/nod-application/src/{cache.rs,operations/cache.rs,catalog.rs}`, `crates/nod-infrastructure/src/cache/{object_backend,s3_backend,storage,index,runtime,http}.rs`, `crates/nod-testkit/src/{s3_server,storage_conformance}.rs`, `crates/nod-testkit/tests/{storage_conformance,s3_cache_integration}.rs`, `crates/nod-infrastructure/tests/{cache_engine_integration,cache_failure_injection,cache_properties,cache_fuzz_harness}.rs`, `src/commands/{cache,cli_policy}.rs`, `modules/nixos/default.nix`, `flake.nix` |
| Multi-node cache fleet VM (I10c-2) | Four offline VMs over real `/nix/store` and Iroh: trusted builder (`exec.build` + `store.serve`), Tier 2 cache node (policy-gated build-through, prefetch, opt-in stock Nix HTTP, pins + closure-aware GC, scrub), target node and local self-hosted TLS relay; deterministic prefetch before rollout, build-through miss to trusted builder, pins/GC keeping pinned closures and removing unpinned build output, stock Nix `nix copy --from` with cache signature verification, direct reconnect fetch and offline cache fallback to Tier 0 builder, relay-only fetch with loopback-bound endpoints, bounded cleanup, no public relays/SSH | `tests/nixos/vm-cache-fleet.nix`, `flake.nix` |
| Source bundle verification | Git bundle import with correct/wrong expected commit and dirty destination refusal; local repository snapshot checks | `crates/nod-infrastructure/tests/property_source_bundle.rs`, `crates/nod-infrastructure/src/source.rs` tests |
| Day-0 ISO/image format handling (`nod iso --format`) | Strict lowercase format mapping (`iso` → `config.system.build.isoImage`, `raw-efi` → `config.system.build.raw`, `qcow2` → `config.system.build.qcow`), typed configuration refusal listing supported formats before Nix evaluation/build, CLI-to-builder option forwarding, and no `nix` process invoked for an unsupported format | `crates/nod-domain/src/provision.rs` tests, `crates/nod-infrastructure/src/provision/iso_builder.rs` tests, `src/commands/iso.rs` tests, `tests/cli_contract.rs` |
| Remote device enrollment (M2.2, ADR-092) | Signed schema-v1 token/request/response documents with domain separation and display rules, durable flock-serialized registry store and state machine (pending/active/rejected/expired/revoked/replaced, cleanup, caps, rate/nonce guards), coordinator `EnrollmentService` audit/events/metrics, seven catalog operations + CLI + MCP exposure (issue excluded) + exclusive 0600 `--token-out`, policy/approval enforcement, credential non-exposure scans, optional `remote-enrollment-v1` feature/boxed payloads/admission gate/one-exchange limited + retry-only full sessions, daemon handler/cleanup/metrics, sanitized token loaders, background device worker pending/status/console/journal/event flow, 30 s poll cap, retryable/terminal split, token metadata reload and active identity persistence, re-enrollment, loopback Iroh e2e and relay-only VM P0–P6 | `crates/nod-domain/src/enrollment/*`, `crates/nod-application/src/enrollment/service.rs`, `crates/nod-application/src/operations/enrollment.rs`, `crates/nod-infrastructure/src/state/enrollment_registry.rs`, `crates/nod-infrastructure/src/node_protocol.rs`, `crates/nod-node/src/daemon/enrollment_client.rs`, `crates/nod-testkit/tests/enrollment_e2e.rs`, `tests/nixos/vm-enrollment.nix`, `crates/nod-application/tests/enrollment_{service,operations}.rs`, `tests/enrollment_cli.rs`, `crates/nod-infrastructure/src/identity_store.rs`, `docs/reference/schemas/enrollment_*`, `docs/reference/schemas/protocol/enrollment_*` |
| Device profile module (M2.3, ADR-097) | Off-by-default pure NixOS `nod.deviceProfile` module mapping a fully qualified image (`image.name`), digest or in-store archive (`image.tag`, `image.digest`, `image.archive`), optional runtime-path `registryAuth`, non-secret `environment`/runtime `environmentFiles`, and `containers.<name>` (`command`, `entrypoint`, `ports`, named `volumes` under `stateDir`, numeric `user`, `network`, `restart`, `resources.memoryMiB`) to upstream `virtualisation.oci-containers` with Podman (`podman-<name>.service`); disabled host toplevel drv path equals module-disabled `disabledModules` baseline; enabled assertions/messages for container count/name, image name/digest/tag/archive rules, no `/nix/store` runtime paths or Nix path literal (`./pw` refused with `builtins.tryEval`), env key grammar, loopback-default bridge-only unique IPv4 ports (no firewall changes), unique absolute volume paths/names, stateDir rules and Podman-only backend; rendered fields/backend/login/restart (`mkOverride 90`, infinite retry + backoff fields, `never` no backoff)/tmpfiles/no extra firewall ports; archive mode `imageFile`/`pull = "never"`/`name:tag`; strict camelCase `DeviceProfileConfig` mirror shared with `tests/fixtures/device-profile.nod.json` (full round trip, unknown-field/bad-enum rejection, missing-field defaults); offline two-VM `vm-device-profile`: CNCF distribution TLS registry with test CA/runtime htpasswd, deterministic no-IFD OCI fixtures pushed via registry API, device firewall on/no nod daemon; boot without secrets fails login and retries without staying failed; runtime secrets start pinned v1 with uid 1000/64 MiB memory limit/1000:1000 volume files; other node reaches 0.0.0.0:8081 but not loopback 8080; `podman kill` restarts with persistent counter; tag move to v2 + local image removal still pulls pinned v1; v2 specialization updates while keeping data; registry stopped + switch back to booted v1 starts offline; archive specialization loads store archive offline; random secrets absent from journal/`systemctl show`/`/etc`; `/run/containers/0/auth.json` root-only 0600; nod package absent from closure | `modules/nixos/device-profile.nix`, `modules/nixos/default.nix`, `flake.nix` (module-eval fixtures and `vm-device-profile`), `tests/fixtures/device-profile.nod.json`, `tests/nixos/lib/oci-fixture.nix`, `tests/nixos/vm-device-profile.nix`, `crates/nod-domain/src/config.rs` tests |
| Device health, automatic local rollback, readable errors and offline catch-up (M2.4, ADR-098) | Device health contract `/etc/nod/health.json` (`nod-health/v1`, healthChecks values + origins) written for daemon + pull-enabled hosts; `nod.deviceProfile.containers.<name>.health.{enable,http,tcpPort,startupSecs,startTimeoutSecs}` maps `podman-<name>.service` to `requiredUnits`, HTTP/TCP probes, `settleSecs` (max enabled startup) and finite `TimeoutStartSec` at `mkOverride 90`; assertions name setting paths for HTTP/TCP needing a published port or `network="host"` and refusing `network="none"`; strict `HealthContract` parser; `HealthFinding`/origin-prefix lookup and summaries; `settle_verdict`/early failure/post-switch restart counter baseline helpers; local deployer settle sampling every 2 s with early required-unit-failed/counter-rise fail and final readiness; worker uses activation verdict (no second `exec.health`), `gitops.pull.local_rollback` capture/in-flight stages `activating→observing→rolling_back→done`, rollback once under deploy lock (`switch`/`test`) with operation id `gitops-permit:<id>:local-rollback`, actor chain/plan hash, `skipped`/`no_previous_closure`, `rollback_unhealthy`, bounded quarantine (16, `gitops.pull_closure_quarantined`), crash resume per stage, rollback permit no-op for already-running closure, v2 `pull-permits.json` compatibility, private `pull-local-rollback.json` schema 1 0600 fsync atomic store; `PullPermitExecutionRecord` findings/local_rollback, `PullPermitStatus` local_rollback, pull-status/daemon surfaces; event `pull_local_rollback`, audit `rollback`, metrics `nod_pull_local_rollbacks_total{outcome}`/`nod_pull_health_verdicts_total{verdict}` without host/closure labels and no container logs; pure `nod_domain::nix_diagnostics::classify` from real captured Nix assertion output + upstream option errors, `ErrorBody.setting`/`raw_detail` (last 16 KiB), CLI human setting/`--json` pointer; module-eval health assertions/origins/health.json/node.toml local_rollback; two-VM `vm-device-health-rollback` P1 waiting v1b healthy, P2 crash-loop `Degraded` automatic local rollback to v1b, HTTP serves v1b, volume counter data kept, finding names `nod.deviceProfile.containers.web`, trigger events/audit/status (with label-only metrics unit-tested), P3 re-delivery refused quarantined without activation, P4 HTTP-500 readiness failure finding `...health.http` and rollback, P5 blackhole/offline v4+v5 commits then reconnect activates only head v5 healthy with firewall on and no non-loopback listener | `modules/nixos/{default,device-profile}.nix`, `flake.nix`, `tests/fixtures/{device-profile.nod.json,nix-eval-assertion.txt}`, `crates/nod-domain/src/{health,local_rollback,nix_diagnostics,config,node_config,permit,event,control}.rs`, `crates/nod-domain/src/ports/local_rollback.rs`, `crates/nod-infrastructure/src/{health/probe,deployment/local_deployer,execution,state/local_rollback,config/toml_config}.rs`, `crates/nod-application/src/{pull,contract,protocol_error,operations/sync,context,use_cases/deploy_fleet}.rs`, `crates/nod-engine/src/wiring.rs`, `crates/nod-node/src/daemon/event_bus.rs`, `src/commands/{daemon,output,sync_status}.rs`, `tests/nixos/{lib/oci-fixture,vm-device-health-rollback}.nix`, schema snapshots |
| Base/runtime update path and boot assessment (DEC-4, ADR-099, unreleased) | Off-by-default `nod.bootAssessment` (default `config.nod.deviceImage.enable`) with options `enable`, `tries` (1..=10), `requiredUnits`, `settleSecs`, `timeoutSecs`, `panicRebootSecs`, `rebootOnFailure`, optional `watchdog.runtimeSecs` and `rebootAfterBootChange`; assertions require systemd-boot enabled, GRUB disabled and nixpkgs with `boot.loader.systemd-boot.bootCounting`/`preferred`; upstream boot counting, kernel `panic=<n>`/`boot.panic_on_fail`, `/etc/nod/boot-assessment.json` (`nod-boot-assessment/v1`), `nod-boot-check.service` before `boot-complete.target` (stable required units/restart counters, tries-left reboot vs exhausted exit 1) and `nod-boot-recover.service` `OnFailure=` of `nod-daemon` (tries remain or exhausted-with-fallback reboot, no blessed/no-fallback loop); `nod.deviceImage` `/etc/nod/device-layout.json` and pre-activation `gitops.pull_layout_incompatible`; bootspec `boot_change_pending`; opt-in `rebootAfterBootChange` `awaiting_reboot` → reboot → `boot_verified`/health/fallback; daemon startup reconciler classification (`Consistent`/`PendingBless`/`Fallback`/`Unknown`), fallback quarantine in existing `pull-local-rollback.json` (schema unchanged), new `private/boot-assessment.json` schema v1 (0600, bound 32, fsync + `.bak`), event `boot_fallback`, audit `rollback` reason `boot_fallback`, metric `nod_boot_fallback_total`, `exec.activate action=boot` profile rollback; additive pull-status `boot_assessment {state, boot_change_pending, last_outcome}`; errors `gitops.boot_assessment_state_invalid`/`gitops.pull_layout_incompatible`; compatibility promise N/N-1 coordinator/signer skew, additive protocol, rollback-safe state fixtures (`tests/fixtures/state-7.2.1/`, `tests/state_compat.rs`), option renames, layout v1 in-place/v2 new installs; two-VM `vm-base-update` P1 first boot/bless with `canTouchEfiVariables=false`, P2 v2 closure update/`boot_change_pending`/manual reboot/state preserved, P3 v3 initrd panic times 2 fallback to v2/quarantine/event/audit/status/profile moved back/re-delivery refused, P4 v4 broken nod live switch recovery + fallback, P5 v5 opt-in automatic reboot + `boot_verified` | `modules/nixos/{boot-assessment.nix,boot-check.sh,boot-recover.sh,default.nix,device-image.nix}`, `flake.nix`, `tests/boot-check-script.sh`, `tests/state_compat.rs`, `tests/fixtures/state-7.2.1/*`, `tests/nixos/vm-base-update.nix`, `crates/nod-domain/src/boot_assessment.rs`, `crates/nod-domain/src/ports/{boot_loader,boot_assessment}.rs`, `crates/nod-infrastructure/src/{boot_loader,state/boot_assessment,execution,deployment/local_deployer,state/local_rollback}.rs`, `crates/nod-application/src/{use_cases/boot_assessment,pull,operations/sync,context}.rs`, `crates/nod-node/src/daemon/{runtime,event_bus}.rs`, `crates/nod-engine/src/wiring.rs`, `src/commands/{sync_status,daemon,output}.rs`, `docs/operations/upgrade-path.md`, `docs/adr/099-device-base-and-runtime-update-path.md`, schema snapshots |
| Customer-held deployment authority (ADR-091, unreleased) | Opt-in `authority.kind = "customer_held"` strict config/module options and assertions (delivery coordinator id, 2..=16 authorization keys, `max_validity_days` 1..=365 default 30, `local_rollback` default true, coordinator-only `release_authorizations_dir`, closed-path exclusions/overlap checks, discovery null handling); canonical `ReleaseAuthorization`/builder-statement v1 documents, golden signing/domain vectors, BLAKE3 digest, strict two-stage parse/validation errors and stable `authorization.*` codes; optional `release-authorization-v1` feature and optional `GitOpsPermit.release_authorization` preserving v2 bytes; target acceptance order and persistence (authorization state before stripped permit queue, release ordering/replay/conflict/downgrade, target/closure/digest/action/binding/expiry/key-removal rechecks, rollback always refused, crash-point resumability); private fsync+atomic `release-authorizations.json` schema v1 with `.bak` never auto-used; bounded directory loader and coordinator authorization selection/attachment/no rollback permits; delivery/scheduling peer admission and refusal for other paths, read-only anchor union with explicit policy, authorization-key-only policy/trust/revocation signers with overlap/invalid checks, desired-state/lease recording without activation; exhaustive `InboundPath` closed gate before limited/main loop with build/unknown message refusal and stream close; local rollback on `Degraded` without coordinator contact with result/status/audit; catalog operations `release_authorization_status`/`release_authorization_verify`, CLI `nod authority status|verify|keygen|sign|statement-sign` (private keys never printed/persisted), MCP counts/read-only filtering, schema snapshots; two-VM `vm-authority` compromised-coordinator and offline local-rollback proof | `crates/nod-domain/src/release_authorization/{mod,tests}.rs`, `crates/nod-domain/src/ports/release_authorization.rs`, `crates/nod-domain/src/{node_config,errors,permit,event,audit,control,identity}.rs`, `crates/nod-protocol/src/{lib,messages,schemas}.rs`, `crates/nod-application/src/{release_authorization,remote_security,pull,context,operations/authority,catalog}.rs`, `crates/nod-application/src/use_cases/deploy_fleet.rs`, `crates/nod-infrastructure/src/{node_protocol,state/release_authorization,state/release_authorization_directory}.rs`, `src/commands/{authority,daemon}.rs`, `modules/nixos/default.nix`, `tests/{authority_cli,cli_contract,mcp_server,schema_snapshots}.rs`, `tests/nixos/vm-authority.nix`, `tests/fixtures/authority/*`, `crates/nod-coordinator/src/bin/nod-test-harness.rs`, `docs/reference/schemas/*` |
| Self-installing device image layout v1 (M2.1, ADR-096) | Off-by-default `nod.deviceImage` module; raw/qcow2 outputs with manifest `nod-image/v1` (public trust only) and `SHA256SUMS`; disabled host has no raw/qcow and unchanged toplevel; enabled payload defaults/assertions (layout ownership, labels, no nodeId, no secret paths in `/nix/store`, overwrite allow requires unattended); minimal installer closure/script, offline `nixos-install`, state machine (installed-same never writes, busy refusal, non-empty policy, interactive `erase <disk>`, partial-same retry), result line codes; strict `DeviceImageConfig` camelCase mirror and unknown-field rejection; `nod iso` hint for raw-efi/qcow2 failures when disabled without pre-build refusal; VM proof P1/P2a/P2b/P3/P4/P5 including image scan and unchanged-disk checks; M2.2 seed delivery reads `/nod-seed/enrollment.token` from the medium ESP, validates schema v1 batch/matching pin/expiry/fields (`seed-invalid` before writes), copies to `/var/lib/nod/private/enrollment.token` 0600 `nod:nod` after guard checks before installed marker, keeps medium seed; pure `--validate-seed` tests + seeded P1 | `modules/nixos/device-image.nix`, `modules/nixos/device-image/{installer.nix,nod-image-install.sh}`, `flake.nix` (`device-image-plan`, module-eval fixtures, `vm-image-install`), `tests/device-image-plan.sh`, `tests/nixos/vm-image-install.nix`, `crates/nod-domain/src/config.rs` tests, `src/commands/iso.rs` tests |
| Transport conformance | Identical suite over in-process, UDS, Iroh direct loopback, Iroh local self-hosted relay and TLS fallback; Iroh reconnect/limits/idle/relay outage/failover | `crates/nod-testkit/tests/transport_conformance.rs`, `iroh_transport.rs`, `tls_fallback_conformance.rs` |
| 2–3 nodes + coordinator over Iroh | Direct topology presence/heartbeat/desired-state offline queue/reconnect/fleet routing/lease conflict/stale epoch/revocation/default-deny/tenant isolation/audit; customer-gateway `coordinate.apply` topology; TLS fallback path; artifact/secret test ports | `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Reconnect / relay outage / failover | Iroh reconnect after close, idle timeout, local relay outage events/fail-closed, local relay failover; coordinator offline queue restart with new endpoint | `crates/nod-testkit/tests/iroh_transport.rs`, `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Policy/approvals/audit/revocation | Policy/approval/audit/revocation unit tests and property tests; VM daemon policy, approvals, agent auth, audit verification; coordinator revocation/tenant tests | `crates/nod-domain/tests/property_state_machines.rs`, `crates/nod-application/src/remote_security.rs` tests, `tests/nixos/vm-daemon.nix`, `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Evaluate-once / drift-only deployment | Build-free batched resolution, drift compares declared output with live closure, drift-only realization, one batch per builder group, placement cascade/precedence, bad-builder isolation, pre-activation failure without rollback, fail-fast before activation, healthy-vs-failed output validity | `crates/nod-application/src/use_cases/sync_inspect.rs`, `sync_reconciler.rs`, `deploy_fleet.rs`, `crates/nod-application/src/build_placement.rs`, `crates/nod-infrastructure/src/nix/cli_evaluator.rs`, `crates/nod-domain/src/closure.rs`, `crates/nod-application/src/pipeline/state_machine.rs` |
| GitOps runtime/workers/config/module/ownership (G1) | Runtime-only daemon starts without flake/GitOps lock/preflight and exposes optional status fields; pull-only and integration-only workers; runtime.lock/sync.lock independence; strict `[gitops]` validation/normalization (`targets=["all"]`, all/targets mutex, tag/role-only, build pool job selectors, pull actions, `desired.gitops`, pull authority/artifacts/capabilities, empty `[gitops]` invalid); node-config/CLI overlay; `--node-config`/`NOD_NODE_CONFIG`/`/etc/nod/node.toml`; integration loop independent + fresh integration ownership; module split (`nod.daemon` runtime, `node.gitops` 1:1, `integrations.reconcile`, assertions, unit ExecStart no GitOps flags, `desired.gitops` append, runtime-only/pull/integration-loop fixtures); ownership from `node.gitops`, normalized scope equality/overlap, runtime-only ignored, `ownership.scope_mismatch`/`ownership.overlap`, refreshed `daemon_ownership`; daemon runtime/control/ownership/CLI/module tests | `crates/nod-domain/src/{node_config,daemon_ownership,watch,sync,control,event}.rs`, `crates/nod-application/src/{operations/daemon,operations/sync}.rs`, `crates/nod-node/src/daemon/{runtime,ownership,event_bus}.rs`, `crates/nod-infrastructure/src/state/{runtime_lock,json_sync_state}.rs`, `src/{commands/daemon,commands/sync,config/options,main}.rs`, `modules/nixos/default.nix`, `flake.nix` module-eval fixtures, `tests/{daemon_control,daemon_cli,cli_contract}.rs` |
| Deterministic GitOps plan, source pinning and plan hash (G2) | Source snapshot from `nix flake metadata --json` (revision precedence/fallback `unpinned:<narHash\|path>`, pinned store path/checkout fallback, narHash digest); `GitOpsPlan` schema/fields (source, scope, targets/status/execution/candidates, build groups, distribution, waves, authority, plan hash); normalization/canonical `sha256:` hash order independence and sensitivity to source/closures/candidates/distribution/waves/scope/authority/revision; hash verification/approval binding before build/activation; preview never builds/activates/mutates state or integrates behind checkout; `fleet_plan`/`sync_plan`/`sync_apply` outputs and human rendering; deterministic previews; plan DTO schema snapshots | `crates/nod-domain/src/gitops.rs`, `crates/nod-infrastructure/src/nix/cli_evaluator.rs`, `crates/nod-application/src/{gitops_plan,use_cases/generate_plan,use_cases/sync_reconciler,operations/fleet,operations/sync,use_cases/sync_cycle}.rs`, `src/commands/{plan,sync,sync_status}.rs`, `docs/reference/schemas/{fleet_plan,sync_plan,sync_apply,sync_status}.output.json` |
| Builder pool placement, fan-out, source provisioning and store-closure distribution (G2) | `[gitops.build]` pool defaults/validation; pool eligibility (`exec.build` + `store.serve` + `[store.serve].enabled` + node identity/enabled Iroh); deterministic balanced round-robin assignment and deterministic build groups with ordered fallbacks; placement precedence (`--builder`/sync input builder > TOML/flake buildHost > pool > self > local), bad builder isolation; per-group batched `exec.build`, max_parallel semaphore, retry only failed targets on next candidate, drift-free skip; pinned source provisioning to builders over core `store.serve`/`store.pull` with trust verification; builder batch output closure provenance, publication TTL/accepted-output retention and output-path/builder-node/closure-digest verification; local/self closure verification through bound store distribution (`capability.precondition` unbound) and remote self-built target verification on the target; distribution order `target_existing`/`builder_store` direct vs `executor_pull_from_builder`+`executor_serve` fallback and typed trust/precondition refusal before activation; shared placement across build/switch/sync/deploy; VM five-node fan-out/fallback/direct-distribution/untrusted refusal | `crates/nod-application/src/{build_placement,execution,gitops_plan,use_cases/deploy_fleet,operations/fleet}.rs`, `crates/nod-infrastructure/src/{execution,nix/cli_evaluator}.rs`, `crates/nod-domain/src/{gitops,closure,plan,node_config}.rs`, `crates/nod-engine/src/wiring.rs`, `tests/nixos/vm-gitops-build.nix`, unit/mock tests in `build_placement.rs`, `execution.rs`, `deploy_fleet.rs`, `operations/fleet.rs` |
| Rollout state, authority, resume and federation (G3) | Shared `<state>/shared/gitops-rollout.json` schema v2/atomic 0660/validation; phases/host build states/pending permits/wave/build state plus host `current_closure_digest`/`current_store_sources` provenance carried only for an unchanged current closure, validated and exposed in sync status for rollback permit pre-population; authority epoch reuse only for matching incomplete same-revision/scope, otherwise next epoch; per-target permit sequence watermarks carried across rollouts/epochs; semantic `resumes_plan` matching (source/waves/targets/candidates/groups/distribution, ignoring moved progress), `RolloutResumed` + completed-host skip + build-result reuse + no duplicate activation; stale terminal `failed`/`aborted` rollout superseded by a clean no-change settled reconciliation with a fresh completed current-plan state/next epoch/sequence watermarks (unsettled/incomplete untouched, fast path bypassed); changed plan `RolloutReset`/`gitops.plan_changed`/aborted/refusal without mixing revisions; corrupt state `RolloutReset`/`gitops.rollout_state_invalid`/reset (preview no mutation); cross-scope/self `dependsOn` rejection `gitops.cross_scope_dependency`; disjoint federated controllers/ownership; self-scope worker; status/rollout fields, rollout events/counters | `crates/nod-domain/src/{rollout,gitops,daemon_ownership}.rs`, `crates/nod-application/src/{rollout,gitops_plan,use_cases/sync_reconciler,operations/fleet,operations/sync,use_cases/deploy_fleet}.rs`, `crates/nod-infrastructure/src/state/gitops_rollout.rs`, `crates/nod-node/src/daemon/{ownership,runtime,event_bus}.rs`, tests in `rollout.rs`, `sync_reconciler.rs`, `operations/fleet.rs`, `operations/sync.rs`, `event_bus.rs` |
| Signed pull permits and target pull execution (G3) | `[gitops.pull]` config/actions/authority/store-trust/capability validation (artifacts not required); optional `gitops-permit-v2` feature negotiation and typed unnegotiated/mismatched rejection; `GitOpsPermit`/`GitOpsPermitAck` fields/validation/`expected_closure_digest`/ordered `store_sources`/canonical Ed25519 sign/verify/tamper/expiry and protocol schema snapshots; target verification (runtime/action/signature/binding/peer/signer authority/target/duplicate/epoch/sequence/nonce replay) and private `pull-permits.json` schema v2 atomic queue/state/validation/higher-epoch pending drop; orphan `InProgress` capability journal recovery after daemon restart and safe idempotent permit replay against durable activation/rollback records; remote `exec.activate` transport-loss/timeout reconciliation via `exec.status` kind `activation`; pull worker sequence processing, `[store.trust]` source filtering/ordered fallback/policy-denial stop/`store.pull` acquisition/root+digest verification/idempotent activation skip/deploy lock/health/optional rollback closure preflight/rollback/result stages/events/audit actor `node:<signer>`; coordinator store-source preparation/direct+executor/earlier-wave fallback, signed permit send/persist/sent event, ack handling/duplicate reuse, status/current-closure/health polling/timeout, pre-activation vs activation failure/rollback permit populated from stored host provenance (empty/old-state fields skip optional preflight), offline retry newer epoch/sequence, unsupported protocol/target; `pull_status` catalog/CLI/MCP, `sync_status` rollout/pull, daemon `workers.pull`/`RuntimeSnapshot.pull`/permit counters/events; VM two-node pull policy denial/offline retry/store-closure trust/activation/health/persisted state/status | `crates/nod-domain/src/{permit,node_config,event,audit,control,ports/*}.rs`, `crates/nod-protocol/src/{lib,messages,schemas}.rs`, `crates/nod-application/src/{pull,remote_security,execution,rollout,operations/sync,use_cases/deploy_fleet}.rs`, `crates/nod-infrastructure/src/{node_protocol,execution,state/pull_permit}.rs`, `crates/nod-node/src/daemon/{runtime,event_bus}.rs`, `src/{commands/daemon,commands/sync_status,config/options,main}.rs`, `tests/nixos/vm-gitops-pull.nix`, `tests/{cli_contract,mcp_server,schema_snapshots}.rs`, `nod-protocol/tests/schema_snapshots.rs` |
| VM daemon | systemd unit, socket/state permissions, node key 0600, ready direct Iroh transport, no `openssh` in package closure, TLS fallback harness path, event journal/follow, control operations, policy/approvals/audit, reader/agent auth, drain | `tests/nixos/vm-daemon.nix` |
| VM fleet direct + relay + coordinator | Direct Iroh switch/rollback/lock (`host.busy`), local manual-TLS `iroh-relay` with loopback-bound endpoints forcing relay traffic, coordinator/gateway harness driving real target daemon desired-state authority | `tests/nixos/vm-fleet.nix` |
| VM enrollment | Two VMs (coordinator with enrollment daemon/registry, device with firewall enabled and no open ports, loopback-only relay transport): P0 legacy local `enrollment.token_file`, P1 single-device immediate activation with no token in journal, P2 batch pending display code/label match with console/journal/status/device-list and accept within 30 s, P3 single-token replay new key `token_exhausted`, P4 unknown-key heartbeat `session_limited` with unchanged registry bytes, P5 re-enrollment acceptance revokes old key and old-key handshake refused, P6 active device capability call refused by default-deny policy | `tests/nixos/vm-enrollment.nix`, `flake.nix` |
| VM artifacts | Real two-VM core store-path transfer over direct-only Iroh (`store-path-v1`), signed Nix key verification, GC root, idempotent replay, cache/artifacts disabled assertions | `tests/nixos/vm-artifacts.nix` |
| VM store path (slice 9) | Four-VM direct-only Iroh store-path suite with cache/artifacts disabled: cold and near-seeded delta pulls with source/destination byte metrics, trust/revocation denial, source offline/restart resume, source GC fallback to trusted earlier-wave peer, corrupt-source failover, target daemon restart, path conflict, >1 KiB closure under a 1 KiB `[artifacts].max_blob_bytes` limit, concurrent pulls, partly-GC'd rollback closure, target GC during pull and strict config rejection (small VM test configs set `[store.staging].min_free_bytes = 0` so the production 1 GiB reserve does not reject fixture disks; default/dual-filesystem preflight is unit/config-tested); optional >8 GiB heavy check under `legacyPackages` (9 GiB sparse path passed in 437.83 s, GC root and `nix-store --verify-path` verified) | `tests/nixos/vm-store-path.nix`, `tests/nixos/vm-store-path-heavy.nix`, `flake.nix` |
| VM gitops build | Five VMs (controller, two runtime-only builders, two runtime-only targets) over direct Iroh: deterministic pool plan (`build_groups`, ordered candidates, direct `builder_store` closure distribution, plan hash), pinned source provisioning to both builders, real batched `exec.build` fan-out, direct target `store.pull` distribution/activation, stopping primary builder retries only its target on the second builder, typed pre-activation refusal when store trust is removed; artifacts and cache disabled; no public relays/SSH | `tests/nixos/vm-gitops-build.nix`, `flake.nix` |
| Distributed build D0 (spike + ADR decisions) | Nix graph extraction surface (`nix derivation show -r`, `--store`), per-step local materialization proof with signed artifacts/iroh-blobs/GC roots, IFD/pure/impure/CA/dynamic/FOD/feature/multi-output classification, extraction/per-step/artifact overhead measurements, primitive validation (feature negotiation, message name conflict, signed permit pipeline, authority lease limits, policy/catalog/state/config gaps), ADR-080/081 decisions and binding brief refinements | `docs/performance/distributed-build-d0-spike.md`, `docs/adr/080-generic-build-graph-protocol-and-adapter-spi.md`, `docs/adr/081-distributed-build-leases-fencing-protocol-and-config.md` |
| Distributed build D1 (graph/plan/SPI + Nix adapter local) | Domain graph/step/action/evidence/error/plan/hash/state/lease/scheduler/verify primitives and clean Nix-free boundary; strict `[build]` config/role validation; Nix planner IFD (`allow-import-from-derivation=false`+`eval-cache=false`)/pure/impure/CA/dynamic/FOD/feature/multi-output classification and no-build planning; local Nix executor input materialisation/output export/evidence/GC-root lease release; verifier TrustedBuilder/ContentAddressed/RebuildVerify eligibility and canonical digest comparison; deterministic plan preview/fallback selection without builds/activation; local custom adapter proof | `crates/nod-domain/src/build/*`, `crates/nod-domain/src/ports/build.rs`, `crates/nod-application/src/build.rs`, `crates/nod-infrastructure/src/build/nix.rs`, `crates/nod-infrastructure/tests/build_distributed.rs`, `docs/spec/build-system-adapter-contract.spec.md` |
| Distributed build D2 (protocol, leases, worker, campaigns, CLI/catalog) | Optional `build-graph-v2` feature negotiation and typed mismatch refusal; schema-v2 signed canonical `build_lease`/`build_lease_ack`/`build_claim`/`build_progress`/`build_cancel`/`build_step_result`/`build_step_result_ack` messages + schema snapshots (distinct from legacy `build_request`/`build_result`), `BuildContentRef` inputs/evidence (`StoreClosure` native, `Artifact` opaque); builder role validation requires `store.serve`/`[store.serve].enabled`, identity/Iroh and not artifacts; builder worker admission (slots, disk preflight, quotas, duplicate/replay/fencing/cancel), writable private `build/state.json` schema v2, restart recovery/unacked resend, retained-output acknowledgements (`retain_outputs`) and accepted-output publication TTL, pull/claim loop; coordinator campaign state schema v2/atomic locks/scheduler/batching/failover/verified cache presence/signed cached evidence with legacy-unsigned rebuild/retry/resume/GC roots/store-closure input/output transfer + generic graph documents (typed `artifact.unavailable` for remote dispatch/transfer when disabled), local/self closure bound-service verification; events/audit/usage/metrics/status; six catalog operations + `nod build --distributed/--plan/--status/--cancel` + `--node-config` state binding; schedule/pending/clock-skew/fencing hardening | `crates/nod-domain/src/build/*`, `crates/nod-application/src/{build_campaign,build_worker,build_protocol,operations/build,catalog}.rs`, `crates/nod-protocol/src/messages.rs`, `crates/nod-infrastructure/src/{node_protocol.rs,build/*}`, `crates/nod-node/src/daemon/runtime.rs`, `crates/nod-infrastructure/tests/{build_distributed_d2,build_artifact_transfer,build_store_closure}.rs`, `tests/{cli_contract,mcp_server,schema_snapshots}.rs`, `docs/spec/distributed-build-core.spec.md` |
| GitOps distributed build integration (D3) | `[gitops.build].distributed` (`off` parity omission/hash, `auto` deterministic pre-build fallback limited to trusted-builder, `required` typed refusal, no verification downgrade), `verification` strict validation, candidate eligibility/pool selectors/local+remote platform rules, composite GitOps plan/hash with embedded per-target build plans, apply plan-hash/plan summary verification before build/transfer/activation, daemon-shared coordinator/claim/protocol composite handler, target G2/G3 distribution/pull-permit provenance, schema snapshots and module-eval fixtures | `crates/nod-application/src/{gitops_build,gitops_plan,operations/fleet,use_cases/*}.rs`, `crates/nod-domain/src/{gitops.rs,node_config.rs}`, `crates/nod-node/src/daemon/runtime.rs`, `crates/nod-engine/src/wiring.rs`, `tests/nixos/vm-gitops-distributed.nix`, `docs/spec/gitops-distributed-build.spec.md` |
| RebuildVerify independent rebuild verification (D3) | Explicit adapter/step metadata (`comparable`/`content_addressed`, Nix `rebuild_verify_names` opt-in, FOD `ContentAddressed`, never inferred), canonical NAR/content digest comparison (never timestamped manifest_hash), two distinct eligible builders per step, second attempt alone excluding first/tried builders, remote store-closure digest/NAR streaming verification without trusting same-path local store or importing, `StepRebuildPending`/`RebuildVerifyRecord`/`StepRebuildVerified`, mismatch/tamper/missing metadata/second-builder missing typed failure/quarantine/no activation, resume validation, artifacts-disabled closure flow, D4 property/corruption/VM coverage | `crates/nod-domain/src/build/{verify,state,descriptor}.rs`, `crates/nod-domain/tests/build_hardening_properties.rs`, `crates/nod-application/src/{build_campaign,build_worker,gitops_build}.rs`, `crates/nod-infrastructure/src/build/{nix,remote_transfer}.rs`, `crates/nod-infrastructure/tests/{build_distributed_d2,build_distributed,build_hardening,build_store_closure}.rs`, `tests/nixos/vm-gitops-distributed.nix`, `docs/spec/build-rebuild-verification.spec.md` |
| Builder federation and shared builders (D3) | Explicit `[build].coordinator_quotas` grants/keys (`node:<hex>`/`authority:`/id), fail-closed ungranted coordinator, authoritative local admission order (auth/peer/policy/disk/state/quota/global slots), one-slot idle-coordinator fairness reservation, no double booking/oversubscription, slot accounting from persisted lease state across crash/recovery, early `execute_lease` failure persists signed terminal failed results and releases builder slots/per-coordinator quota instead of leaking an active lease (`builder_execute_lease_early_failure_releases_slot_and_quota`), campaign authority epoch/sequence/fencing isolation, shared capacity without rollout authority, events/audit/usage/metrics, two-GitOps-controller real-Nix VM proof | `crates/nod-domain/src/build/{config,builder_state,state,lease}.rs`, `crates/nod-application/src/{build_worker,build_campaign,governance}.rs`, `crates/nod-infrastructure/tests/{build_distributed_d2,build_hardening}.rs`, `crates/nod-domain/tests/build_hardening_properties.rs`, `tests/nixos/vm-gitops-federation.nix`, `docs/spec/build-federation-and-shared-builders.spec.md` |
| Distributed build D4 (hardening, agnosticism, benchmarks) | Failure-injection/crash-consistency matrix: corrupt/truncated/wrong-schema/unknown-field campaign+builder state rejection, coordinator crash/resume + takeover races, builder restart recovery + unacked resend, write-ahead save-failure rollback, duplicate/lost results, cancel/transport failures, policy reload denial, input/output corruption, publish/fetch/verifier failures, disk-full/quota/GC-root/transport failures, wrong-peer/wrong-target admission; campaign retention pruning on new campaign creation (`campaign_retention_prunes_only_expired_terminal_states`, `campaign_retention_skips_locked_campaigns`, `campaign_retention_runs_automatically_on_new_campaign_creation_only`: terminal states strictly older than window, active/recent/boundary/missing-timestamp/future/locked/current-id retained fail-closed, idempotent already-deleted handling, cleanup error logged without blocking start, never on resume/status/tick); domain model properties (scheduler/dependency/batching, candidate fairness/retry/fallback, plan/graph normalization/tamper, campaign crash/fencing, builder replay/fencing, rebuild comparison/quarantine); protocol codec/fuzz/frame/feature hardening; second non-Nix adapter end-to-end proof + vendor-isolation guard (core modules and manifests); ignored release benchmark baseline (campaign scaling/batching/cache presence, scheduler/hash, protocol message, local artifact/GC-root, real Nix planner/local execution) | `crates/nod-infrastructure/tests/{build_hardening,build_adapter_agnosticism,build_benchmark}.rs`, `crates/nod-infrastructure/tests/build_distributed_d2.rs`, `crates/nod-infrastructure/tests/build_support/mod.rs`, `crates/nod-domain/tests/build_hardening_properties.rs`, `crates/nod-protocol/tests/build_protocol_hardening.rs`, `crates/nod-infrastructure/src/node_protocol.rs`, `docs/performance/distributed-build-benchmark.md` |
| VM gitops distributed | Five VMs (GitOps controller daemon, two distributed builders, capability target, pull-permit target) over direct-only Iroh: daemon-managed central coordinator campaign with real Nix derivation DAG fan-out across both builders, core store-path closure transfer for inputs/outputs (generic artifacts enabled only for graph docs with a 16 KiB blob cap; targets have artifacts disabled), capability + signed pull-permit target distribution/rollout, offline builder failover, controller restart/resume of persisted campaign, explicit-opt-in real Nix `RebuildVerify` mismatch refusal without activation, deterministic auto-fallback preview + required typed refusal, policy denial without activation, no public relays/SSH/TCP listener | `tests/nixos/vm-gitops-distributed.nix`, `flake.nix` |
| VM gitops federation | Four VMs (two independent GitOps controller daemons on one host, one explicit shared distributed builder, two capability targets) over direct-only Iroh: both coordinators run real Nix builds concurrently under explicit per-coordinator one-slot grants and two global slots, reject quota overcommit without double booking, record both coordinator identities/refusals in builder state/metrics, and roll out separate target revisions; no public relays/SSH/TCP listener | `tests/nixos/vm-gitops-federation.nix`, `flake.nix` |
| VM gitops pull | Two VMs (controller CLI node, runtime-only target) over direct Iroh: offline permit delivery failure with persisted failed rollout and no activation; target policy denial fails at stage `policy` without activation; allowed retry with newer epoch/sequence transfers/verifies the store closure through controller core store-path serving, activates locally under deploy lock, health polling completes, persisted rollout/target pull state/host targets, daemon `workers.pull`/`RuntimeSnapshot.pull`, cache/artifacts disabled assertions; no public relays/SSH | `tests/nixos/vm-gitops-pull.nix`, `flake.nix` |
| VM cache | Three VMs: nod cache daemon over opt-in HTTP, stock Nix `nix copy --to/--from`, `nix build --substituters`, server/cache signing keys + trusted-public-keys, zstd/none variants, netrc basic/bearer auth scope, errors/409/404/401/403/Range/HEAD, file permissions/cleanup, CLI status/verify/pin/gc dry-run, audit log; real signing-key rotation overlap signs with old+new and reports both Sigs, real Nix verifies the new trusted key, retirement removes old rewritten Sig, revocation returns HTTP 403 for stored signed paths and rejects new signed CLI pushes fail-closed | `tests/nixos/vm-cache.nix`, `flake.nix` |
| VM cache peer | Three VMs over direct Iroh: real `/nix/store` Tier 0 serving from source/peer, on-demand fetch/import and local-store skip, GC-root lease survives `nix-store --gc` during active export then releases (source GC collects; target persistent root survives target GC), no persistent duplicate chunks/staging returns to zero, corrupt Tier 2 peer cache rejected with explicit upstream HTTP fallback, trusted peer without namespace grant default-denied, stock Nix HTTP cache frontend unaffected, persisted peer metrics/CLI `cache peers` | `tests/nixos/vm-cache-peer.nix`, `flake.nix` |
| VM cache rollout | Four VMs over direct-only Iroh (`canary`/`cache`/`tier2`/`target`): real `/nix/store` canary Tier 0, coordinator-snapshot presence hints drive earlier-wave wave-2 Tier 0 preference (`wave_seeding_hits`/10000 bps) and previous-generation rollback Tier 0 then Tier 2 fallback after `nix-store --gc`; Tier 1b prefetch serves a target without importing on the cache node, then hard-quota eviction triggers Tier 2 fallback, oversize quota rejection fail-closed, no pins, zero Tier 2/staging duplicate bytes, stock opt-in HTTP frontend unaffected, no public relays | `tests/nixos/vm-cache-rollout.nix`, `flake.nix` |
| VM cache build | Three VMs over direct-only Iroh: real Nix derivation built on a trusted builder through the `exec.build` capability with explicit builder daemon policy, cache node Tier 2 miss (target `cache fetch --deriver`) triggers build-through, fetches authorized Tier 0 output, verifies/ingests in Tier 2 and serves the target without importing on the cache node; stock opt-in HTTP frontend stays unaffected and a real stock Nix copy verifies the server signature for the built output; trusted-builder identity mismatch is refused before caching anything; bounded cleanup, no SSH/relays | `tests/nixos/vm-cache-build.nix`, `flake.nix` |
| Module/package checks | `providers`, `module-eval` (runtime daemon flags, runtime-only/pull/integration-loop fixtures, builder node `nod.node.build` mirror + appended `build.execute`/`store.serve`/`store.pull` capabilities + render validation with artifacts disabled/not required, distributed GitOps controller fixture, non-participating runtime node without build fields, invalid no-adapter/store-serve/distributed-without-build/verification-without-distributed assertions, node config including `[store]`/store.serve/trust/limits (spool/plan caps and aligned max_chunks)/transfer/staging/cleanup, peers `store_serve`, generic-only `[artifacts]` with retired fields rejected, `[gitops]`/build/pull, relay TLS roots/audit forwarding/cache options, assertions for package/state-dir/GitOps/provider paths/pull authority and identity/Iroh for `store.pull`/target pulls/builders/`build.execute` nodes; plus `device-image-plan`, `intent-loader`, `boot-check-script`, the M2.1 device-image module-eval fixtures/assertions, the M2.2 enrollment fixtures/assertions, the M2.3 device-profile fixtures/assertions, the M2.4 health fixtures/assertions, the ADR-091 customer-held authority fixtures/assertions, the ADR-099 boot-assessment fixtures/assertions and 20 VM checks (`vm-daemon`, `vm-image-install`, `vm-fleet`, `vm-enrollment`, `vm-device-profile`, `vm-config-intents`, `vm-device-health-rollback`, `vm-base-update`, `vm-authority`, `vm-gitops-build`, `vm-gitops-pull`, `vm-gitops-distributed`, `vm-gitops-federation`, `vm-store-path`, `vm-artifacts`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`, `vm-cache-fleet`) — 25 flake checks total at the ADR-099 implementation head (21 at the ADR-091 head; 20 at M2.4; 19 at M2.3; 18 at M2.2; 15 at 7.2.1) | `flake.nix`, `modules/nixos/device-image.nix`, `modules/nixos/device-profile.nix`, `modules/nixos/boot-assessment.nix`, `modules/nixos/device-image/*`, `tests/device-image-plan.sh`, `tests/boot-check-script.sh`, `tests/nixos/vm-image-install.nix`, `tests/nixos/vm-device-profile.nix`, `tests/nixos/vm-base-update.nix`, `tests/nixos/*.nix` |
| CLI/daemon/MCP GitOps status | Catalog 60 operations (59 MCP tools, 30 read-only incl. `pull_status` and read-only `build_*` inspection, 18 streaming incl. `build_plan`, plus `store_pull`/`store_serve` path-wise schemas), `sync --node-config`/`pull-status` classification, `fleet_plan`/`sync_plan`/`sync_apply`/`sync_rollback` `gitops_plan`+`plan_hash`, `nod store pull|serve` CLI/config validation and strict retired flags, daemon status/rollout/pull/build snapshot and JSON+Prometheus metrics counters/events (permit/rollout/build counters asserted as `nod_*_total` with TYPE lines; `store_distribution` JSON snapshot), ownership CLI report, runtime-only/pull/integration-only daemon startup and refusal cleanup, CLI node-config state binding; schema snapshots (main + protocol including build `*_input/output`, store pull/serve schemas and `store-path-v1`/`build-graph-v2`/`gitops-permit-v2` protocol schemas) | `tests/{cli_contract,daemon_cli,daemon_control,mcp_server,schema_snapshots,store_path_cli}.rs`, `crates/nod-protocol/tests/schema_snapshots.rs`, `src/commands/{cli_policy,sync_status,daemon,mcp,build,artifacts}.rs` |
| Store-path hardening (slice 9 + security/review follow-ups) | Seeded malformed closure/manifest/protocol/NAR/base64 parsers, duplicate/overlap/gap chunks/pages, bounds, truncation, chunk hash/length validation, strict CA derivation/NAR-hash/content-proof validation, source identity-lifecycle checks, staging percent quota/reservations/refcount/crash recovery and cross-process `.lock` non-destructive cleanup, published lock/merge/reconcile, GC export/import-window hooks, journal cancel/failure replay + idempotency key/pipe/path rejection/hashed ids, bounded parallel path-level pull scheduling (deterministic Kosaraju SCC ordering, dependency/chain ordering, sequential cycle groups with parallel resumes, instrumented in-flight manifest bound, parallel fallback/quarantine/failure/cancel, report equality, concurrent same-root/shared-path pulls), disk-backed verified closure spool with offset/state/count/ready/edge indexes and spool/plan metadata limits, streaming validation/final closure verification (local closure equality checks NAR hash/size, references and CA; optional Nix DB `deriver` provenance `unknown-deriver` or different recorded deriver is accepted; real NAR/reference/CA conflicts remain `store.path.conflict`; manifest local-metadata matching applies the same rule), external edge sorting, synthetic 100,000-entry deep-chain + wide-DAG + cycle planning/memory test, published-root lifecycle, stale source fallback, shared per-path export cache, 30s stream write timeout and active-connection/stale-retry transport tests, bounded denial events/global rate accounting, real-Iroh grants/trust/wrong-ticket/corrupt/offline/drop-mid-chunk resume/concurrent pulls, daemon-routed `store.serve`/`store.pull` + publication reload/periodic maintenance + CLI cancellation/replay/leak checks, retained RebuildVerify output acknowledgements/accepted-output publication retention, signed cached-output evidence/legacy unsigned rebuild, local/self closure bound-service checks, build content-ref encoding/cached-output properties, real-Nix symlink/executable/multi-ref/non-UTF-8 fixture | `crates/nod-application/src/store_path/{plan,verify,pull}.rs`, `crates/nod-infrastructure/tests/{store_path_failure_injection,store_path_primitives,build_artifact_transfer,build_store_closure,build_distributed}.rs`, `crates/nod-application/tests/store_path_service.rs`, `crates/nod-domain/tests/{store_path_properties,build_hardening_properties}.rs`, `crates/nod-testkit/tests/store_path_iroh.rs`, `crates/nod-application/src/execution.rs` tests, `crates/nod-domain/src/store_path/*` tests, `crates/nod-infrastructure/src/store_path/staging.rs` tests, `tests/store_path_cli.rs`, `crates/nod-infrastructure/src/transport/iroh.rs` tests |
| Integration declarations, provider protocol v2 and rollout-coupled concurrent workers (7.0.0, ADR-088/089) | `.nod.toml`/flake `integrations` with legacy `providers` rejected (error naming `integrations`), `services.nod.integrations` NixOS module (`provider` package `meta.mainProgram`/PATH, `dependsOn` unknown/cycle validation at Nix eval and Rust load, `environmentFiles`/`env_files`, file-backed desired/env preStart checks and closure), node config `[integrations] reconcile`/`max_parallel` split from `[providers]` adapter runners, `failure_policy`/`runs_on` placement, protocol v2 `PROTOCOL_VERSION = 2` `kinds` descriptors with attribute schemas and strict manifest/handshake equality, core desired validation (duplicates, resources/absent conflicts, declared kinds, path-qualified schema errors, derived post-expansion), kind-aware apply results and expected-state `conflict` checks, integration-name keyed ownership/locks/rollback plans under `shared/integrations/` with legacy `shared/providers/` read/migration and duplicate ownership rejection, allowlisted `env_files` parsing/missing-var refusal/no secret logging, `nod integration status|plan|apply|rollback|adopt|check` + `provider list|inspect|schema|test` CLI, `integration_*`/`integration_check` catalog/MCP operations, revision-pinned GitOps integration snapshots, concurrent daemon integration workers (`max_parallel` default 2, 1..=16) with reload/pause/drain/shutdown behavior, deterministic sorted before/after-host rollout graph nodes with abort/continue policies, schema-3 rollout state integration node states and dry-run previews | `crates/nod-domain/src/{integration,integration_revision,node_config}.rs`, `crates/nod-application/src/{use_cases/integration_execution,use_cases/sync_reconciler,operations/integration,catalog}.rs`, `crates/nod-infrastructure/src/{storage/integration_state,storage/integration_revisions,provider/,nix/cli_evaluator}.rs`, `src/commands/{integration_reconcile,cli_policy}.rs`, `providers/`, `modules/nixos/{default,fleet}.nix`, `tests/{integration_contract,mcp_server,schema_snapshots}.rs` |
| Integration rollout coupling, revision-convergent rollback and sync rollback (Phase B2, ADR-089) | Verified declaration history `<name>.revisions.json` schema v1 bounded 20 (no secret values), verified-apply predicate, convergence rollback with target policy/protect/max_deletions and legacy inverse-plan fallback, state/history unchanged on refusal/failure/missing env, rollout auto-rollback reverse order with `rolled_back`/`failed` and `auto_rollback=false` reporting, `SyncState` schema v3 verified history (schema 2->3 load/save, bounded 20, rollback pop), `sync_rollback` catalog/MCP/CLI with plan/approval/audit, target availability/signature policy refusal, Git-pinned target source snapshot, before/after integration graph and dry-run preview, package-provider PATH/preStart closure fixture and runsOn placement, Nixfiles single-writer Authentik migration (runsOn, `/var/lib/nod` state, 300 s timer) | `crates/nod-domain/src/{integration_revision,sync}.rs`, `crates/nod-infrastructure/src/{storage/integration_revisions,storage/integration_state,state/json_sync_state,nix/cli_evaluator}.rs`, `crates/nod-application/src/{use_cases/integration_execution,use_cases/sync_reconciler,operations/integration,operations/sync}.rs`, `src/commands/{sync,integration_reconcile,sync_status,cli_policy}.rs`, `modules/nixos/fleet.nix`, `flake.nix`, `tests/{integration_contract,cli_contract,mcp_server,schema_snapshots}.rs` |
| Node protocol active-stream idle accounting (7.1.0) | `ConnectionPort::active_streams()` default 0; Iroh/UDS/in-process/TLS connections count active streams in both directions; the node-protocol server connection accept loop stays alive while server-accepted streams exist or `active_streams() > 0`, keeps accepting reverse streams on a reused shared bidirectional connection during long outbound operations (`store.pull`), still reaps completely idle connections after the 10 s timeout and explicitly closes them; regression tests cover long active operation with progress beyond idle timeout while accepting reverse streams on reused connection, idle reaping and dead-peer failure; fixes `peer closed the operation stream before a terminal result` on first large closure pulls | `crates/nod-domain/src/ports/transport.rs`, `crates/nod-infrastructure/src/node_protocol.rs`, `crates/nod-infrastructure/src/transport/{iroh,memory,tls,uds}.rs` |
| Availability-aware GitOps fleet verification and late intermittent-host catch-up (7.1.0, ADR-090) | `HostAvailability` (`always-on` default, `intermittent`) in NixOS `options.nod.availability`, flake `config.nod.availability`, and `.nod.toml` `[hosts.<name>] availability` applied through one shared discovery helper on sync/reconciler, rollback, `sync status --drift` and startup self-check (ADR-004 cascade, no fleet default); verification excuses offline/missing intermittent hosts but always-on offline/missing/misconfigured/stale/unhealthy and any observed defect block; `gone_after_secs` retired from verification and rollback verification (status label/probe backoff only); fleet-settled applied semantics with absent intermittent pending and always-on/misconfigured blocking; fast-path probe of offline intermittent hosts and refresh/advance when due; late intermittent catch-up preserving completed rollout phase/plan/plan_hash/authority epoch/host entries without re-running before/after integration phases, without rewinding verified history or rolling back always-on hosts, failed catch-up retry marker, pull-executed no-record one-retry `gitops.permit_stale_sequence` caveat; `sync status` availability/pending fields and schema snapshots; integration snapshot stays gated on `last_verified_rev` and advances with absent intermittent clients | `crates/nod-domain/src/{config,host,sync}.rs`, `crates/nod-application/src/operations/sync.rs`, `crates/nod-application/src/use_cases/{host_discovery,sync_reconciler,sync_status,self_check,sync_cycle}.rs`, `crates/nod-infrastructure/src/{config/toml_config,nix/cli_evaluator}.rs`, `crates/nod-node/src/daemon/runtime.rs`, `modules/nixos/default.nix`, `src/commands/sync_status.rs`, `tests/{cli_contract,mcp_server,schema_snapshots}.rs`, `docs/reference/schemas/*`, `docs/adr/090-availability-aware-fleet-verification-and-late-host-convergence.md`, `docs/spec/{health-verdicts,gitops-rollout-state-and-authority,gitops-v2-model-and-plan}.spec.md` |
| CLI lazy Iroh endpoint graceful shutdown (7.2.0) | One-shot CLI commands using the lazy outbound `IrohRemoteNodePort` endpoint explicitly close it via `Endpoint::close` before exit, draining Iroh connections and actors instead of dropping the endpoint and emitting `Endpoint dropped without calling Endpoint::close. Aborting ungracefully.` stderr; shared daemon and serving-runtime endpoints remain runtime-owned and closed by their runtimes; graceful shutdown lifecycle tests cover one-shot CLI commands with and without lazy endpoint use | `crates/nod-domain/src/ports/{mod,shutdown}.rs`, `crates/nod-engine/src/wiring.rs`, `crates/nod-infrastructure/src/{node_protocol,transport/iroh}.rs`, `src/main.rs`, `src/commands/{cli_policy,mcp}.rs`, `tests/cli_shutdown.rs` |
| Standalone serving endpoint port range and in-band ticket addressing (7.2.0, ADR-093) | `IrohPortPolicy` roles (`Fixed` daemon no fallback, `Ephemeral` lazy client, `FirstFreeInRange` bounded standalone serving range); `transport.iroh.standalone_port_range` (TOML) / `standalonePortRange` (NixOS/JSON) strict config validation (start>=1, end<=65535, start<=end, max 16 ports, no overlap non-zero `port`, default unset preserving fixed behavior), NixOS module projection and eval assertions, schema snapshot; range binding tries ports ascending, retries only `AddrInUse`, dual-stack candidate atomic retry, fresh endpoint per attempt/no socket leak, non-AddrInUse fail-fast, typed `StandalonePortsExhausted { bind_address, range, tried }`, ticket advertises actual bound port; shared `bind_standalone_serving_transport` helper used by `production_with_node_config_and_artifacts` (one shared endpoint + union ALPNs across artifacts/store-path/node-protocol), `start_store_path_runtime`, `RuntimeArtifacts::start_standalone_iroh` and standalone cache runtime; artifact/store `local_ticket`, `StoreClosureRef.source_ticket`, `StoreClosureSource`/pull-permit sources use actual range ticket; self/earlier-wave inventory `peerEndpoint` excluded from sources; runtime-owned endpoint shutdown vs lazy-client shutdown; real-Iroh range store pull and artifact graph transfer e2e | `crates/nod-domain/src/{node_config,ports/transport}.rs`, `crates/nod-infrastructure/src/{transport/iroh,artifacts/runtime}.rs`, `crates/nod-engine/src/wiring.rs`, `crates/nod-node/src/daemon/transports.rs`, `crates/nod-application/src/{gitops_plan,execution}.rs`, `src/commands/cache.rs`, `modules/nixos/default.nix`, `flake.nix`, `tests/schema_snapshots.rs`, `docs/reference/schemas/node-config.schema.json`, `crates/nod-testkit/tests/store_path_iroh.rs`, `crates/nod-infrastructure/tests/build_artifact_transfer.rs` |
| Iroh connection cache and relay-safe auxiliary endpoints (7.2.1) | Outbound cache keyed by canonical sorted/deduplicated dial target (id + address set) with a separate identity-only inbound slot; same-node-id daemon fixed and standalone range endpoints keep separate connections routed to the right endpoint while identical tickets reuse; bounded direct-only auxiliary endpoints (relay disabled, no discovery/accept loop/protocol handlers/watchers, cap 32, last-lease close, targeted/identity eviction, transport close, fresh reconnect after evict); conflicting relay-only targets typed rejected or primary single-endpoint fallback, relay_only transport rejects direct conflicts; target-specific `has_live_connection_to`/`evict_connection_to` used by node-protocol/store-path reuse retry; local-relay regression shows primary remains relay-reachable/serving; same-identity serving relay limitation documented (Iroh one active relay endpoint per identity); real-Iroh pull-permit range-ticket e2e test (recording deployer, not full SyncReconciler loop); configured-relay tickets advertise configured relay URLs before online and committed primary routes keep exact dial targets; mixed relay+direct ticket dialed after inbound stays on the primary endpoint (transport unit test and `iroh_transport` ticket-contents test) | `crates/nod-infrastructure/src/transport/iroh.rs`, `crates/nod-infrastructure/src/{node_protocol,store_path/iroh_client}.rs`, `crates/nod-engine/src/wiring.rs`, `crates/nod-testkit/tests/iroh_transport.rs` |
| One-shot Iroh client port isolation, typed bind conflicts, sync status detail and git PATH diagnostics (7.1.1) | `IrohBindOptions::ephemeral_port` used by lazy outbound-only `IrohRemoteNodePort` clients (preserving bind IP, IPv4/IPv6 family, relay mode, discovery and node identity) so one-shot CLI operations (`nod sync status --all --drift`) do not collide with a local daemon's fixed serving port; serving runtimes (daemon, CLI artifact/store-path serving) keep the configured fixed port and return a typed actionable `AddressInUse` config error naming address/port with remediation and no silent fallback; `SyncHostStatus.detail` defaulted `Option<String>` populated from reachability verdicts (`Unreachable`, `Misconfigured`, `Deferred` -> `deferred: ...`) and rendered by `nod sync status --drift` while `error` remains declared-closure failure and JSON remains backward compatible; `--drift` help states it never builds; Git adapter maps missing `git` (`ErrorKind::NotFound`) to a config error naming `git` and PATH remediation instead of raw internal error; schema snapshot updated for additive `detail` field, no config schema change | `crates/nod-domain/src/{ports/transport,sync}.rs`, `crates/nod-engine/src/wiring.rs`, `crates/nod-infrastructure/src/{artifacts/runtime,node_protocol,transport/iroh,git/cli_git}.rs`, `crates/nod-application/src/{operations/sync,use_cases/sync_status}.rs`, `src/commands/sync_status.rs`, `src/config/options.rs`, `tests/schema_snapshots.rs`, `docs/reference/schemas/sync_status.output.json`, `crates/nod-testkit/tests/{iroh_transport,transport_conformance}.rs` |
| Restart-safe activation, rollback, journal recovery and stale rollout reconciliation (6.0.2) | Durable `/run/nod/activation.json` records and detached transient-unit wrapper owning `/run/nod/deploy.lock`; caller abort/daemon restart with activation unit still succeeding, resumed wait without double activation, idempotent completed record/current-closure skip, stale-launch detection, profile/current-system consistency for real NixOS switch (profile-only boot, generic exit-based), profile split repair, genuine non-zero switch failure typed error + rollback consistency, detached idempotent rollback, numeric generation selection with duplicate targets and split profile/current older-generation selection; orphaned `InProgress` capability journal recovery; remote activation unknown-outcome reconciliation success/failure/typed-not-reconciled; stale failed/aborted rollout supersession and incomplete-rollout preservation tests | `crates/nod-infrastructure/src/deployment/{activation_record,local_deployer,rollback}.rs`, `crates/nod-infrastructure/src/execution.rs`, `crates/nod-application/src/execution.rs`, `crates/nod-application/src/use_cases/sync_reconciler.rs`, `crates/nod-domain/src/idempotency.rs` tests, `crates/nod-domain/src/ports/deployer.rs` |
| Failed `store.pull` journal retry under the same key (6.0.3, ADR-086) | Domain `OperationJournal::restart_failed` Failed->InProgress only: clears result/error, refreshes recorded/expires timestamps, preserves operation id/key/peer/capability, no duplicate entry, typed errors for Completed/Cancelled/InProgress/unknown; inner `StoreDistributionService::begin_pull` reopens failed duplicate under the journal lock and re-executes with staging resume/cleanup (deterministic `gitops-deploy:<host>:<path_token>:<digest16>:<sources>` disk-preflight failure then retry imports/succeeds, completed replay `idempotent_replay=true` without refetch, cancelled replay, live busy/stale resume); outer `LocalCapabilityHandler::begin_journal` reopens failed `store.pull` capability records only, re-executes through `execute_inner` with policy re-check, preserves completed replay and fail-closed `capability.idempotency_replay_failed` for other capabilities; deployment retry reuses the same deterministic `gitops-deploy:target:...` key after a failed pull and executor-local retry reuses the same deterministic `store_pull_local:...` operation id plus `...:local-request` idempotency key | `crates/nod-domain/src/idempotency.rs` tests, `crates/nod-application/src/store_path/pull.rs`, `crates/nod-application/tests/store_path_service.rs`, `crates/nod-infrastructure/src/execution.rs` tests, `crates/nod-application/src/execution.rs` tests |
| Performance | Ignored baselines for transport latency/throughput, streams, coordinator operations, audit/policy overhead, large blob transfer and RSS; cache benchmark suite for cold/warm large push/pull, duplicate dedup ratio, many small paths, reference closure fetch, concurrent clients, RSS and loopback HTTP variant serving vs native chunk fetch; Iroh direct vs local-relay Tier 0 fetch; store-path real-Iroh benchmark (1000-path cold vs near-seeded delta, many small paths, 100 MiB single path, chunk bounds, independent-fanout path bounds 391.8 ms vs 245.3 ms / 1.60× at `max_parallel_paths` 1 vs 8, resume after drop, direct vs local relay, real Nix 100 MiB export/import cost); distributed build release benchmark baseline (campaign scaling/batching/cache presence, scheduler/graph/plan primitives, protocol message overhead, local artifact/GC roots, real Nix planner/local execution); documented methodology/results | `crates/nod-coordinator/tests/performance.rs`, `crates/nod-infrastructure/tests/{performance,build_benchmark,store_path_benchmark}.rs`, `crates/nod-testkit/tests/{cache_benchmark,cache_peer_iroh}.rs`, `crates/nod-application/src/cache_peer/fetch.rs`, `docs/performance/{iroh-baseline,cache-benchmark,store-path-benchmark,distributed-build-benchmark}.md` |
| No SSH / opt-in listener only | Core/config/module/test audit; `ssh://`/`git+ssh://` store URIs rejected; legacy config fields rejected; package closure checked for `openssh` in VM; no SSH adapter; no inbound TCP listener by default (only explicit `[cache.http]` listener) | `crates/nod-infrastructure/src/deployment/local_deployer.rs` tests, `crates/nod-domain/src/config.rs`/`toml_config.rs` rejection tests, `crates/nod-domain/src/cache/config.rs` tests, `tests/nixos/vm-daemon.nix`, `tests/nixos/vm-cache.nix` |
| Security governance (H1–H6/I6) | Agent credential hashing/owner/revocation, actor `agent:` patterns, policy composition/conjunction/platform layer/reload, daemon-mediated approvals/requests/assertions, signed audit chain/tamper/head anchor/forwarding, CLI policy classification and MCP counts/annotations | `crates/nod-domain/src/agent.rs`/`governance.rs`, `crates/nod-application/src/{agent,approval,audit,remote_security,governance}.rs`, `crates/nod-infrastructure/src/{state/audit_store.rs,state/approval_store.rs,state/agent_store.rs,config/policy.rs}`, `src/commands/cli_policy.rs`, `tests/mcp_server.rs`, `tests/daemon_control.rs`, `tests/cli_contract.rs`, `tests/nixos/vm-daemon.nix` |
| Documentation handoff (I9) | ADRs 058–070, new/updated subsystem specs, README/architecture/roadmap, configuration reference, embedded agent guide, provider authoring and this matrix | `docs/adr/058`–`070`, `docs/spec/`, `docs/agent-guide.md`, `docs/reference/configuration.md`, `docs/architecture/` |
| Documentation handoff (I10 cache) | ADRs 072–074 (engine/HTTP, tiers/peer serving, trust/build-through/keys/hardening), authoritative specs `cache-engine-and-http.spec.md`, `cache-peer-serving-and-tiers.spec.md`, `cache-trust-build-through-and-keys.spec.md`, merged historical `cache-peer-rollout.spec.md` pointer, updated artifacts/store/VM/interface/capability specs, README, architecture overview/roadmap, configuration reference, embedded agent guide, cache operations guide, cache comparison/limits and this matrix | `docs/adr/072`–`074`, `docs/spec/cache-*.spec.md`, `docs/operations/cache.md`, `docs/architecture/cache-positioning.md`, `docs/agent-guide.md`, `docs/reference/configuration.md`, `README.md` |
| Documentation handoff (GitOps 2.0 G4) | ADRs 075–079 (optional workers/runtime, deterministic plan/hash, builder pool/fan-out/distribution, rollout state/authority/resume/federation, signed pull permits/target execution), specs `gitops-v2-model-and-plan.spec.md`, `gitops-builder-placement-and-distribution.spec.md`, `gitops-rollout-state-and-authority.spec.md`, `gitops-pull-permits.spec.md`, trimmed `gitops-reconciler-and-watch-mode.spec.md` pointing to them, updated daemon/ownership/state/interface/MCP/protocol/VM/capability/rollout-gate specs and conflicting ADRs, README, CHANGELOG GitOps 2.0 notes, architecture overview/roadmap, configuration reference, embedded agent guide and this matrix | `docs/adr/075`–`079`, `docs/spec/gitops-*.spec.md`, `docs/agent-guide.md`, `docs/reference/configuration.md`, docs/spec updates, `README.md`, `CHANGELOG.md`, `docs/architecture/` |
| Documentation handoff (Distributed Build D0–D4) | ADRs 080–083 (graph protocol/adapter SPI, leases/fencing/protocol/config, verification modes/RebuildVerify, builder federation/shared builders), authoritative specs `distributed-build-core.spec.md`, `build-system-adapter-contract.spec.md`, `gitops-distributed-build.spec.md`, `build-rebuild-verification.spec.md`, `build-federation-and-shared-builders.spec.md`, updated machine-interface/MCP/CLI-policy/VM/GitOps specs and historical ADR count notes, README, agent guide, configuration reference, architecture overview/roadmap, CHANGELOG distributed build release notes, D0 spike cross-link and D4 benchmark baseline | `docs/adr/080`–`083`, `docs/spec/*build*.spec.md`, `docs/spec/gitops-distributed-build.spec.md`, `docs/agent-guide.md`, `docs/reference/configuration.md`, `docs/performance/distributed-build-{d0-spike,benchmark}.md`, `README.md`, `CHANGELOG.md`, `docs/architecture/` |
| Documentation handoff (Store-Path Distribution slice 10 + security/review follow-up) | ADR-084 plus amended ADRs 053/063/064/066–068/070/072–083, new `store-path-distribution.spec.md`, rewritten generic `artifacts-and-nix-store.spec.md`, updated cache/GitOps/build/VM/capability/protocol specs, new `docs/operations/store-distribution.md`, updated README, embedded `docs/agent-guide.md`, configuration reference/module docs, cache operations/positioning, architecture overview/roadmap, store-path performance cross-links and D4 historical caveat, `CHANGELOG.md` 6.0.0 migration and 6.0.1 fix notes and this matrix (follow-up docs align strict CA/limits/preconditions/cross-process/serving/retention/provenance fixes; final full post-doc gate evidence recorded below for code commit `bc721a0`, followed by a docs-only evidence commit) | `docs/adr/084-store-path-distribution.md`, `docs/spec/store-path-distribution.spec.md`, `docs/operations/store-distribution.md`, `docs/agent-guide.md`, `docs/reference/configuration.md`, `docs/operations/cache.md`, `README.md`, `CHANGELOG.md`, `docs/architecture/`, `docs/performance/`, `docs/verification-matrix.md` |
| Documentation handoff (6.0.2 busy retry, restart-safe activation/rollback, journal recovery and stale rollout recovery) | New ADR-085 plus amended ADRs 067/078/079, updated `ssh-free-execution-and-routing.spec.md`, `deployment-pipeline.spec.md`, `gitops-rollout-state-and-authority.spec.md`, `gitops-pull-permits.spec.md`, `store-path-distribution.spec.md`/operations guide (bounded backoff/requeue and restart-safe upgrade notes), agent guide, README, architecture overview/roadmap, CHANGELOG 6.0.2 notes and this matrix | `docs/adr/085-restart-safe-activation-and-stale-rollout-recovery.md`, `docs/adr/{067,078,079}-*.md`, `docs/spec/{ssh-free-execution-and-routing,deployment-pipeline,gitops-rollout-state-and-authority,gitops-pull-permits,store-path-distribution}.spec.md`, `docs/operations/store-distribution.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Documentation handoff (6.0.3 failed `store.pull` journal retry) | New ADR-086 plus amended ADRs 084/085, updated `store-path-distribution.spec.md` and `ssh-free-execution-and-routing.spec.md` idempotency/replay scenarios, store distribution operations guide, agent guide, README, architecture overview/roadmap, CHANGELOG 6.0.3 notes and this matrix | `docs/adr/086-failed-store-path-pull-journal-retry.md`, `docs/adr/{084,085}-*.md`, `docs/spec/{store-path-distribution,ssh-free-execution-and-routing}.spec.md`, `docs/operations/store-distribution.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Store-pull progress + default Iroh keepalive (6.0.4, ADR-087) | `store_pull_with_progress` forwards validated `StorePathProgress` through `CapabilityProgressCallback` with `step=phase`, bounded <=256 message and path/byte percent 0..=100; `LocalCapabilityHandler` `store.pull` dispatch uses it; public CLI/MCP events/schemas unchanged; Iroh derives default keepalive `max(1, effective_idle_timeout_secs/3)` when `keepalive_interval_secs` unset (default 60->20 s), explicit override wins; tests for capability progress forwarding/bounded percent, derivation/clamp/override and real Iroh default keepalive vs explicit idle close | `crates/nod-application/src/operations/store.rs`, `crates/nod-application/tests/store_path_service.rs`, `crates/nod-infrastructure/src/execution.rs`, `crates/nod-infrastructure/src/transport/iroh.rs`, `crates/nod-testkit/tests/iroh_transport.rs` |
| Bounded service shutdown, persistent activation record and resumed health/rollout reconciliation (6.0.4, ADR-087) | SIGTERM/SIGINT bounded 5 s service shutdown: drain, wait grace, abort active task (bounded join), reset activity idle, emit/flush `daemon_stopped`, shut down workers/server/transports/artifacts/cache/store-path, release runtime/GitOps locks, exit 0 without failed rollout/rollback; startup shutdown bounded; `nod daemon drain` still waits without deadline; NixOS `RuntimeDirectoryPreserve=yes` preserves `/run/nod` activation record/logs/lock file across restart (module-eval assertion + vm-daemon marker restart check); LocalDeployer idempotent/resumed fresh probes after lock release with baseline None (disabled->Unverified, reboot->PendingReboot, real Healthy/Degraded, observable injected probe/reboot test seams); resumed rollout settles every saved host observed at target closure (deployed/unchanged, target closures, cleared detail, fresh health) including changed_hosts-empty completion, forces fresh verification and sets `last_verified_rev` immediately once all healthy; blocked-activity shutdown vs drain tests, lock release/cancellation checks, fresh probe verdict tests, resumed prepared+deploying and all-at-target marker tests | `crates/nod-node/src/daemon/runtime.rs`, `src/commands/daemon.rs`, `modules/nixos/default.nix`, `flake.nix`, `tests/nixos/vm-daemon.nix`, `crates/nod-infrastructure/src/deployment/local_deployer.rs`, `crates/nod-application/src/use_cases/sync_reconciler.rs` |
| Documentation handoff (6.0.4 bounded shutdown, persistent activation, pull progress/keepalive and resumed rollout reconciliation) | New ADR-087 plus amended ADRs 050/057/078/079/084/085, updated `daemon-control.spec.md`, `gitops-rollout-state-and-authority.spec.md`, `ssh-free-execution-and-routing.spec.md`, `store-path-distribution.spec.md`, `deployment-pipeline.spec.md`, store distribution operations guide, configuration reference (keepalive default/RuntimeDirectoryPreserve), agent guide, README, architecture overview/roadmap, CHANGELOG 6.0.4 notes and this matrix | `docs/adr/087-bounded-shutdown-persistent-activation-and-resumed-rollout.md`, `docs/adr/{050,057,078,079,084,085}-*.md`, `docs/spec/{daemon-control,gitops-rollout-state-and-authority,ssh-free-execution-and-routing,store-path-distribution,deployment-pipeline}.spec.md`, `docs/operations/store-distribution.md`, `docs/reference/configuration.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Documentation handoff (7.0.0 integrations, provider protocol v2 and rollout/rollback coupling) | New ADRs 088/089 plus amended ADRs 047/049/053/062/081/084, updated `integrations-and-provider-protocol.spec.md`, machine-interface/MCP/CLI-policy/approvals/daemon-control/observability/distributed-build specs, configuration reference, agent guide, README, architecture overview/roadmap, CHANGELOG 7.0.0 migration notes and this matrix | `docs/adr/088-integrations-and-provider-protocol-v2.md`, `docs/adr/089-integration-rollout-workers-and-revision-convergent-rollback.md`, `docs/adr/{047,049,053,062,081,084}-*.md`, `docs/spec/{integrations-and-provider-protocol,machine-interface,mcp-server,cli-policy-and-mcp-surface,approvals-and-state-layout,daemon-control,observability-metrics,distributed-build-core,gitops-distributed-build}.spec.md`, `docs/reference/configuration.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Documentation handoff (7.1.0 availability-aware verification and transport fix) | New ADR-090 plus amended ADRs 028/029/078/085/089, updated `health-verdicts.spec.md`, `gitops-rollout-state-and-authority.spec.md`, `gitops-v2-model-and-plan.spec.md`, configuration reference, embedded agent guide, README, architecture overview/roadmap, CHANGELOG 7.1.0 notes (including old-coordinator compatibility and pull-sequence caveat) and this matrix | `docs/adr/090-availability-aware-fleet-verification-and-late-host-convergence.md`, `docs/adr/{028,029,078,085,089}-*.md`, `docs/spec/{health-verdicts,gitops-rollout-state-and-authority,gitops-v2-model-and-plan}.spec.md`, `docs/reference/configuration.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Documentation handoff (7.1.1 client port/sync status detail/git PATH fixes) | Amended ADRs 065/090, updated `iroh-transport-and-network.spec.md`, `gitops-rollout-state-and-authority.spec.md`, `machine-interface.spec.md`, configuration reference, embedded agent guide, README, architecture overview/roadmap, CHANGELOG 7.1.1 notes and this matrix | `docs/adr/{065,090}-*.md`, `docs/spec/{iroh-transport-and-network,gitops-rollout-state-and-authority,machine-interface}.spec.md`, `docs/reference/configuration.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Documentation handoff (7.2.0 standalone serving port range/in-band tickets) | New ADR-093 plus amended ADR-065, updated `iroh-transport-and-network.spec.md`, `store-path-distribution.spec.md`, store distribution operations guide, configuration reference, embedded agent guide, README, architecture overview/roadmap, CHANGELOG 7.2.0 notes and this matrix | `docs/adr/093-standalone-serving-endpoint-port-range-and-in-band-ticket-addressing.md`, `docs/adr/065-iroh-transport-relays-and-tls-fallback.md`, `docs/spec/{iroh-transport-and-network,store-path-distribution}.spec.md`, `docs/operations/store-distribution.md`, `docs/reference/configuration.md`, `docs/agent-guide.md`, `docs/architecture/`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |
| Documentation handoff (7.2.1 transport fixes, ADR-095 and implementation roadmap) | New ADR-095 Proposed (intent-compiled configuration overlays; supersedes ADR-094 in-place writing model, check/evidence retained), updated ADR-094/spec update note, living `implementation-roadmap.md`, product plan P4/P4a/spec cross-links, README configuration-layer entry and stray-backtick fix, architecture overview ADR-094/095 + roadmap links, parked document-hygiene disposition for Proposed ADRs 029/030/031, CHANGELOG 7.2.1 notes and this matrix | `docs/adr/095-intent-compiled-configuration-overlays.md`, `docs/adr/{094,029,030,031}-*.md`, `docs/architecture/{implementation-roadmap,roadmap,overview,product-plan}.md`, `docs/spec/nix-configuration-layer.spec.md`, `README.md`, `CHANGELOG.md`, `docs/verification-matrix.md` |

| CFG-2 read-only config check/explain (off by default) | Off-by-default `[config_layer]` gate; paired base/candidate observations; states effective/default/already-set/overrules-hand/shadowed/conflicting/invalid/unprovable; I2 explicit-scope check; deferred I3/level 4; honest not_evaluated/unprovable; no writes/lock/build/daemon/audit; redaction; explain waterfall/reach/ValuePath; catalog/MCP/schema/CLI contract | `crates/nod-domain/src/config_layer.rs`, `crates/nod-domain/tests/config_layer_properties.rs`, `crates/nod-application/src/operations/config.rs`, `crates/nod-application/tests/config_layer_service.rs`, `crates/nod-infrastructure/src/config_layer/*`, `crates/nod-infrastructure/tests/config_layer_integration.rs`, `tests/{config_cli,cli_contract,mcp_server,schema_snapshots}.rs`, `docs/reference/schemas/config_{check,explain}.{input,output}.json` |
| CFG-3 greenfield intent compiler (off by default) | Canonical loader v1 (`_file` ownership, per-system dispatch, base view, `set`/`add`/`override`/`retract` mapping, apply-preserved values, fail-closed fixtures) and byte-identical template copy; embedded `device-container` template (anchor, loader, intents, `.nod.toml`, starter host); pure domain intent schema/canonical bytes/id determinism/claims/admissibility/attribution/gate/digest property tests; loader digest detection; NixOS base view (`base_view: true`), `highestPrio`/admissibility/closure queries; renderer; Git intent workspace flock/atomic write/fsync/rename/update-index/exact restore/symlink/ignored/dirty/concurrency refusals; `config_propose` state machine outcomes/refusal codes/feature gate/policy-and-approval before write/no audit; `config_check --full` levels 0–4 with three-way I3 attribution and level 4 assertions/warnings; catalog/CLI/schema contracts and MCP exclusion; `vm-config-intents` (intent-built toplevel equals hand `drvPath`, container serves intent env/port/volume persistence/health required, nod package absent) | `nix/intent-loader/v1.nix`, `templates/device-container/`, `crates/nod-domain/src/{config_intent,config_layer}.rs`, `crates/nod-domain/tests/config_layer_properties.rs`, `crates/nod-application/src/{use_cases/propose_config,use_cases/check_config,config_layer,operations/config,catalog}.rs`, `crates/nod-application/tests/{config_layer_service,config_propose_service}.rs`, `crates/nod-infrastructure/src/config_layer/*`, `crates/nod-infrastructure/tests/config_layer_integration.rs`, `tests/{intent-loader-check.nix,config_cli,cli_contract,mcp_server,schema_snapshots}.rs`, `tests/nixos/vm-config-intents.nix`, `docs/reference/schemas/config_*`, `flake.nix` |
| CFG-4a existing-repository intent compiler (off by default) | Evaluation-derived anchor coverage (`anchored`/`missing`/`system_mismatch`/`loader_modified`/`unevaluated`, repo `unanchored`/`partial`/`complete`), `NodPath` allowlist, frozen-module renderer and golden fixture bytes, `invert_commit` truth table, branch grammar, commit-message trailer stability, equivalence-gate monotonicity, committability; pure domain tests; apply fakes for every new refusal code/policy-before-write/feature-off, init idempotence/verify, propose coverage/evidence/undo, commit head binding/tree mismatch/reprove/crash recovery/branch/secret scan, freeze revert/source_coupling, export redaction/refusals; real-Git commit/CAS/restore byte+index exactness/signing gpg stub/`diff-tree -z` odd names/evidence 0700+0600+newest-64; pure Nix `checks.intent-existing-repo` (host table, shared builder anchor argument, scanned modules, cross-system reference, marker/values, intent==hand drvPath, committed frozen fixture==intent drvPath, conflict/override-vs-mkForce/half-anchored failures, no nod flake input); ignored real-Nix e2e (init → anchor edit → verify → shadowed/locked/conflict refusals → combined set/add/override propose → evidence commit → plain `nix eval` at committed revision with nod absent from PATH == hand → undo+commit → reapply → export == frozen file → freeze drvPath equality → unchanged `flake.lock`; 15.59 s warm) | `crates/nod-domain/src/{config_workspace,config_layer,config_intent}.rs`, `crates/nod-domain/src/ports/config_layer.rs`, `crates/nod-application/src/{use_cases/{init_config,commit_config,freeze_config,export_config,propose_config,config_support},operations/config,catalog,config_layer}.rs`, `crates/nod-application/tests/{config_existing_repo_service,config_propose_service}.rs`, `crates/nod-infrastructure/src/config_layer/{intent_repo,evidence,render,loader,nixos}.rs`, `crates/nod-infrastructure/tests/{config_layer_integration,config_existing_repo_e2e}.rs`, `tests/{intent-existing-repo-check.nix,fixtures/intent-existing-repo,config_cli,mcp_server,schema_snapshots}.rs`, `docs/reference/schemas/config_*`, `flake.nix` |
| CFG-4b intent schema v2 + loader v2 (off by default) | v1 bytes/loader v1 unchanged; schema v2 superset with lowest-version writing, canonical bytes and v1 id stability; loader v2 schema 1/2 validation, base-view `nodIntentsBaseView` flag, package `pkgs` resolution, `disabledModules` keys; `config init --upgrade` equivalence gate and refusals; exclude-module path grammar/claims/module-graph pre-write/level-2+I2/fallout confirmation; snapshot override freeze digest/divergence/unrepresentable and `remove` (lists/attrs, missing element); selector resolution via inventory/`.nod.toml` cascade, circular refusal, refresh and drift; package admission/level-2 drvPath proof and package-list override/remove refusal; frozen/export rendering for exclusions/packages/selectors; new error/proof codes and exit mappings; CLI flags/commands/catalog counts unchanged/schema snapshots; pure Nix `checks.intent-loader-v2` + `checks.intent-existing-repo-v2`; ignored real-Nix v2 e2e; `vm-config-intents` re-run | `nix/intent-loader/v2.nix`, `templates/device-container/nod/loader.nix`, `crates/nod-domain/src/{config_intent,config_workspace,config_layer,ports/config_layer}.rs`, `crates/nod-application/src/{use_cases/{propose_config,check_config,init_config,config_support},operations/config,catalog,contract}.rs`, `crates/nod-infrastructure/src/config_layer/{loader,nixos,evaluation,render,source,intent_repo}.rs`, `crates/nod-infrastructure/tests/{config_v2_e2e,config_existing_repo_e2e,config_layer_integration}.rs`, `tests/{intent-loader-v2-check.nix,intent-existing-repo-v2-check.nix,intent-loader-check.nix,intent-existing-repo-check.nix,fixtures/intent-loader-v2,fixtures/intent-existing-repo-v2,config_cli,schema_snapshots}.rs`, `flake.nix`, `docs/reference/schemas/config_*`, `src/{config/options.rs,commands/config_propose.rs,commands/config_check.rs,commands/cli_policy.rs,main.rs}` |
| CFG-4c hand boundary and rollout (off by default) | ATerm derivation graph parser/reader and pure diff (pairing, propagation, source substitution, bounds/truncation, redaction, determinism); `SystemDerivationDiff`/`ClosureAttribution` additive variants; check full attribution only for changed out-of-scope systems and `SourceCouplingOnly` as proven I3 pass; freeze/upgrade equivalence acceptance and init verify source-coupling vs plumbing; `config_gate` four-evaluation I3 truth table, drift acceptance, deterministic gate_digest/record store ambient permissions/atomicity/pruning/tamper; adopt admission/equivalence (v1 set output, selector v2); verified patch grammar (UTF-8, limits, modify-only, reserved paths, secret added lines, quoted odd paths) and Git `apply_patch` byte/index exact restore (CRLF/odd names); release/detach handover gates/ownership/unclaimed systems/snippet refusal, combined patch+intent write/rollback, evidence patch_digest/trailers/undo patch refusal; apply gate `.nod.toml` strict setting, plan binding off byte-identical hash / gated hash change, refusals/resume/sync path refusal; catalog counts 78/69/70/67/38, schemas; ignored real-Nix e2e (adopt+commit, deterministic config_gate, release patch+commit, undo patch refusal, detach patch+commit, nodless eval, source-coupled freeze; 16.63 s warm) | `crates/nod-domain/src/{config_drv_diff,config_gate,config_handover,config_patch}.rs`, `crates/nod-domain/src/ports/{derivation_graph,config_layer}.rs`, `crates/nod-application/src/{config_layer,use_cases/{gate_config,handover_config,apply_gate,check_config,propose_config,freeze_config,init_config,commit_config,export_config,generate_plan,sync_reconciler},operations/{config,fleet},catalog,contract}.rs`, `crates/nod-infrastructure/src/config_layer/{derivation_graph,intent_repo,evidence,source,toml_config}.rs`, `crates/nod-infrastructure/tests/{config_cfg4c_e2e,config_layer_integration}.rs`, `crates/nod-application/tests/{config_existing_repo_service,config_propose_service}.rs`, `tests/{config_cli,mcp_server,schema_snapshots}.rs`, `docs/reference/schemas/config_*`, `docs/reference/schemas/fleet_plan.output.json`, `docs/spec/nix-configuration-layer.spec.md` |
| CFG-4d repo-own option preference and in-scope brings (off by default) | Definition provenance (`declaration_origin` truth table/NodPath, descriptor/admissibility files ≤8); `DefinitionIndex` metadata-only (no `.value`/apply/default, explicit `highestPrio < 1500`, per-option tryEval failures, namespace retry/IFD not_evaluated, 25k/32 MiB bounds, `files_digest` across roots); `OptionValues` (1..=256 sorted paths, serializer bounds/markers, redaction, 8 MiB output bound, bisection, 24-call cap, aborted entries); `index_candidates`/`classify_brings`/`brings_result` (added/removed/definition-only/source-coupled/attribution/256 cut/`candidates_total`/`unclassified`/coverage, proven property); check --full --brings (S=delta+--on, no_intent_change, per-system derivation_diff, timeout/incomplete mapping, F12/F27 limitations); preference (origin trigger/none, same_file/repo_definition_only, ref 16, candidate guards/secret/diff, one RepoOptionIndex + two OptionValues, explain reach mode, non-blocking); `--compare-alternatives` (admissibility/refusal, rendered_extension, verified/common/bypassed/extra, limitations); exit-2 input errors; catalog counts 69/78/MCP 70/67/read-only 38 unchanged; additive schemas; F26 measurement accepted (fixture index warm 2.173 s/486 entries/failed []/577 MB, values 256 0.673 s/evals 1; nixfiles cld-edge-01 3.114 s failed [], mob-nb-01 3.821 s failed []); ignored real-Nix `config_cfg4d_e2e` 8.25 s (upstream finding same_file_declaration, verified comparison bypassing upstream.backup/contract, repo option brings repo/external, no preference, lock unchanged) | `crates/nod-domain/src/{config_brings,config_layer,config_intent}.rs`, `crates/nod-application/src/{use_cases/{config_brings,check_config,explain_config,propose_config,gate_config},operations/config}.rs`, `crates/nod-infrastructure/src/config_layer/evaluation.rs`, `crates/nod-infrastructure/tests/{config_cfg4d_e2e,config_cfg4d_measurement,config_layer_integration}.rs`, `src/{main.rs,config/options.rs,commands/config_propose.rs}`, `docs/reference/schemas/config_{check,propose,explain}.*.json`, `docs/spec/nix-configuration-layer.spec.md` |
| CFG-5a Policy v2 config subjects, commit approvals and commit audit (off by default) | `OptionPathPattern` parse/quoting/rejects/matching tables + non-glob parity; PolicyDocument v2 validation (v1 fields rejected, present-empty lists, 64 patterns, 32 segments/256 bytes, subject-capability check, older-version fail closed); v1 signing bytes/policy_digest golden unchanged; `ConfigPolicySubject` bounds (refuse >1,024 paths/>256 systems, never truncate); effect-dependent matching allow-every/deny-any-overlap incl. mixed boot+services and scope all-vs-any; restricted dimensions absent subject never match; v1 ignores config property and v2-no-fields equals v1; subject timing on propose/handover/freeze/commit; refusal matrix (`policy.denied` rule id, window, max_hosts subject systems, approval_required/valid/expired/used/capability_mismatch/plan_mismatch/not_approver/self_approval/agent_not_allowed, plan.required no digest, `config.evidence_mismatch`, `config.policy_subject_unavailable`, `config.policy_subject_too_large`); concurrent consume one success; finder feature-off before policy; v1 require_approval commit satisfiable; reprove fresh digest; handover `--commit` hint; audit v2 only (committed/failed, ≤4 KiB redacted canonical detail, truncated/redaction, audit failure warning `config.audit_unavailable` no rollback); policy TOML v2 loader golden and approval v3 round-trip; CLI flags; additive schemas; catalog counts 69/67/35 default, 78/69/70/67/38 enabled unchanged; ignored real-Nix `config_cfg5a_e2e` 3.62 s (propose → commit refused approval_required → uid:1 approval in private namespace → commit + audit entry → replay used) | `crates/nod-domain/src/{governance,policy_paths,audit,config_workspace}.rs`, `crates/nod-domain/src/ports/approval_store.rs`, `crates/nod-application/src/{governance,approval,operations/{mod,config},use_cases/{config_support,commit_config},catalog,contract}.rs`, `crates/nod-application/tests/{config_propose_service,config_existing_repo_service}.rs`, `crates/nod-infrastructure/src/{config/policy,state/approval_store}.rs`, `crates/nod-infrastructure/tests/config_cfg5a_e2e.rs`, `src/{main.rs,config/options.rs,commands/config_lifecycle.rs}`, `docs/reference/schemas/{config_commit.*,config_handover.output,protocol/policy_update}.json`, `docs/spec/nix-configuration-layer.spec.md` |
| CFG-5b-1 apply-side Policy v2, plan-hash deploy approval, global agent ban and apply audit (off by default) | `CONFIG_SUBJECT_CAPABILITIES` includes `deploy_apply`; `PolicySet::config_subject_required` matches restricted v2 rules by actor/capability globs incl. `*` and combined globs; `GitOpsPlan.plan_hash` sensitivity for `config_gate{gate_digest,base_revision,revision,base_unverified}`; apply subject derivation tests (verified delta paths, `revision_full` fallback for missing record/unverified or unavailable base, evidence digest/changed-id/record digest/binding mismatches `config.evidence_mismatch`, missing inventory `config.policy_subject_unavailable`, revision_full changed ids); apply step-2 `deploy_apply` tests (restricted require_approval binds plan hash, one approval consumed, refusal without approval exit 3, gate-off/wildcard restricted fail closed, delta paths exclude unchanged revision paths, governed v5 audit entry detail/approval/run_id/outcome); `sync_apply` restricted fail-closed, gate-required precedence, rollback exemption; global agent approver ban direct/pending/stored approval + LocalAgent assertion tests; only Completed non-empty rollout phase verifies gate base; bounded/redacted canonical apply audit detail; policy v1 signing/digest, gate-off plans, audit v5, catalog counts/MCP, state/schema unchanged; ignored real-Nix `config_cfg5b_e2e` 4.93 s (gate + v2 require_approval deploy_apply → plan/apply refused approval_required → uid:1 plan-hash approval in private namespace → apply succeeds with signed v5 `config` deploy_apply audit detail → replay used) | `crates/nod-domain/src/{governance,policy_paths,gitops}.rs`, `crates/nod-domain/src/ports/approval_store.rs`, `crates/nod-application/src/{governance,approval,remote_security,operations/{mod,fleet},use_cases/{apply_subject,apply_gate,config_support,sync_reconciler}}.rs`, `crates/nod-application/tests/{config_cfg5b_service,config_propose_service}.rs`, `crates/nod-infrastructure/tests/config_cfg5b_e2e.rs`, `docs/spec/{nix-configuration-layer,governance-policy}.spec.md` |

## Quality gate and recorded evidence

Commands run from the repository root in `nix develop` (or the package
sandbox's toolchain for the Rust steps):

```bash
nix develop -c cargo fmt --all -- --check
nix develop -c cargo clippy --all-targets --offline -- -D warnings
nix develop -c cargo test --no-fail-fast --offline
nix build .#default --no-link --print-out-paths
nix flake check
nix develop -c cargo test --release -p nod-infrastructure \
  --test build_benchmark -- --ignored --nocapture   # manual release benchmark baseline
```

- **`doCheck = false` nuance (introduced at `f2c056e`)**: the flake default package
  sets `doCheck = false` so `nix build .#default` proves the release binary
  builds without recompiling every test binary in the release profile inside
  the clean Nix sandbox (~25 min). The full suite is run by
  `cargo test --no-fail-fast --offline` (use bounded Cargo jobs on small-RAM
  hosts so debug test linkers do not thrash), not by the package check phase;
  `nix flake check` runs the 25 checks listed below (15 at 7.2.1; M2.1 adds
  `device-image-plan` and `vm-image-install`; M2.2 adds `vm-enrollment`; M2.3
  adds `vm-device-profile`; M2.4 adds `vm-device-health-rollback`; the
  unreleased ADR-091 implementation adds `vm-authority`; the CFG work adds
  `intent-loader` and `vm-config-intents`; ADR-099 adds `boot-check-script`
  and `vm-base-update`).
- **Flake checks (25 at the ADR-099 implementation head; 21 at the ADR-091 head; 20 at M2.4; 19 at M2.3; 18 at M2.2; 17 at M2.1; 15 at 7.2.1)**:
  `providers`, `module-eval`, `intent-loader`, `device-image-plan`,
  `boot-check-script`, `vm-daemon`, `vm-image-install`, `vm-fleet`,
  `vm-enrollment`, `vm-device-profile`, `vm-config-intents`,
  `vm-device-health-rollback`, `vm-base-update`, `vm-authority`,
  `vm-gitops-build`, `vm-gitops-pull`, `vm-gitops-distributed`,
  `vm-gitops-federation`, `vm-store-path`, `vm-artifacts`, `vm-cache`,
  `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`, `vm-cache-fleet`.
  The optional >8 GiB `vm-store-path-heavy` check is exposed under
  `legacyPackages.<system>.vm-store-path-heavy` and is not built by the
  default `nix flake check` gate.
- **ADR-091 customer-held deployment authority (2027-01-01, unreleased local
  `develop` commits `d1fc9e5`..`19a6a94`, run on `mob-nb-01`)**:
  - `cargo fmt --all -- --check` passed (Rust/rustfmt 1.97.1 toolchain).
  - `CARGO_TARGET_DIR=/tmp/opencode/clippy-target CARGO_BUILD_JOBS=2 cargo
    clippy --workspace --all-targets --offline -- -D warnings` passed under
    Rust 1.97.1; the host's cargo 1.99.1 toolchain has no clippy component
    installed, so clippy was run with 1.97.1 (tests used 1.99.1 below).
  - Full workspace tests passed with no skipped tests in a private
    user/mount namespace mapping the current user, mounting fresh tmpfs on
    `/etc/nod` (mode 0555, empty) and `/var/lib/nod` (mode 0755, owned by the
    user), and dropping capabilities (`capsh --drop=all --noamb --inh=
    --caps=`): `CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 cargo test --workspace
    --offline --no-fail-fast` exited 0 with **2022 passed, 0 failed, 15
    ignored across 85 test-result sections** (cargo 1.99.1). Includes both
    schema snapshots (`schema_snapshots_match_committed_files` and
    `protocol_schema_snapshots_match_committed_files`), `authority_cli` 1/1,
    domain release-authorization/golden-vector/order/closed-path tests,
    config/module option tests, target acceptance/persistence/recheck and
    local-rollback tests, protocol closed-path/feature tests, `cli_contract`
    22/22, `mcp_server` 11/11 with updated catalog/tool counts,
    `integration_contract` 6/6 and `build_distributed` 6/6. Log:
    `/tmp/opencode/workspace-test9.log`.
  - `git diff --check` passed.
  - Official `nix build .#checks.x86_64-linux.vm-authority --no-link
    --print-out-paths -L` passed: built `...-nod-7.2.1` and produced
    `/nix/store/l2n5rqkznwh1d2bik4kkm85wwlqnxvd5-vm-test-run-nod-vm-authority`;
    two-VM test script finished in 80.81 s (exit 0) covering compromised
    coordinator refusals with no activation, authorized release 1 activation,
    degraded release 2 local rollback while the control link is down,
    ordering/replay/conflict/duplicate checks and private-key absence scans.
    It ran on the working tree whose product code matches final code commit
    `19a6a94`; later changes were test expectation constants and
    documentation only. The quick cached-package expression also passed
    (script 206.59 s, exit 0). Logs:
    `/tmp/opencode/vm-authority-final.log` and
    `/tmp/opencode/vm-authority-quick.log`.
  - `module-eval` passed after slice 3 (`2046895`) with the customer-held
    module fixtures/assertions; `modules/nixos/default.nix` was unchanged
    afterwards. A clean-tree `nix flake check`/`module-eval` rebuild was not
    repeated after the final test-only and documentation edits; no full
    21-check `nix flake check` is claimed on `mob-nb-01`.
  - Limits: signing GUI/desktop application, hosted UI, hosted provisioning,
    physical hardware-key ceremonies and the DEC-3 operated trusted-builder
    location/isolation were out of scope for that implementation/proof; DEC-3
    was later resolved 2027-01-02 by
    [ADR-100](adr/100-trusted-builder-operation-and-build-location.md)
    (product decision; no operated-builder implementation or proof claimed).
    The proof is `x86_64-linux` two-VM and test/CLI evidence.
- **M2.1 self-installing device image layout v1 (2026-12-31, local `develop`,
  run on `mob-nb-01`)**:
  - `nix develop --command cargo fmt --all -- --check` passed.
  - `nix develop --command cargo clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Targeted tests passed: `cargo test --offline -p nod-domain config::tests`
    (47 passed; includes `DeviceImageConfig` camelCase/defaults/round-trip and
    unknown-field/enum rejection) and
    `cargo test --offline -p nod --lib commands::iso` (5 passed; includes
    raw-efi/qcow2 hint when `deviceImage.enable = false`, no hint for enabled
    hosts or `iso`, build still attempted).
  - Schema snapshots passed with no schema diff: `cargo test --offline --test
    schema_snapshots` and `cargo test --offline -p nod-protocol --test
    schema_snapshots` (NodConfig/NodeConfig DTO snapshots unchanged).
  - `nix build --no-link --print-out-paths .#checks.x86_64-linux.device-image-plan`
    passed (shellcheck on the installer script plus pure selection/
    classification tests: medium exclusion, removable/hotplug, explicit
    target == medium, busy/mounted/LVM, too small, ambiguous candidates,
    empty/partial/installed/other-image/GPT-signature classification, overwrite
    and interactive confirmation policy).
  - Module-eval fixtures/assertions evaluated and passed (clean enabled payload
    without `mkModuleConfig` `/dev/null` root, disabled host no `raw`/`qcow`
    and unchanged toplevel, failing-message filters for ESP/root labels,
    pinned nodeId, secret path in `/nix/store`, overwrite allow, and `/dev/null`
    root layout assertion).
  - `nix build --no-link --print-out-paths .#checks.x86_64-linux.vm-image-install`
    passed all phases in under 4 minutes of test script time with KVM: image
    manifest/checksum/PEM/key/path scan; P1 raw installer medium to blank 4 GiB
    target installed and rebooted; P2a target-only fresh UEFI boot verified
    hostname, payload toplevel, labels, GPT types, BOOTX64.EFI + systemd-boot
    entry, `nix store verify`, active `nod-daemon`, first-boot node key
    mode/owner/time after `installedAt`, `installed.json`/serial, absence of
    `nod-installer` disk and no network; P2b second boot with pristine image
    read-only kept same toplevel/node id; P3 qcow2 medium on installed target
    overlay reported `already-installed`, powered off and left target overlay
    content identical; P4 qcow2 medium on GPT-only disk refused
    `target-not-empty` and left disk unchanged after crash; P5 qcow2 medium
    with two blank disks refused `ambiguous-target` with no writes.
  - `git diff --check` passed.
  - Residuals/limits: layout v1 `x86_64-linux` UEFI only; no Disko, ARM/SD
    images, ISO replacement, installer rollback/recovery or bit-for-bit
    reproducibility claim; image has public trust material only (no private
    keys, SSH host keys, machine-id or reusable tokens; node key created on
    first boot), enrollment remains M2.2 phase 3b; `nixos-install` runs
    target activation/tmpfiles through `nixos-enter`, which creates empty
    declared state directories (removed before verification only when they
    contain directories; non-empty guard paths fail `secret-present`).
- **M2.2 remote device enrollment (2026-12-31, local `develop`, run on
  `mob-nb-01`)**:
  - `nix develop --command cargo fmt --all -- --check` passed.
  - `nix develop --command cargo clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Full workspace tests isolated in a private user/mount namespace masking
    `/etc/nod` and `/var/lib/nod` with newline `NIX_CONFIG`
    (`build-users-group =` / `require-drop-supplementary-groups = false`):
    `CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline
    --no-fail-fast -- --skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    exited 0 with **1970 passed, 0 failed, 15 ignored** across 84 test-result
    sections (domain enrollment/token/registry/config 20+31, application
    enrollment service/operations 5+4, infrastructure store 4 + token
    loaders/identity 8 + node protocol 20, nod-node worker/runtime 88,
    loopback `enrollment_e2e` 2, CLI/MCP/schema snapshots).
  - Schema snapshots passed: `cargo test --offline --test schema_snapshots`
    (main + protocol; new `enrollment_*.json`,
    `protocol/enrollment_token.schema.json`, updated protocol/envelope/
    message/daemon metrics snapshots; no diff).
  - `cargo test -p nod-domain --lib enrollment`, `cargo test -p nod-domain
    --lib node_config`, `cargo test -p nod-infrastructure --lib
    state::enrollment_registry`, `cargo test -p nod-infrastructure --lib
    node_protocol::tests`, `cargo test -p nod-node --lib
    daemon::enrollment_client`, `cargo test -p nod-testkit --test
    enrollment_e2e` and `cargo test -p nod --test enrollment_cli` passed in
    isolated runs.
  - `nix build --no-link --print-out-paths .#checks.x86_64-linux.vm-enrollment`
    (product binary from the M2.2 tree; two NixOS VMs with local manual-TLS
    relay, firewall enabled/no open ports on the device) passed all P0–P6
    phases in 38.48 s: P0 legacy local token file; P1 single-device immediate
    activation with no token in either journal; P2 batch pending display
    code/label match in console/journal/status/device-list and operator accept
    active under 30 s; P3 single-token replay new key
    `failed:enrollment.token_exhausted`; P4 unknown-key heartbeat
    `enrollment.session_limited` with identical registry sha256; P5
    re-enrollment acceptance revokes old key and old-key handshake refused
    `enrollment.key_revoked`; P6 active device capability call refused
    `policy.denied` by default-deny policy after explicit anchor/restart.
  - `nix build --no-link --print-out-paths .#checks.x86_64-linux.device-image-plan`
    passed with new seed-token validation cases (valid; schema v1, batch kind,
    matching pin, unexpired/date window, max_uses/binding constraints, JSON
    parse and missing-file refusals).
  - Seeded `vm-image-install` (`nix build --impure --expr` with the cached
    M2.2 `/nix/store/3d5xjq45dqni479rwypk8dykip9j8z5m-nod-7.2.1` product
    binary and current `flake.nixosModules.default`) passed all P1/P2a/P2b/
    P3/P4/P5 phases in 263.00 s: P1 used a raw medium with a dynamic
    schema-v1 batch seed at `/nod-seed/enrollment.token` on its ESP; P2a
    asserted `/var/lib/nod/private/enrollment.token` mode 0600 `nod:nod`,
    `/var/lib/nod/private` 0700, `/var/lib/nod` 0750, installed token id
    equals the seed id and `nod-daemon.service` active on first boot, with
    existing P2a/P2b/P3/P4/P5 checks unchanged.
- **M2.3 device profile module (2026-12-31, local `develop`, run on
  `mob-nb-01`, code commits `b0e89ce` and `9269f1c`, ADR/spec `04c8eb9`)**:
  - `nix develop --command cargo fmt --all -- --check` passed.
  - `nix develop --command cargo clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Full workspace tests isolated in a private user/mount namespace masking
    `/etc/nod` and `/var/lib/nod` with newline `NIX_CONFIG`
    (`build-users-group =` / `require-drop-supplementary-groups = false`), and
    `--skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    (required inside the user namespace; passed separately outside it):
    `CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline
    --no-fail-fast -- --skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    exited 0 with **1976 passed, 0 failed, 15 ignored** across 87 test-result
    sections, including the three new `nod-domain` `DeviceProfileConfig`
    tests (full fixture round trip, missing-field defaults, unknown-field/bad
    enum rejection). The skipped
    `deployment::host_lock::tests::health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    passed separately (`1 passed; 0 failed`).
  - Schema snapshots passed with no diff: `cargo test --offline --test
    schema_snapshots` and `cargo test --offline -p nod-protocol --test
    schema_snapshots` (no CLI/catalog/MCP/daemon/schema changes).
  - `nix eval --raw .#checks.x86_64-linux.module-eval.drvPath` produced
    `/nix/store/skd3x1pqgigjfsc047rp8y04y6pgfd79-nod-module-eval.drv`; the
    exact derivation was realised with `nix-store --realise
    /nix/store/skd3x1pqgigjfsc047rp8y04y6pgfd79-nod-module-eval.drv --option
    cores 8 --option max-jobs 1` (exit 0, output
    `/nix/store/zpycwjb92mnmlrdla3pbxhngg302l6ch-nod-module-eval`). The
    module-eval fixtures/assertions cover disabled toplevel drv-path equality
    against `disabledModules = [ ./modules/nixos/device-profile.nix ]`,
    rendered upstream fields/backend/login/ports/volumes/user/restart/
    tmpfiles/firewall unchanged, shared fixture JSON equality, archive mode
    (`imageFile`/`pull = "never"`/`name:tag`/no auth), restart `never` no
    backoff, one negative fixture per assertion message, and
    `builtins.tryEval` refusal of a `./pw` passwordFile path literal.
  - `nix build --no-link -L .#checks.x86_64-linux.vm-device-profile` passed
    all phases in **190.61 s** test-script time (KVM; globalTimeout 1200;
    two offline nodes): CNCF distribution TLS registry with test CA and
    runtime htpasswd; deterministic no-IFD push of v1/v2; phase 1 boot without
    secrets fails login and retries without staying failed; phase 2 runtime
    secrets start pinned v1 with `uid=1000`, 64 MiB memory limit, env-file
    marker and `1000:1000` volume file/dir; phase 3 another node reaches
    `0.0.0.0:8081` but not loopback `8080` with firewall active; phase 4
    `podman kill` restarts with persistent counter; phase 5 moving tag v1 to
    v2 content and removing local images still pulls pinned v1 by digest;
    phase 6 v2 specialization runs v2 while keeping data; phase 7 stopped
    registry + switch back to booted v1 starts offline from the local image;
    phase 8 archive specialization loads the store archive offline; phase 9
    random password/env secrets absent from `journalctl -b`, `systemctl show`
    and `/etc` on both nodes, `/run/containers/0/auth.json` root-only `600`;
    phase 10 no nod package (`/[hash]-nod-[0-9]`), no `nod-daemon.service`
    and no `/run/current-system/sw/bin/nod` in the device closure.
  - `git diff --check` passed.
  - Limits: `x86_64-linux` proof, rootful Podman only (no Docker/rootless/
    compose), no IPv6 bind addresses, arbitrary host paths/devices/
    privileges or image pruning, no nod-delivered credentials, no container
    health/rollback/readable errors/offline catch-up (M2.4), no configuration/
    profile generation or forms (CFG-3/M3.1; enrollment `profile` references
    stay opaque), no bit-for-bit reproducibility claim.
- **CFG-2 read-only config check/explain (2026-12-31, local `develop`, run on
  `mob-nb-01`)**:
  - `nix develop --command cargo fmt --all -- --check` passed.
  - `nix develop --command cargo clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Full workspace tests isolated in a private user/mount namespace masking
    `/etc/nod` and `/var/lib/nod` with newline `NIX_CONFIG`
    (`build-users-group =` / `require-drop-supplementary-groups = false`):
    `CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline
    --no-fail-fast -- --skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    exited 0 with **1914 passed, 0 failed, 15 ignored** across 80 test-result
    sections, including the new domain unit/property tests (8 + 7),
    application fake-adapter tests (12), infrastructure fake-Nix integration
    tests (3) and ignored real-Nix test, CLI config contract tests (5),
    feature-filtered MCP tests (11 including the enabled/disabled tool lists
    and direct-call refusal), schema snapshot tests (main 1 + protocol 1, no
    diff after generating the four new CFG-2 snapshots and the additive
    `config` group/ids in `capabilities_list.output.json`), and existing
    `cli_contract` 22/22. The skipped
    `deployment::host_lock::tests::health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    passed separately outside the namespace.
  - Bounded real-Nix fixture test
    `cargo test -p nod-infrastructure --test config_layer_integration --offline
    -- --ignored --nocapture` passed (1 passed, 0 failed; 2.41 s): synthetic
    git repo hand-only flake, paired base/candidate dirty-tree check with
    inventory (no `--path`) and explain with `--base`, no `flake.lock` created
    and no nod state files written.
  - `git diff --check` passed. No NodeConfig/NixOS module change; per spec
    §17.10 no VM, module-eval or `nix build` was required for CFG-2.
  - Residuals (recorded in spec §17 status note and roadmap CFG-2 resolution):
    NixOS adapter `base_view: false` in CFG-2 (superseded by CFG-3 A7:
    `base_view: true` with anchor base view when `nod.intents.enable` exists),
    Nix option metadata has no per-definition priority, level-1 minimal
    `id`/`scope.systems` scan only, no-path inventory bounded by the operation
    budget, opaque evaluator failures mapped without error-text parsing,
    I3/level 4 deferred in default interactive checks (CFG-3 `--full`
    evaluates them).
- **CFG-3 greenfield intent compiler (2027-01-01, local `develop`, run on
  `mob-nb-01`)**:
  - `cargo fmt --all -- --check` passed; `cargo clippy --workspace
    --all-targets -- -D warnings` passed.
  - Full workspace tests isolated with bubblewrap (`--bind / / --tmpfs
    /etc/nod --bind /tmp/opencode/nod-state /var/lib/nod --dev /dev --proc
    /proc`) because host `/etc/nod` and root-owned `/var/lib/nod` cannot be
    used: `cargo test --workspace --quiet` exited 0 with all test binaries
    passing, including `config_propose_service` 5/5, `config_cli` 6/6,
    `nod-application` 527 passed/1 ignored, schema snapshot tests 1+1 and the
    new infrastructure integration tests.
  - Real-Nix ignored fixture tests:
    `cargo test -p nod-infrastructure --test config_layer_integration
    real_nix_cfg3 -- --ignored` passed (3 passed, 0 failed; 6.60 s): loader
    admissibility/closure/base view, untracked intent no false mismatch, and
    full-check levels/attribution (`source_coupling`,
    `cross_system_reference`, `overrules_hand`).
  - Schema snapshots: `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`
    generated `config_propose.{input,output}.json` and updated
    `config_check.{input,output}.json`, `config_explain.output.json` and
    additive `capabilities_list.output.json`; the non-update snapshot test
    passed.
  - `nix build --no-link .#checks.x86_64-linux.intent-loader
    .#checks.x86_64-linux.module-eval` passed (loader v1 conformance fixtures,
    template/loader byte equality, template/hand `drvPath` equality;
    module-eval).
  - `nix build --no-link .#checks.x86_64-linux.vm-config-intents` passed
    (test script finished in 21.64 s, `globalTimeout = 180`; one offline node,
    no registry and no nod package; intent-built toplevel `drvPath` equals the
    hand-written equivalent; container serves with intent env and bound port
    8080, volume counter persists across `podman kill`, health unit required,
    nod package absent from closure). The first cold build took 9m24s; the VM
    script itself took 21.64 s.
  - `git diff --check` passed.
  - Residuals: recorded in roadmap CFG-3 resolution and spec §18 status note
    (in-scope option diffs/brings and I3 dependency paths deferred, literal
    values in the world-readable Nix store, staged drafts without commit or
    journal, existing-repository overlays/selectors/HM/darwin/exclude-module
    are CFG-4+).
- **CFG-4a existing-repository intent compiler (2027-01-01, local `develop`,
  run on `mob-nb-01`, Lix 2.95.4)**:
  - `cargo fmt --all -- --check` and `git diff --check` passed; `cargo clippy
    --workspace --all-targets --offline -- -D warnings` passed.
  - Rust tests passed: `cargo test -p nod-domain` (all, including new
    `config_workspace` unit tests); `cargo test -p nod-application --offline`
    (536 lib + service suites, including `config_existing_repo_service` 9/9
    and `config_propose_service` 5/5); `cargo test -p nod-infrastructure --lib
    config_layer` (28/28 real-Git/evidence/renderer tests);
    `cargo test -p nod --test schema_snapshots` (after `UPDATE_SCHEMAS=1`);
    `cargo test -p nod --test config_cli` 6/6 and `--test mcp_server` 11/11
    (run under a private user/mount namespace masking the host `/etc/nod`
    pinned node config so CLI tests see the sandbox state; no test logic
    changed).
  - Ignored real-Nix e2e:
    `cargo test -p nod-infrastructure --test config_existing_repo_e2e
    --offline -- --ignored --nocapture` passed **1/1 in 15.59 s** (budget
    300 s warm): init scaffold, scripted builder-argument anchor edit,
    read-only verify (coverage complete, inert proof, markers `[]` C/V),
    shadowed/locked pre-write refusals and conflict revert, combined
    set/add/override proposal with evidence, commit, plain `nix eval` drvPath
    at the committed revision with a nodless PATH equal to hand-written
    equivalent, undo+commit restoring base drvPath, reapply, export bytes
    equal to frozen file, freeze drvPath equality, `flake.lock` unchanged.
  - Pure Nix checks evaluated (asserts evaluated at eval time; `.drvPath`
    evaluated via a temporary `/tmp/opencode/nod-flake-check` copy with no
    `builtins.getFlake` on the checkout):
    `path:/tmp/opencode/nod-flake-check#checks.x86_64-linux.intent-existing-repo.drvPath`
    (plus `intent-loader` and `module-eval`) evaluated successfully; direct
    `nix eval` of `tests/intent-existing-repo-check.nix` returned `"ok"`.
    `checks.intent-existing-repo` covers host table, shared builder with
    builder-argument anchor, scanned modules, cross-system reference,
    intent==hand drvPath, frozen fixture==intent drvPath, conflict/override
    vs `mkForce`/half-anchored failures and no nod flake input.
  - Unverified/deferred for local reasons: `vm-config-intents` not rerun
    (no NodeConfig/NixOS module change; existing CFG-3 proof unchanged);
    `checks.module-eval`/`intent-loader` drvPaths evaluated but their
    runCommand derivations not built; optional nixfiles scratch 5-host
    propose/freeze timing measurement not run (no scratch checkout used);
    `checks.intent-existing-repo` assertion fixture evaluated, final check
    derivation not built.
  - Residuals/limits: freeze refuses source-coupled repositories (4/9 CFG-1
    evidence repos); `--verify` warning does not attribute source coupling
    versus plumbing; no apply gate/push/PR/forge; no nod audit record; crash
    mid-write leaves staged drafts; CFG-4b (schema/loader v2), CFG-4c (hand
    boundary/rollout) and CFG-4d (repo-own preference/in-scope diff) remain
    parked/on trigger. Catalog counts: 69 default/67 MCP/35 read-only
    unchanged; gate enabled 76 catalog/70 MCP/38 read-only.
- **CFG-4b intent schema v2 + loader v2 (2027-01-01, local `develop`, run on `mob-nb-01`, Lix 2.95.4)**:
  - `cargo fmt --all -- --check`, `git diff --check` and
    `cargo clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Rust tests: `cargo test -p nod-domain --lib` **505 passed** (including new
    v2 golden/canonical/ids/snapshot/claim/selector/package/drift/gate tests),
    `config_intent_properties` **5 passed** and `config_layer_properties`
    **7 passed**; `cargo test -p nod-application --lib` **536 passed**;
    `config_existing_repo_service` **13 passed** (adds loader-upgrade
    equivalence/refusals, v2 exclusion/fallout/module-graph, snapshot
    override/remove/selector/refresh, package admission error tests) and
    `config_propose_service` **5 passed**; `cargo test -p nod-infrastructure
    --lib` **457 passed**; `config_layer_integration` **3 passed/4 ignored**;
    `cargo test -p nod --test config_cli` **6/6**, `cli_contract` **22/22**,
    `mcp_server` **11/11**, `schema_snapshots` **2/2** (after
    `UPDATE_SCHEMAS=1`; CLI/MCP tests run under private user/mount namespace
    masking host `/etc/nod` and `/var/lib/nod`, as in CFG-4a).
  - Ignored real-Nix e2e: `cargo test -p nod-infrastructure --test
    config_v2_e2e --offline -- --ignored --nocapture` **1/1 passed in 36.48 s
    warm** (300 s budget): v1 loader fixture upgraded with `init --upgrade`
    and equal P/Q drvPaths; exclude-module unconfirmed fallout reverted with
    `optRemoved` reported, confirmed exclusion kept/committed; snapshot
    remove + tag selector + package add kept/committed; package-list
    remove refused `value_kind_unsupported`; selector refreshed after host
    tag move from alpha to beta and committed; plain `nix eval` drvPaths with
    nodless PATH equal the hand-written equivalent for both systems; export
    bytes equal freeze output; post-freeze drvPaths equal hand; `flake.lock`
    unchanged. Existing `config_existing_repo_e2e` re-run **1/1 passed in
    16.26 s** (v1 intents under upgraded v2 loader flow unchanged).
  - Pure Nix checks (committed `HEAD` via offline `git+file://` input, no
    `builtins.getFlake` on the checkout): `checks.intent-loader-v2` (v1
    intents under v2, repo_path
    top-level/nested exclusion, base-view exclusions restored, hand
    `enable=false` marker, modules_path exclusion, missing/nod path throws,
    freeze validation, selector validation/dispatch independence, package
    fixture via `_module.args.pkgs` with missing/non-derivation failures,
    unknown kind/schema 3 failures, v2 bytes equal template copy, template
    device v1-intents same drvPath under v1/v2), `checks.intent-existing-repo-v2`
    (real `nixosSystem` path identity, stored selector systems, frozen v2
    fixture equal intent build, no nod flake input), `checks.intent-loader`
    and `checks.intent-existing-repo` evaluated/built successfully.
  - VM check: `nix build --no-link --offline
    'git+file:///home/philipp/dev/nod#checks.x86_64-linux.vm-config-intents'`
    passed on committed `HEAD`; test script finished in **26.03 s** (180 s
    budget) with all phases passed (intent-built toplevel equals hand drvPath,
    container health/env/port/volume, no nod package in closure).
  - `nix eval --raw --offline
    'git+file:///home/philipp/dev/nod#checks.x86_64-linux.module-eval.drvPath'`
    succeeded (`/nix/store/421ysab0a4vsi0ass7s6sx6g0lqx0ry2-nod-module-eval.drv`);
    the check was evaluated, not built (no NodeConfig/NixOS module/`.nod.toml`
    change).
  - Unverified/deferred: optional nixfiles 5-host propose/register timing not
    run; CppNix lazy-trees `repo_path` path-key identity untested; full
    workspace test suite was not completed on this constrained host (the
    listed library/property/service/integration/config/CLI/MCP/schema suites
    ran and passed; a full `cargo test --workspace` run was interrupted after
    long incremental test-crate compilation). Host `/etc/nod/node.toml` pins
    an identity without a readable key; CLI tests require the namespace mask
    used above.
  - Limits: upgrade refuses source-coupled repositories; exclusions require
    `evalModules.graph`; module-key exclusion, package refs into flake
    inputs/outputs, package-list override/remove, name-glob/group/include-
    exclude selectors, secret/block/template/default kinds, HM/darwin,
    CFG-4c/CFG-4d and push/PR/forge/apply gate remain deferred; selector
    intents do not follow label changes until `refresh` (CI `check --full`
    reports drift); policy v1 unchanged and cannot distinguish
    exclude-module; no audit record.

- **Base/runtime update path and boot assessment (2027-01-01, local
  `develop`, run on `mob-nb-01`)**:
  - `cargo fmt --all -- --check` and `git diff --check` passed.
  - `CARGO_TARGET_DIR=/tmp/opencode/clippy-target CARGO_BUILD_JOBS=4 cargo
    clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Full workspace tests isolated with `unshare -Urm` and fresh tmpfs on
    `/etc/nod` and `/var/lib/nod`:
    `CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 cargo test --workspace --offline
    --no-fail-fast -- --skip
    health_lock_treats_a_missing_unwritable_lock_file_as_unlocked` exited 0
    with **2090 passed, 0 failed, 18 ignored across 88 test-result sections**.
    The skipped host-lock permission test was run separately as the non-root
    user and passed (1 passed, 448 filtered out); it cannot pass inside the
    fake-root namespace because root bypasses the 0555 directory permission.
    Includes main and protocol schema snapshots, `state_compat` 13/13,
    `boot_assessment` 9/9 (including the fallback activation idempotency-key
    regression test for distinct failed targets sharing a booted closure),
    and CLI/MCP/schema contracts. Log:
    `/tmp/opencode/workspace-test-adr099-2.log`.
  - `CARGO_BUILD_JOBS=4 cargo test --test state_compat --offline` passed
    13/13; `cargo test --test schema_snapshots --offline` and `cargo test -p
    nod-protocol --test schema_snapshots --offline` passed 1/1 each with no
    schema diff.
  - `bash tests/boot-check-script.sh modules/nixos/boot-check.sh
    modules/nixos/boot-recover.sh` passed; flake check `boot-check-script`
    built (`/nix/store/lfk3sfnn3r5s4vqrbxwxv97cgjzvz1b7-nod-boot-check-script`).
  - `nix eval --raw .#checks.x86_64-linux.module-eval.drvPath` succeeded
    (`/nix/store/avys454hm5iifm230dp7955vvk153kj6-nod-module-eval.drv`) and
    `nix build --no-link --print-out-paths --max-jobs 4
    .#checks.x86_64-linux.module-eval` built
    `/nix/store/4y4r11lmi3lvafg5wjv5vfpqkbq6zi7r-nod-module-eval` (nod package
    `/nix/store/6mk3pmmwfz968lgz3b2mvnbm4ywpzxck-nod-7.2.1`; boot-assessment
    fixtures/assertions and ExecStart/contract greps; log
    `/tmp/opencode/module-eval-build.log`). It ran on the working tree whose
    code matches the final commits; the later verification-matrix evidence
    edit is documentation only.
  - `nix build --no-link -L --max-jobs 4 .#checks.x86_64-linux.vm-base-update`
    passed (test script finished in 475.43 s) covering P1 first boot/bless
    with `canTouchEfiVariables=false`, P2 v2 closure update with
    `boot_change_pending`, manual reboot and state preserved, P3 v3 initrd
    panic fallback/quarantine/event/audit/status/profile moved back and
    re-delivery refused, P4 v4 broken nod live switch recovered by
    `nod-boot-recover` while tries remain and exhausted-with-fallback with
    profile moved back, and P5 v5 opt-in automatic reboot with
    `boot_verified`. It ran on the working tree whose code matches the final
    commits; later changes were documentation/evidence only. Log:
    `/tmp/opencode/vm-base-update-build18.log`.
- **7.2.1 release gate and five-host rollout (2026-12-31, `mob-nb-01` / fleet)**:
  - Release commit `ef2a0d233ab1ca19f4ea06b434327abe009fedcf` (`v7.2.1`, tag and
    GitHub release verified). Standard gate at exact commit: fmt, clippy
    `--all-targets -D warnings`, isolated workspace tests **1855 passed, 0
    failed, 14 ignored** (76 suites), schema snapshots 2/2, `git diff
    --check`, `nix build .#default` → `nod 7.2.1`, `module-eval`; all 15 flake
    checks (`module-eval`, `providers`, 13 VM checks) passed sequentially
    (~26m40s; `vm-fleet` passed twice including rebuild after the transport
    fix).
  - nixfiles `main` pin `ed993e4c456d386e2247de93cd9c56cf856eadb2` passed its
    gate (fmt/deadnix/statix, 29 flake checks). Rollout epoch 41 completed at
    `5b0c5761ec335fd8c4493f4724763ca118aaf9dd` (nixfiles advanced by an
    unrelated OpenChamber change); share state version 3
    `last_applied_rev == last_verified_rev == 5b0c5761…`, verified history
    includes `ed993e4c` and `5b0c5761`.
  - Live per-host checks all five hosts (`cld-edge-01`, `cld-ops-01`,
    `hom-srv-01`, `hom-wrk-01`, `mob-nb-01`): `nod 7.2.1`, daemon `active`,
    0 failed units, `standalone_port_range` `start = 4101`/`end = 4109`,
    mesh-only UDP 4100–4109 nft rules (2 matches: IPv4+IPv6), daemon/port
    4100 listener; `hom-wrk-01` came online and caught up automatically to
    closure `skd1rxm…`.
  - `nod sync status --all --drift --json` on `cld-ops-01`: rc 0, empty
    stderr, `ok:true`, local/remote/applied/verified = `5b0c5761…`; all five
    hosts `pending:false`, `drifted:false`, `unreachable:false`,
    `health.verdict:healthy`, `current == target`.
  - Daemon journal records `installed verified integration snapshot
    revision=5b0c5761… integrations=2`; Authentik `cld-edge-01`
    `authentik-provider-directory.service` `Result=success` and
    `verified 31/31` (latest 2026-12-31 07:39:43 +01:00).
  - Earlier live one-shot `nod build` on `cld-ops-01` (7.2.1 binary, at
    `ed993e4c`) bound port 4101 while the daemon held 4100, with no
    `AddressInUse`/ungraceful-drop stderr; the 5b0c5761 change is unrelated to
    nod. `mob-nb-01` OpenChamber was restarted by the operator during the
    session (PID/start changed from the old baseline, service active);
    swapfile 32G active, directives 01+02 unchanged, Nix defaults unchanged.
  - Residual: none for `REL-3`; earlier 30-minute watcher timeout is
    superseded by the live five-host verification.
- **M1.1 `nod iso --format` fix (2026-12-31, unreleased local `develop`
  commit, run on `mob-nb-01`)**:
  - `nix develop --offline -c cargo fmt --all -- --check` passed.
  - `nix develop --offline -c cargo clippy --workspace --all-targets --offline -- -D warnings` passed.
  - Targeted tests passed: `cargo test --offline -p nod-domain provision::tests`
    (4 passed), `cargo test --offline -p nod-infrastructure provision::iso_builder`
    (4 passed), `cargo test --offline --lib commands::iso::tests` (3 passed).
  - `cargo test --offline --test schema_snapshots` and
    `cargo test --offline -p nod-protocol --test schema_snapshots` passed with
    no schema diff (DTOs unchanged).
  - Full workspace tests isolated in a private user/mount namespace masking
    `/etc/nod` and `/var/lib/nod` with newline `NIX_CONFIG`
    (`build-users-group =` / `require-drop-supplementary-groups = false`), and
    `--skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    (required inside the user namespace; passed separately outside it):
    `CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline
    --no-fail-fast -- --skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    exited 0 with **1863 passed, 0 failed, 14 ignored** across 76 test-result
    sections, including `cli_contract` 22/22 with
    `iso_rejects_unsupported_format_without_invoking_nix` (the CLI command
    test needs the isolated `/etc/nod` because the host system policy denies
    `cli_iso`). The skipped
    `deployment::host_lock::tests::health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
    passed separately outside the namespace.
  - `git diff --check` passed.
  - No VM/boot check was run (no NixOS image fixture in this change); version
    and release notes remain unreleased (no version bump).
- **Slice 9 full 15-check gate (2026-12-27, code commit `db4dca0`; see follow-up targeted/full verification below)**:
  `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets
  --offline -- -D warnings` passed. `cargo test --workspace --no-fail-fast
  --offline -- --skip health_lock_treats_a_missing_unwritable_lock_file_as_unlocked`
  run in a private user/mount namespace with an empty `/etc/nod` and
  `NIX_CONFIG="build-users-group =\nrequire-drop-supplementary-groups = false"`
  = **1591 passed, 0 failed, 14 ignored**; the skipped
  `health_lock_treats_a_missing_unwritable_lock_file_as_unlocked` test passed
  separately outside the namespace (host CLI/daemon tests need an isolated
  `/etc/nod`; custom-store ownership tests need the host user namespace).
  Both schema snapshot suites (`schema_snapshots_match_committed_files` and
  `protocol_schema_snapshots_match_committed_files`) passed with no schema
  changes. The 14 ignored tests include the manual release/cache benchmarks
  and Nix/network-gated suites; their commands are documented in the benchmark
  and test files.
  The release store-path benchmark (`cargo test --release -p nod-infrastructure
  --test store_path_benchmark -- --ignored --nocapture`) passed and is
  recorded in
  [store-path-benchmark.md](performance/store-path-benchmark.md); the 5
  ignored distributed-build release benchmarks remain recorded in
  [distributed-build-benchmark.md](performance/distributed-build-benchmark.md).
  `nix build .#default --no-link --print-out-paths` produced
  `/nix/store/7qczjhf8i2q05sq7lqg1fw3gkb26lf4w-nod-5.0.3` (`bin/nod --version`
  reports `nod 5.0.3`), and `nix flake check --max-jobs 1` passed all 15
  checks in 13m47s. All 13 VM checks booted and passed: `vm-daemon` 17.00 s,
  `vm-fleet` 20.90 s, `vm-gitops-build` 34.69 s, `vm-gitops-pull` 27.34 s,
  `vm-gitops-distributed` 324.32 s, `vm-gitops-federation` 51.84 s,
  `vm-store-path` 55.38 s, `vm-artifacts` 11.64 s, `vm-cache` 22.49 s,
  `vm-cache-peer` 25.25 s, `vm-cache-rollout` 25.11 s, `vm-cache-build`
  14.49 s, `vm-cache-fleet` 39.97 s (test script times). The optional
  >8 GiB `vm-store-path-heavy` check was also run with the pinned final nod
  build and passed: a 9 GiB sparse store path (`bytes_missing` 9,663,676,528)
  streamed/imported in 437.83 s (7m27s total) with `nix-store --verify-path`
  passing and the GC root pointing at the imported path; FastCDC deduplication
  meant only 1,098,166 unique chunk bytes were fetched. The flake metadata
  regression test parses the captured NixOS-module host metadata shape with
  camelCase `nod.node` keys and `"build": null`; source-snapshot tests cover
  CppNix `nix flake prefetch` materialization when `nix flake metadata`
  reports a missing path.
- **Slice 9 follow-up verification (bounded parallel path pulls, disk-backed closure plan, builder early-failure recovery)**:
  `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets
  --offline -- -D warnings` passed. The full workspace suite was run in a
  private user/mount namespace with an empty `/etc/nod` and newline
  `NIX_CONFIG` (`build-users-group =` / `require-drop-supplementary-groups =
  false`): **1600 passed, 0 failed, 14 ignored** with
  `health_lock_treats_a_missing_unwritable_lock_file_as_unlocked` skipped in
  the namespace and passed separately outside it; no real-Nix tests were
  skipped. Schema snapshots passed with no schema changes. The release
  store-path benchmark passed (22.88 s) with the updated results in
  [store-path-benchmark.md](performance/store-path-benchmark.md).
  `nix build .#default --no-link --print-out-paths` produced
  `/nix/store/7amnkgcgjvk23z8kf8v9f35wl0lnx2zq-nod-5.0.3` (`nod 5.0.3`).
  Targeted VM checks with that pinned build passed: `vm-store-path` 55.68 s,
  `vm-gitops-build` 33.13 s, `vm-gitops-pull` 28.07 s,
  `vm-gitops-distributed` 360.69 s, `vm-gitops-federation` 58.76 s,
  `vm-cache-peer` 25.19 s, `vm-cache-rollout` 26.03 s, `vm-artifacts` 11.53 s.
  `vm-gitops-federation` was run concurrently with `vm-gitops-distributed`
  (10 QEMU machines) to reproduce the previous parallel-load scenario and
  passed. The final post-slice-10 full 15-check `nix flake check` gate and
  full workspace suite were subsequently recorded on code commit `bc721a0`
  in the final evidence bullet below.
- **Security/review follow-up verification (`50391d6`, 2026-12-27)**:
  full workspace suite **1622 tests passed**, schema snapshot suites passed,
  `module-eval` passed, and all 13 targeted VM checks passed (after small VM
  test disks set `[store.staging].min_free_bytes = 0`). This run covered the
  security-fix series through `c41694b..50391d6`.
- **Review-fix full gate (`c1cbcf8`, 2026-12-27)**: full 15-check
  `nix flake check` passed (`providers`, `module-eval` and all 13 VMs), the
  full workspace test suite passed, and both schema snapshot suites matched.
  This run covered the review-fix series through `c1cbcf8`.
- **Module assertion verification (`b42675c`, 2026-12-27)**: `cargo fmt` and
  `cargo clippy` passed, `module-eval` passed (including identity/Iroh
  assertions for `store.pull`, target pulls, builders and `build.execute`
  nodes), node-config tests passed and schema snapshots matched. This is the
  code commit on which the follow-up documentation edits are based; the final
  post-doc full gate ran on `bc721a0` and is recorded below.
- **Final post-doc full gate (`bc721a0`, 2026-12-27)** — run by the lead on
  `hom-wrk-01` on exact code commit
  `bc721a08846600af0744978c32dd0ff583da131d`; the subsequent final-evidence
  documentation commit is docs-only (no embedded guide, binary, product code,
  tests or schema changes):
  - `cargo fmt --all -- --check` passed.
  - `cargo clippy --offline --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with no host config: `cargo test --workspace --offline
    --no-fail-fast` exited 0 with **1640 passed, 0 failed, 14 ignored**
    across 74 test-result sections (including the host-lock test,
    `cli_contract` 21/21 and `mcp_server` 10/10); no schema diff.
  - `cargo test --offline --test schema_snapshots`: 2 passed, no schema diff.
  - `nix build --offline --no-link .#default` exited 0 and produced
    `/nix/store/ainy71sj7nqq3cdkflbgws0jchi26nsy-nod-5.0.3`.
  - `nix flake check --offline -L` exited 0 in 10m42s with all 15 checks
    passing and no retries/flakes: `providers`, `module-eval` and 13 VMs
    (`vm-daemon` 47.78 s, `vm-fleet` 86.26 s, `vm-artifacts` 63.88 s,
    `vm-gitops-pull` 81.72 s, `vm-cache-fleet` 147.35 s, `vm-cache`
    157.97 s, `vm-cache-build` 64.40 s, `vm-gitops-build` 115.22 s,
    `vm-cache-rollout` 195.47 s, `vm-cache-peer` 191.39 s, `vm-store-path`
    225.33 s, `vm-gitops-federation` 111.77 s, `vm-gitops-distributed`
    444.54 s).
  - Logs: `/tmp/opencode/final-gate-{fmt,clippy,workspace-tests,schema-snapshots,nix-build-default,flake-check}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate and historical manual evidence stays separate.
- **6.0.0 release gate (`2026-12-27`)** — run on the exact 6.0.0 release
  commit on `hom-wrk-01`; the release commit changes package versions and
  release documentation, with product code matching `bc721a0`:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod`: `cargo test --workspace --offline --no-fail-fast` exited
    0 with **1640 passed, 0 failed, 14 ignored** across 74 test-result
    sections; no schema diff.
  - `cargo test --offline --test schema_snapshots`: 2 passed, no schema diff.
  - `nix build --offline --no-link --print-out-paths .#default` exited 0 and
    produced `...-nod-6.0.0`; `bin/nod --version` reports `nod 6.0.0`.
  - `nix flake check --offline -L` exited 0 with all 15 checks passing:
    `providers`, `module-eval` and 13 VMs (`vm-daemon`, `vm-fleet`,
    `vm-artifacts`, `vm-gitops-pull`, `vm-gitops-federation`,
    `vm-gitops-build`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
    `vm-cache-build`, `vm-cache-fleet`, `vm-store-path`,
    `vm-gitops-distributed`).
  - Logs: `/tmp/opencode/release-6.0.0-{fmt,clippy,workspace-tests,schema-snapshots,nix-build-default,flake-check}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **6.0.1 release gate (`2026-12-28`)** — run on the exact 6.0.1 release
  commit on `hom-wrk-01`; the release commit changes package versions and
  release documentation after the deriver-provenance fix:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod`: `cargo test --workspace --offline --no-fail-fast` exited
    0 with **1644 passed, 0 failed, 14 ignored** across 74 test-result
    sections; no schema diff.
  - `cargo test --offline --test schema_snapshots`: 2 passed, no schema diff.
  - `nix build --offline --no-link --print-out-paths .#default` exited 0 and
    produced `...-nod-6.0.1`; `bin/nod --version` reports `nod 6.0.1`.
  - `nix flake check --offline -L` exited 0 with all 15 checks passing:
    `providers`, `module-eval` and 13 VMs (`vm-daemon`, `vm-fleet`,
    `vm-artifacts`, `vm-gitops-pull`, `vm-gitops-federation`,
    `vm-gitops-build`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
    `vm-cache-build`, `vm-cache-fleet`, `vm-store-path`,
    `vm-gitops-distributed`).
  - Logs: `/tmp/opencode/release-6.0.1-{fmt,clippy,workspace-tests,schema-snapshots,nix-build-default,flake-check}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **6.0.2 release gate (`2026-12-28`)** — run on the exact 6.0.2 release
  commit on `hom-wrk-01`; the release commit changes package versions and
  release documentation after the store-path busy retry/backoff, restart-safe
  activation/rollback, journal recovery, remote activation reconciliation and
  stale terminal rollout fixes:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped: `cargo test --workspace --offline
    --no-fail-fast` exited 0 with **1667 passed, 0 failed, 14 ignored**
    and no schema diff.
  - Both contract schema snapshot suites passed (2 tests) with no diff.
  - `nix build --offline --no-link --print-out-paths .#default` exited 0 and
    produced `...-nod-6.0.2`; `bin/nod --version` reports `nod 6.0.2`.
  - `nix flake check --offline -L` exited 0 with all 15 checks passing:
    `providers`, `module-eval` and 13 VMs (`vm-daemon`, `vm-fleet`,
    `vm-artifacts`, `vm-gitops-pull`, `vm-gitops-federation`,
    `vm-gitops-build`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
    `vm-cache-build`, `vm-cache-fleet`, `vm-store-path`,
    `vm-gitops-distributed`).
  - Logs: `/tmp/opencode/release-6.0.2-{fmt,clippy,workspace-tests,schema-snapshots,nix-build-default,flake-check}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **6.0.3 release gate (`2026-12-28`)** — run on the exact 6.0.3 release
  commit on `hom-wrk-01`; the release commit changes package versions and
  release documentation after the failed `store.pull` journal retry fix
  (ADR-086):
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped: `cargo test --workspace --offline
    --no-fail-fast` exited 0 with **1673 passed, 0 failed, 14 ignored**
    and no schema diff.
  - Both contract schema snapshot suites passed (2 tests) with no diff.
  - `nix build --offline --no-link --print-out-paths .#default` exited 0 and
    produced `...-nod-6.0.3`; `bin/nod --version` reports `nod 6.0.3`.
  - `nix flake check --offline -L` exited 0 with all 15 checks passing:
    `providers`, `module-eval` and 13 VMs (`vm-daemon`, `vm-fleet`,
    `vm-artifacts`, `vm-gitops-pull`, `vm-gitops-federation`,
    `vm-gitops-build`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
    `vm-cache-build`, `vm-cache-fleet`, `vm-store-path`,
    `vm-gitops-distributed`).
  - Logs: `/tmp/opencode/release-6.0.3-{fmt,clippy,workspace-tests,schema-snapshots,nix-build-default,flake-check}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **6.0.4 release gate (`2026-12-28`)** — run on the exact 6.0.4 release
  commit on `hom-wrk-01`; the release commit changes package versions and
  release documentation after the store-pull progress/default keepalive,
  bounded self-switch service shutdown, persistent activation record and
  resumed health/rollout reconciliation fixes (ADR-087):
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped: `cargo test --workspace --offline
    --no-fail-fast` exited 0 with **1682 passed, 0 failed, 14 ignored**
    and no schema diff.
  - Both contract schema snapshot suites passed (2 tests) with no diff.
  - `nix build --offline --no-link --print-out-paths .#default` exited 0 and
    produced `...-nod-6.0.4`; `bin/nod --version` reports `nod 6.0.4`.
  - `nix flake check --offline -L` exited 0 with all 15 checks passing:
    `providers`, `module-eval` and 13 VMs (`vm-daemon`, `vm-fleet`,
    `vm-artifacts`, `vm-gitops-pull`, `vm-gitops-federation`,
    `vm-gitops-build`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
    `vm-cache-build`, `vm-cache-fleet`, `vm-store-path`,
    `vm-gitops-distributed`).
  - Logs: `/tmp/opencode/release-6.0.4-{fmt,clippy,workspace-tests,schema-snapshots,nix-build-default,flake-check}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **7.0.0 release gate (`2026-12-29`)** — run on the exact 7.0.0 release
  commit on `mob-nb-01`; the release commit changes package versions and
  release documentation after the integration/provider protocol v2 and
  rollout/rollback work, with product code matching `7a1114c`:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped
    (`cargo test --workspace --offline --no-fail-fast`) exited 0 with
    **1774 passed, 0 failed, 14 ignored** and no schema diff.
  - `cargo test --offline --test schema_snapshots` passed both contract
    snapshot suites (main and protocol; 2 tests) with no diff.
  - `git diff --check` passed.
  - `nix build --offline --no-link --print-out-paths .#default` exited 0 and
    produced `...-nod-7.0.0`; `bin/nod --version` reports `nod 7.0.0`.
  - `nix build --offline .#checks.x86_64-linux.module-eval` and
    `.#checks.x86_64-linux.providers` built and passed at the 7.0.0 release
    commit. All 15 flake checks (`providers`, `module-eval` and the 13 offline
    NixOS VM checks) were built and passed individually at `7a1114c` (same
    product code); the 13 VM checks were not rerun at the release commit. A
    single-process `nix flake check` was not run on `mob-nb-01`: it exceeds the
    host's 10 GiB memory cap and was OOM-killed, so no full single-process
    `nix flake check` pass is claimed for 7.0.0.
  - Logs: `/tmp/opencode/release-7.0.0-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval,providers}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **7.1.0 release gate (`2026-12-30`)** — run on the exact 7.1.0 release
  commit on `mob-nb-01`; the release commit changes package versions and
  release documentation after the availability/verification and transport
  work, with product code matching `d385dfb`:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped
    (`CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline --no-fail-fast`)
    exited 0 with **1807 passed, 0 failed, 14 ignored** and no schema diff.
  - `cargo test --offline --test schema_snapshots` passed both contract
    snapshot suites (main and protocol; 2 tests) with no diff.
  - `git diff --check` passed.
  - `nix build .#default --offline --no-link --print-out-paths` exited 0 and
    produced `...-nod-7.1.0`; `bin/nod --version` reports `nod 7.1.0`.
  - `nix build .#checks.x86_64-linux.module-eval` passed at the 7.1.0 release
    commit. The 13 offline NixOS VM checks and the `providers` check were not
    rerun at the release commit; a single-process `nix flake check` was not
    run on `mob-nb-01` because it exceeds the host's memory limits, so no full
    single-process `nix flake check` pass is claimed for 7.1.0.
  - Logs: `/tmp/opencode/release-7.1.0-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **7.1.1 release gate (`2026-12-30`)** — run on the exact 7.1.1 release
  commit on `mob-nb-01`; the release commit changes package versions and
  release documentation after the client-port, sync-status-detail and git-PATH
  fixes, with product code matching `c3ce693`:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped
    (`CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline --no-fail-fast`)
    exited 0 with **1818 passed, 0 failed, 14 ignored** and no schema diff.
  - `cargo test --offline --test schema_snapshots` passed both contract
    snapshot suites (main and protocol; 2 tests) with no diff.
  - `git diff --check` passed.
  - `nix build .#default --offline --no-link --print-out-paths` exited 0 and
    produced `...-nod-7.1.1`; `bin/nod --version` reports `nod 7.1.1`.
  - `nix build .#checks.x86_64-linux.module-eval` passed at the 7.1.1 release
    commit. The 13 offline NixOS VM checks and the `providers` check were not
    rerun at the release commit; a single-process `nix flake check` was not
    run on `mob-nb-01` because it exceeds the host's memory limits, so no full
    single-process `nix flake check` pass is claimed for 7.1.1.
  - Logs: `/tmp/opencode/release-7.1.1-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **7.2.0 release gate (`2026-12-30`)** — run on the exact 7.2.0 release
  commit on `mob-nb-01`; the release commit changes package versions and
  release documentation after the standalone serving port range/in-band ticket
  and CLI endpoint shutdown work, with product code matching `d459e9a`:
  - `nix develop --offline --command cargo fmt --all -- --check` passed.
  - `nix develop --offline --command cargo clippy --offline --workspace --all-targets -- -D warnings` passed.
  - Full workspace tests isolated in a mount namespace masking `/etc/nod` and
    `/var/lib/nod` with capabilities dropped
    (`CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=4 cargo test --workspace --offline --no-fail-fast`)
    exited 0 with **1843 passed, 0 failed, 14 ignored** and no schema diff.
  - `cargo test --offline --test schema_snapshots` passed both contract
    snapshot suites (main and protocol; 2 tests) with no diff.
  - `git diff --check` passed.
  - `nix build .#default --offline --no-link --print-out-paths` exited 0 and
    produced `...-nod-7.2.0`; `bin/nod --version` reports `nod 7.2.0`.
  - `nix build .#checks.x86_64-linux.module-eval` passed at the 7.2.0 release
    commit. The 13 offline NixOS VM checks and the `providers` check were not
    rerun at the release commit; a single-process `nix flake check` was not
    run on `mob-nb-01` because it exceeds the host's memory limits, so no full
    single-process `nix flake check` pass is claimed for 7.2.0.
  - Logs: `/tmp/opencode/release-7.2.0-{fmt,clippy,workspace-tests,schema-snapshots,diff-check,nix-build-default,module-eval}.log`.
    The optional >8 GiB `vm-store-path-heavy` check remains excluded from the
    default gate.
- **Distributed build coverage**: D0 spike evidence/classification, D1
  graph/plan/SPI/Nix local adapter, D2 protocol/leases/worker/campaign/
  CLI/catalog, D3 GitOps integration/RebuildVerify/federation and D4
  hardening/property/fuzz/agnosticism/benchmarks are mapped in the rows above;
  real multi-node proofs are `vm-gitops-distributed` and
  `vm-gitops-federation` (plus local Iroh graph transfer test
  `build_artifact_transfer.rs`).

## Explicit gaps and deferrals

- **Hosted SaaS platform logic**: namespace quotas, HTTP auth/rate/body limits and
  usage/metering ports are implemented in core; platform billing/overage,
  tenant provisioning/AuthN, hosted UI/DB/queues and per-provider S3 remain in
  the later SaaS service (separate repo).
- **Fuzz targets**: the repository has no cargo-fuzz infrastructure; deterministic
  bounded property tests and a seeded fuzz harness (`cache_fuzz_harness.rs` over
  chunk/manifest/narinfo/NAR/index/HTTP framing entry points) were added instead.
  A future `fuzz/` workspace/soak campaign can reuse the same entry points
  without changing the normal gate.
- **Public relay / WAN benchmarks**: tests use loopback and local self-hosted
  relays only; no public relays are contacted. Performance numbers are loopback
  baseline measurements, not WAN/relay benchmarks.
- **Production TLS gateway / SaaS gateway deployment**: TLS fallback is verified
  with the in-repo loopback mTLS/HTTP2 test gateway; coordinator/gateway topology
  uses the in-repo harness. No hosted gateway or SaaS API/UI/auth/DB/billing is
  implemented.
- **Network-change / NAT rebinding / IPv6-only**: Iroh reconnect, relay outage and
  failover are covered on loopback/local relay; OS-level network switching,
  symmetric NAT/CGNAT and IPv6-only environments need host/VM network harnesses
  and remain a future hardening item.
- **VM disk-full and large store path**: large transfer/resume and disk-full
  preflight are covered in integration tests with real Nix stores/custom roots;
  `vm-store-path`/`vm-artifacts` cover real core store-path transfer over
  direct Iroh, the optional `vm-store-path-heavy` check validates a 9 GiB
  sparse store path, and no VM check intentionally fills a VM disk. CppNix is
  not live-tested (Lix 2.95.4 tested; JSON shapes for newer Nix handled).
- **VM TLS fallback/coordinator harness**: both use the in-repo `nod-test-harness`
  binary installed under `$out/libexec/nod/` rather than a production service.
- **Base/runtime update proof limits (ADR-099)**: `vm-base-update` is QEMU
  `x86_64-linux` only and injects a panic/initrd panic rather than a real
  kernel/initrd defect; hardware watchdog, real firmware quirks, hangs without
  a watchdog, ESP vfat write power loss and broken systemd-boot updates are
  not proven (M3.2/documented). N-1 binary skew is covered by committed 7.2.1
  state fixtures (`tests/state_compat.rs`) and payload builders, not by
  booting an old nod binary in the VM; pending-reboot/fallback UI belongs to
  the service repository.
- **Long-running soak/leak testing**: not part of the normal gate; the ignored
  performance harnesses are suitable for repeated soak runs.
- **I9 documentation handoff**: completed with ADRs 058–070, the new/updated
  specs under `docs/spec/`, `docs/reference/configuration.md`, README,
  architecture/roadmap, provider authoring and the embedded
  `docs/agent-guide.md`; obsolete SSH/agentless specs were removed and
  historical ADRs annotated.
- **I10 cache scope (I10a–I10c)**: namespace cache engine (FastCDC/BLAKE3
  chunks, canonical manifests/narinfo, redb index, local/S3 storage, opt-in
  Nix HTTP frontend, trust/conflict/PoP/signing, pins/GC/export/delete/index
  rebuild, key rotation/retirement/revocation); Tier 0 on-demand serving with
  GC-root leases, bounded Tier 1 staging, explicit trusted peer grants,
  multi-source fetch with Tier 0/Tier 1b/Tier 2/upstream fallback,
  coordinator/configured availability hints, earlier-wave/previous-generation
  source preference and load caps, policy-gated `cache_prefetch`/`nod cache
  prefetch`, optional hard-quota evictable Tier 1b `cache.peer` cache (no
  pins); policy-gated build-through via trusted `exec.build`/`store.serve`
  builders with zero-trust verification/negative cache/limits; optional
  S3-compatible object storage behind the storage port with conformance/
  conditional writes/ETag/read-your-writes/error mapping and index rebuild;
  non-destructive `cache scrub` + destructive approval-gated `cache repair`
  with periodic daemon schedule and NixOS module options; failure-injection/
  property/model/fuzz tests, `vm-cache*` VM checks including `vm-cache-fleet`
  and the ignored cache/HTTP-vs-native/Iroh benchmark suite; documentation
  pass complete (ADRs 072–074, three authoritative cache specs, operations
  guide and positioning/limits). Remaining explicit limits/future work: cache
  TLS termination (reverse proxy expected), xz/bzip2 codecs, multi-writer S3
  coordination beyond the documented single-writer-per-namespace/rebuildable-
  index contract, a cargo-fuzz workspace/soak campaign, real-cloud S3 tests,
  public discovery/DHT/mDNS (deliberately absent) and public-relay/WAN
  benchmarks; no SaaS/billing/UI exists in core.
- **GitOps 2.0 scope and limits (G4)**: `nod daemon` runtime-only/optional
  workers, GitOps plan/hash/source pinning, builder pool fan-out/fallback/
  distribution, rollout state/resume/federation and signed pull permits are
  implemented with unit/integration/VM coverage (`vm-gitops-build`,
  `vm-gitops-pull`, `vm-daemon`, `vm-fleet`, module-eval). Explicit limits: no
  consensus/leader election or multi-writer support beyond disjoint declared
  scopes and ownership preflight; splitting a Nix derivation closure's DAG
  across builders is provided by the separate Distributed Build capability
  below (still no Nix remote-store wire protocol, and one atomic step is not
  split); GitOps closure transfer uses core store-path distribution
  (`store.serve`/`store.pull`, `store-path-v1`), not the artifact data plane
  or cache Tier-2 integration; pull targets require `[authority]`, node
  identity/Iroh, `store.trust` and the per-action local capabilities (not
  artifacts); plan/permit/rollout state schema v2; daemon
  permit/rollout/build counters are exposed in JSON and Prometheus
  (`nod_*_total`), store-distribution counters in the JSON snapshot; full
  `nod sync` Git remote cycles and canary promotion gates remain in-process
  tests, and VM tests do not cover public relays/WAN, real cloud S3 or a
  production gateway/SaaS control plane. The Nixfiles adaptation of GitOps 2.0
  is in progress as a consumer follow-up outside this repository.
- **Core store-path distribution limits (ADR-084)**: CppNix is not live-tested
  (Lix 2.95.4 tested; JSON shapes handled); core serving shares a per-path
  export cache while the historical benchmark measured per-stream NAR export
  before that cache existed and was not re-run; no public-relay/WAN
  benchmark; no automatic source rebuild on a missing path; no cross-node
  multi-writer state; no Nix daemon remote-store protocol or external
  availability/discovery registry for core (earlier-wave store sources are
  plan/rollout-derived); membership entries, manifest chunk materialization
  and SCC adjacency/reverse vectors remain in memory within configured bounds;
  publication ownership is root-keyed without per-consumer refcount; some
  application modules still use direct filesystem I/O; MCP pulls have no
  external transport cancel trigger and retry backoff is fixed exponential
  without jitter or source-advertised capacity negotiation; existing rollout
  state lacks provenance until the next successful deployment records it;
  unacked retained build results persist until final ack/restart
  validation/state bounds; persistent import roots under `shared/store/roots/`
  require manual cleanup; the >8 GiB `vm-store-path-heavy` check is optional/
  tagged under `legacyPackages` and not in the default gate; old nodes/config/
  state/cache index formats fail typed and require the migration sequence in
  `docs/operations/store-distribution.md`. `tests/store_path_cli.rs` covers
  daemon reload, daemon-routed serve/pull, replay/leak checks and the
  one-shot CLI mount, while live CLI Ctrl-C and MCP live-daemon routing lack
  live end-to-end tests. This matrix records implemented fail-closed behavior
  and tested limits, not an independent security certification.
- **Distributed build limits (D0–D4)**: no splitting one atomic step or
  derivation across machines (a graph is distributed over its DAG); no Nix
  remote-store/daemon wire protocol or public DHT; no straggler speculation
  (the only duplicate execution is intentional `RebuildVerify`); no
  consensus/leader election/CRDT or global fair-share scheduler (one
  coordinator authority per campaign, builder-local admission with explicit
  per-coordinator grants/one-slot idle reservation); Lix 2.95.x rejects CA/
  impure/dynamic derivations and CppNix compatibility/CA/dynamic/impure
  fixtures remain a CI constraint (typed refusal today); `RebuildVerify`
  requires explicit adapter/step metadata and two distinct eligible builders;
  campaign GC-root release is best-effort (failure logged, roots may need
  manual cleanup); campaign retention pruning runs only on new campaign
  creation in `start_campaign` (terminal `completed`/`failed`/`cancelled`
  states whose `updated_at.or(started_at)` is strictly older than
  `campaign_retention_secs` are deleted under per-campaign locks where
  configured; active phases, recent/at-boundary terminal campaigns,
  missing/future timestamps, the campaign id being created and busy-locked
  campaigns are retained fail-closed; already-deleted documents are ignored;
  cleanup errors are logged via warn without blocking creation; no pruning on
  resume/load, status reads or every tick and no periodic background pruner);
  release benchmarks are
  single-host loopback baselines (mock orchestration and trivial Nix fixtures,
  not WAN/real-build throughput; batched case used larger slot/max_parallel
  capacity as documented); no arbitrary command execution, unsandboxed builds
  or secret provisioning in build steps; builder pool federation never grants
  rollout authority. Future work (not claimed complete): CppNix fixture
  validation/CA adapter support, periodic/background campaign-retention
  pruning, production
  federation/SaaS control plane (separate service). Nixfiles migration to
  `nod.node.gitops` and runtime-only/worker module options is in progress as a
  consumer follow-up outside this repository.
- **Cache benchmark notes (manual/ignored, release build)**: Measured on
  `hom-wrk-01` (Linux 6.18.68, 8 logical CPUs, Rust 1.97.1, Lix 2.95.4,
  loopback, 2026-12-24) and documented with methodology/limits in
  `docs/performance/cache-benchmark.md`. Cache engine suite
  (`cargo test --release -p nod-testkit --test cache_benchmark -- --ignored
  --nocapture`): 8 MiB synthetic NAR cold push 111.6 ms / 71.7 MiB/s, warm
  idempotent push 72.8 ms / 109.9 MiB/s, four-path duplicate dedup ratio
  3.98x (33.6 MB logical / 8.42 MB physical), cold pull 84.6 ms / 94.6 MiB/s,
  warm local-store skip 0.32 ms, 200 small paths push 1,056 ms (5.28 ms/path,
  189.3 ops/s), 100 small fetch 159 ms (1.59 ms/path, 627.1 ops/s), 64-path
  closure fetch 109 ms / 36.8 MiB/s, 8 concurrent clients 82.3 MiB/s
  (1.22x vs sequential 67.7 MiB/s), loopback HTTP variant GET 4.48 ms /
  1,785.5 MiB/s wire vs in-process native fetch 83.1 ms / 96.3 MiB/s for the
  same NAR (different work; not a substitution comparison). Real 3-chunk Nix
  fixture Iroh Tier 0 fetch: direct 594.81 ms vs local relay 593.21 ms
  (`cargo test --release -p nod-testkit --test cache_peer_iroh
  benchmark_direct_vs_local_relay_tier0_fetch -- --ignored --nocapture`).
  Rollout policy selection 1,549 ns/op and 10k chunks over 4 peers/64 cap in
  1 ms (`cargo test --release -p nod-application --lib
  cache_peer::fetch::tests::benchmark_rollout_policy_selection_and_canary_partition
  -- --ignored --nocapture`). RSS deltas and limitations are in the benchmark
  document; these are loopback baselines, not WAN/SLA claims.
  S3 storage is conformance/integration-verified (against the deterministic
  offline test server, not a real cloud service) but not benchmarked here.
  Cache docs: [operations guide](operations/cache.md) and
  [cache positioning/limits](architecture/cache-positioning.md).

- **CFG-4c hand boundary and rollout (2027-01-02, local `develop`, run on `mob-nb-01`, Lix 2.95.4)**:
  - `cargo fmt --all -- --check` passed; `cargo clippy -p nod-domain -p nod-application -p nod-infrastructure -p nod-engine --all-targets -- -D warnings` and `cargo clippy -p nod --all-targets -- -D warnings` passed (full `--workspace` all-targets not separately executed).
  - Rust tests: `cargo test -p nod-domain --lib` passed (520 tests, re-run after the clippy test cleanup; plus property suites and new derivation-diff, patch grammar and gate digest properties); `cargo test -p nod-application --lib` **537 passed** (1 ignored); `config_existing_repo_service` **13/13**, `config_propose_service` **5/5**; `cargo test -p nod-infrastructure --lib config_layer` **37 passed** (ATerm parser goldens/malformed/oversized/bounds, evidence/gate store permissions/atomicity/pruning/tamper, patch apply/restore exactness with CRLF/quoted odd names, existing intent repo tests); `config_layer_integration` real attribution test **1/1** (7.63 s, source-coupling expectation updated; cross-system dependency path now reported).
  - Ignored real-Nix e2e: `cargo test -p nod-infrastructure --test config_cfg4c_e2e -- --ignored --nocapture` **1/1 passed in 16.63 s warm** (source-coupled fixture: adopt claim v1+commit with `Nod-Operation: adopt`, deterministic `config_gate` record/digest, release via verified patch+commit with `Nod-Operation: release`/`Nod-Patch-Digest`, undo patch refusal, detach via patch+commit deleting intent, plain nodless `nix eval` drvPath, source-coupled freeze accepted via SourceCouplingOnly, unchanged `flake.lock`); existing `config_existing_repo_e2e` **1/1** (16.55 s) and `config_v2_e2e` **1/1** (33.41 s) re-run green.
  - Root contracts (private user/mount namespace masking `/etc/nod` and `/var/lib/nod`, whose host identity pin otherwise fails without `/var/lib/nod/private/node.key`): `config_cli` **6/6**, `mcp_server` **11/11**, `cli_contract` **22/22**, `state_compat` **13/13**, `schema_snapshots` **2/2** (CLI and protocol snapshots) after `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`. Catalog counts: default 69, enabled 78, MCP 70/67, read-only 38. `cargo test -p nod-infrastructure --lib config::toml_config` **16 passed** (includes strict `[config_layer]` defaults/unknown-key/apply_gate coverage).
  - Probe (read-only, `/tmp/opencode`): plan `resolve_closures` drvPath equals config `source_at_revision`/SystemClosure drvPath on clean and source-coupled fixtures; Lix 2.95.4 and CppNix 2.35.6 store `.drv` files use ATerm `Derive([`; `.nod.toml [config_layer]` strict mirror test; `ObservationSummary.definitions` carries file/owner/priority; str/int/attrs same-value priority-100 merge equal while `lines` concatenates; walker prototype 616 derivations/1.3 MB in ~0.12 s Python.
  - Nix checks on the clean committed tree `846ea73` (Lix 2.95.4, locally on `mob-nb-01`; `hom-wrk-01` was not resolvable): `nix build --no-link 'git+file://'$PWD'#checks.x86_64-linux.intent-existing-repo-v2'`, `...intent-loader-v2` and `...module-eval` all exited **0**. `module-eval` finished the release `nod` build phase in 9m28s and evaluated the module output. The planned `--offline` invocation failed first because pinned nixpkgs bootstrap outputs (`stdenv-linux-no-cc` and deps) were missing in the local store; the passing runs used configured substituters to fetch that path.
  - Limits: no real deploy-refusal VM; plan gate `base_unverified` lives as optional field in `GitOpsPlan.config_gate`; package adopt unsupported; policy v1 cannot distinguish release from detach; no audit/daemon/MCP writes; no full `cargo test --workspace` (targeted suites above).

- **CFG-4d repo-own option preference and in-scope brings (off by default, 2027-01-02, `mob-nb-01`, Lix 2.95.4)**:
  - Contract: spec §22 F1–F18 + approved §22.4 F19–F30; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet), not a verified need; R9 evidence spec §11.3; nixfiles use of brings/preference output unverified; no new ADR; "prefer" is reporting only, no stored state, no catalog/count/loader/schema-version/policy change.
  - Fallback measurement gate (F26, accepted): original `OptionSnapshot` warm 62.867 s (failed services abort) was replaced; fixture `DefinitionIndex` cold 3.307 s/warm 2.173 s, 486 entries/scanned, skipped_internal 1830, failed [], observation bytes 168349, child RSS 577,040 kB; `OptionValues` 256 paths 0.673 s, entries 256, evaluations 1, bytes 25761; nixfiles scratch `cld-edge-01` cold 5.135 s/warm 3.114 s, entries 399, failed [], bytes 167787, child RSS 744,072 kB; `mob-nb-01` cold 8.149 s/warm 3.821 s, entries 414, failed [], bytes 173144, child RSS 795,392 kB. Scratch copy read-only; checkout never evaluated via getFlake.
  - Proof: `cargo fmt --all -- --check`; `cargo clippy -p nod-domain -p nod-application -p nod-infrastructure -p nod-engine --all-targets -- -D warnings`; domain lib 530 + properties 5/7; application lib 540; `config_layer_service` cf4d exit-2 test; `config_propose_service` cf4d exit-2 test; infra config_layer 43 + integration 9 passed/4 ignored; schema snapshots 2/2; ignored `config_cfg4d_e2e` 1/1 in 8.25 s warm; ignored measurement tests 2/2.
  - Final checks (2027-01-02, `mob-nb-01`, Lix 2.95.4): `cargo fmt --all -- --check` passed; clippy domain/application/infrastructure/engine all-targets `-D warnings` passed; domain lib 530 + properties 5/7; application lib 540; config_layer_service/config_propose_service cf4d exit-2 tests 1/1; infra config_layer 43 lib + 9 non-ignored integration; ignored `config_layer_integration` real tests 4/4 individually (`real_nix_cfg3_full_check_levels_proven_and_attribution` 16.18 s with updated `option_diff_not_requested` expectation, `real_nix_cfg3_full_check_untracked_intent_no_false_mismatch` 4.25 s, `real_nix_cfg3_loader_admissibility_closure_and_base_view` 3.20 s, `real_nix_config_check_and_explain_paired_fixture` 5.96 s); CFG-4a/4b/4c ignored e2e 20.78/74.03/15.36 s; CFG-4d e2e 8.14 s; fixture measurement re-run cold 2.295 s/warm 2.306 s (486 entries, failed [], child RSS 576,948 kB) and values256 0.689 s (evaluations 1); private-namespace root contracts `config_cli` 6/6, `mcp_server` 11/11, `cli_contract` 22/22, `state_compat` 13/13, schema snapshots 2/2. Nix checks via `nix build --no-link 'git+file://'$PWD'#checks.x86_64-linux.<name>'`: `intent-loader`, `intent-loader-v2`, `intent-existing-repo`, `intent-existing-repo-v2` exit 0 on clean HEAD `f615911`; `module-eval` exit 0 on clean `84da04d` (build 10m49s; `f615911` differs only by the CFG-3 test expectation line and light checks were rerun on it). No `--offline` attempt was needed; configured substituters were used.
  - Limits: F27 coverage tokens (metadata-identical value-only changes and unfetched source coupling not listed; F9 closure brings backstop); default-only options omitted (`highestPrio < 1500`); preference target repo declaration checked via shared repo index + target values; comparison P base index per finding, tries up to 2 candidates; out-of-scope comparison effects not evaluated; IFD/error hosts map to `not_evaluated(definition_index_unavailable)`/`unprovable(definition_index_incomplete)`; no full `cargo test --workspace`.

- **CFG-5a Policy v2 config subjects, `ProposalDigest`-bound commit approvals and config audit (off by default, 2027-01-02, `mob-nb-01`, Lix 2.95.4)**:
  - Contract: spec §23 G1–G9 + A1–A6; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet), not a verified need; nixfiles use of Policy v2/approvals unverified; ADR-051 self-approval caveat weakens own-operations claim; no new ADR; CFG-5b–5e (apply-side Policy v2, gate-digest/ADR-091 binding, structured audit v6, global agent ban, forms/descriptor metadata, `secret` kind, service tenant integration) deferred. Approval store v3, signed audit v5, catalog counts (69/67/35 default, 78/69/70/67/38 enabled), MCP, `.nod.toml`, NixOS module, NodeConfig and state layout unchanged; v1 policy decisions/signing bytes/policy_digest unchanged.
  - Proof: domain `OptionPathPattern`/v2 validation/matching/golden/ bounds tests; application subject/authorization/approval matrix/audit detail/concurrent-consume tests; infrastructure policy v2 loader and approval v3 round-trip tests; schema snapshots updated (`config_commit.input`, `config_commit.output`, `config_handover.output`, protocol `policy_update`/envelope/message inline PolicyDocument); ignored real-Nix `config_cfg5a_e2e` 1/1 (3.62 s warm: propose → commit refused `policy.approval_required` → uid:1 approval in private user namespace via `setpriv` → commit succeeds with signed `config` audit entry and detail fields → approval replay refused `used`; `flake.lock` unchanged).
  - Final checks (2027-01-02, `mob-nb-01`, Lix 2.95.4): `cargo fmt --all -- --check` and `git diff --check` passed; `cargo clippy -p nod-domain -p nod-application -p nod-infrastructure -p nod-engine -p nod --all-targets -- -D warnings` passed (full `--workspace` all-targets not separately run). Rust tests: domain lib **543 passed** + `property_state_machines` **7 passed**; application lib **543 passed** (1 ignored), `config_propose_service` **7/7**, `config_existing_repo_service` **18/18**, `config_layer_service` **13/13**; infrastructure lib **473 passed** (2 ignored; includes policy TOML v2 golden + approval v3 `config_commit` round-trip), `config_layer_integration` **9 passed/4 ignored** plus the four real-Nix ignored tests **4/4** individually (2.51/1.49/6.85/1.69 s). Ignored real-Nix e2e: `config_cfg5a_e2e` **4.27 s** warm (propose → commit refused `policy.approval_required` → uid:1 approval in private user namespace via `unshare`/`setpriv` → commit succeeds with signed `config` audit entry and detail → approval replay refused `used`), `config_existing_repo_e2e` **20.21 s**, `config_v2_e2e` **36.86 s**, `config_cfg4c_e2e` **15.81 s**, `config_cfg4d_e2e` **11.18 s** (9.33 s printed). Root contracts under private user/mount namespace masking `/etc/nod` and `/var/lib/nod`: `config_cli` **6/6**, `mcp_server` **11/11**, `cli_contract` **22/22**, `state_compat` **13/13**, `schema_snapshots` **2/2** (catalog 69/67/35 default and 78/69/70/67/38 enabled unchanged). Nix checks on clean committed tree `3022ea4` (Lix 2.95.4, locally on `mob-nb-01`; configured substituters, no `--offline` attempt) via `nix build --no-link 'git+file://'$PWD'#checks.x86_64-linux.<name>'`: `intent-loader` (12 s), `intent-loader-v2` (7 s), `intent-existing-repo` (0 s), `intent-existing-repo-v2` (8 s) and `module-eval` (863 s total; release nod build 9m28s) all exit 0.
  - Limits: read-only config operations (`config_check`/`explain`/`export`/`gate`/`init`) carry no subject and path rules do not apply; `config_commit` authorizes before acquiring the workspace lock and rechecks head/index/clean state under the lock before commit; `require_plan` with an omitted digest refuses `plan.required` with no latest-evidence digest fallback; approval store v3, signed audit v5, catalog counts/MCP, `.nod.toml`, NixOS module, NodeConfig and state layout unchanged; policy v1 decisions/signing bytes/digest unchanged; reprove approval invalidities are enforced after staged writes and restore them; apply-side Policy v2, gate-digest/ADR-091 binding, structured audit v6, global agent-approval ban, forms/descriptor metadata, `secret` value kind and service integration remain deferred (CFG-5b–5e); no full `cargo test --workspace`.
- **CFG-5b-1 apply-side Policy v2, plan-hash deploy approval, global agent-approver ban and apply audit (off by default, 2027-01-02, `mob-nb-01`, Lix 2.95.4)**:
  - Contract: spec §23.2 F1–F6; trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals/apply gate unverified; maintainer continued autonomous execution 2027-01-02; ADR-051 self-approval caveat applies; no new ADR; CFG-5b-2 (structured audit v6/ADR-061 amendment, ADR-091 gate-digest wire field), CFG-5c, CFG-5d and CFG-5e deferred. No catalog/DTO/CLI/MCP/module/`.nod.toml`/state/schema change; ADR-060/061 unchanged; v1 decisions/signing bytes/policy_digest and gate-off plan bytes/hashes unchanged.
  - Proof: domain 545 lib + property_state_machines 7; application lib 555 (1 ignored), `config_cfg5b_service` 4/4, `config_propose_service` 7/7, `config_existing_repo_service` 18/18, `config_layer_service` 13/13; infrastructure lib 473 passed/2 ignored (an earlier parallel run hit two unrelated `deployment::local_deployer` detached tests with `Text file busy`/stale-probe timeout; individually and full rerun passed), `config_layer_integration` 9 passed/4 ignored; ignored real-Nix `config_cfg5b_e2e` 1/1 in **4.93 s warm** (propose/commit intent, config_gate record, fleet_plan with `base_unverified=false` from Completed rollout, v2 restricted deploy_apply refused `policy.approval_required`, uid:1 approval in private user namespace bound to `sha256:` plan hash, apply succeeds, signed v5 `config` apply audit entry with delta detail, replay refused `used`, `flake.lock` unchanged).
  - Final checks (2027-01-02, `mob-nb-01`, Lix 2.95.4): `cargo fmt --all -- --check` passed; `cargo clippy -p nod-domain -p nod-application -p nod-infrastructure -p nod-engine -p nod --all-targets -- -D warnings` passed; root contract tests under private user/mount namespace `config_cli` 6/6, `mcp_server` 11/11, `cli_contract` 22/22, `state_compat` 13/13, root `schema_snapshots` 1/1 and protocol `schema_snapshots` 1/1 (catalog counts unchanged). Nix checks on clean committed tree `76f34dc` (Lix 2.95.4, locally on `mob-nb-01`; configured substituters, no `--offline` attempt) via `nix build --no-link 'git+file://'$PWD'#checks.x86_64-linux.<name>'`: `intent-loader` (12 s), `intent-loader-v2` (7 s), `intent-existing-repo` (1 s), `intent-existing-repo-v2` (7 s) and `module-eval` (913 s total; release nod build 9m51s) all exit 0.
  - Limits: apply-side Policy v2 subject requires the plan-bound config gate record and revision/base intents; `sync_apply` has no subject (restricted rules fail closed; its gate-required path refusal stays `config.apply_gate_path_unsupported`); rollback paths are exempt; structured audit v6 and ADR-091 gate wire field defer to CFG-5b-2; no full `cargo test --workspace`.
