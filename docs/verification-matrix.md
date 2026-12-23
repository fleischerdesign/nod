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
| Artifact manifest/chunk/NAR/Nix store | Manifest/chunk property tests, real Nix store export/import over `iroh-blobs`, large 2 MiB transfer with cancellation/resume, disk-full preflight, partial resume, signature/trust/path traversal/closure tests | `crates/nod-domain/tests/property_state_machines.rs`, `crates/nod-infrastructure/tests/artifacts_integration.rs`, `crates/nod-application/src/artifacts.rs` tests |
| Source bundle verification | Git bundle import with correct/wrong expected commit and dirty destination refusal; local repository snapshot checks | `crates/nod-infrastructure/tests/property_source_bundle.rs`, `crates/nod-infrastructure/src/source.rs` tests |
| Transport conformance | Identical suite over in-process, UDS, Iroh direct loopback, Iroh local self-hosted relay and TLS fallback; Iroh reconnect/limits/idle/relay outage/failover | `crates/nod-testkit/tests/transport_conformance.rs`, `iroh_transport.rs`, `tls_fallback_conformance.rs` |
| 2–3 nodes + coordinator over Iroh | Direct topology presence/heartbeat/desired-state offline queue/reconnect/fleet routing/lease conflict/stale epoch/revocation/default-deny/tenant isolation/audit; customer-gateway `coordinate.apply` topology; TLS fallback path; artifact/secret test ports | `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Reconnect / relay outage / failover | Iroh reconnect after close, idle timeout, local relay outage events/fail-closed, local relay failover; coordinator offline queue restart with new endpoint | `crates/nod-testkit/tests/iroh_transport.rs`, `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Policy/approvals/audit/revocation | Policy/approval/audit/revocation unit tests and property tests; VM daemon policy, approvals, agent auth, audit verification; coordinator revocation/tenant tests | `crates/nod-domain/tests/property_state_machines.rs`, `crates/nod-application/src/remote_security.rs` tests, `tests/nixos/vm-daemon.nix`, `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Evaluate-once / drift-only deployment | Build-free batched resolution, drift compares declared output with live closure, drift-only realization, one batch per builder group, placement cascade/precedence, bad-builder isolation, pre-activation failure without rollback, fail-fast before activation, healthy-vs-failed output validity | `crates/nod-application/src/use_cases/sync_inspect.rs`, `sync_reconciler.rs`, `deploy_fleet.rs`, `crates/nod-application/src/build_placement.rs`, `crates/nod-infrastructure/src/nix/cli_evaluator.rs`, `crates/nod-domain/src/closure.rs`, `crates/nod-application/src/pipeline/state_machine.rs` |
| VM daemon | systemd unit, socket/state permissions, node key 0600, ready direct Iroh transport, no `openssh` in package closure, TLS fallback harness path, event journal/follow, control operations, policy/approvals/audit, reader/agent auth, drain | `tests/nixos/vm-daemon.nix` |
| VM fleet direct + relay + coordinator | Direct Iroh switch/rollback/lock (`host.busy`), local manual-TLS `iroh-relay` with loopback-bound endpoints forcing relay traffic, coordinator/gateway harness driving real target daemon desired-state authority | `tests/nixos/vm-fleet.nix` |
| VM artifacts | Real Nix store export/import over direct Iroh blobs with signature verification, GC root and idempotent replay | `tests/nixos/vm-artifacts.nix` |
| Module/package checks | `providers`, `module-eval` (daemon flags, node config including relay TLS roots/artifacts/audit forwarding), VM checks | `flake.nix`, `modules/nixos/default.nix` |
| Performance | Ignored release baselines for transport latency/throughput, streams, coordinator operations, audit/policy overhead, large blob transfer and RSS; documented methodology/results | `crates/nod-coordinator/tests/performance.rs`, `crates/nod-infrastructure/tests/performance.rs`, `docs/performance/iroh-baseline.md` |
| No SSH / no TCP listener | Core/config/module/test audit; `ssh://`/`git+ssh://` store URIs rejected; legacy config fields rejected; package closure checked for `openssh` in VM; no SSH adapter or inbound TCP listener | `crates/nod-infrastructure/src/deployment/local_deployer.rs` tests, `crates/nod-domain/src/config.rs`/`toml_config.rs` rejection tests, `tests/nixos/vm-daemon.nix` |
| Security governance (H1–H6/I6) | Agent credential hashing/owner/revocation, actor `agent:` patterns, policy composition/conjunction/platform layer/reload, daemon-mediated approvals/requests/assertions, signed audit chain/tamper/head anchor/forwarding, CLI policy classification and MCP counts/annotations | `crates/nod-domain/src/agent.rs`/`governance.rs`, `crates/nod-application/src/{agent,approval,audit,remote_security,governance}.rs`, `crates/nod-infrastructure/src/{state/audit_store.rs,state/approval_store.rs,state/agent_store.rs,config/policy.rs}`, `src/commands/cli_policy.rs`, `tests/mcp_server.rs`, `tests/daemon_control.rs`, `tests/cli_contract.rs`, `tests/nixos/vm-daemon.nix` |
| Documentation handoff (I9) | ADRs 058–070, new/updated subsystem specs, README/architecture/roadmap, configuration reference, embedded agent guide, provider authoring and this matrix | `docs/adr/058`–`070`, `docs/spec/`, `docs/agent-guide.md`, `docs/reference/configuration.md`, `docs/architecture/` |

## Explicit gaps and deferrals

- **Per-tenant quotas/rate limits**: deferred to the future SaaS control plane.
  Existing transport connection/stream limits, per-peer in-flight limits, bounded
  audit outbox and bounded queues remain enforced in core.
- **Fuzz targets**: the repository had no cargo-fuzz infrastructure; deterministic
  bounded property tests were added instead. A future `fuzz/` workspace can reuse
  the same entry points without changing the normal gate.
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
- **VM disk-full and large artifact**: large transfer/resume and disk-full preflight
  are covered in integration tests with real Nix stores/custom roots; the VM
  artifact test covers real VM Nix store export/import but does not fill a VM
  disk.
- **VM TLS fallback/coordinator harness**: both use the in-repo `nod-test-harness`
  binary installed under `$out/libexec/nod/` rather than a production service.
- **Long-running soak/leak testing**: not part of the normal gate; the ignored
  performance harnesses are suitable for repeated soak runs.
- **I9 documentation handoff**: completed with ADRs 058–070, the new/updated
  specs under `docs/spec/`, `docs/reference/configuration.md`, README,
  architecture/roadmap, provider authoring and the embedded
  `docs/agent-guide.md`; obsolete SSH/agentless specs were removed and
  historical ADRs annotated.
