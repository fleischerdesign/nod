# Real single-VM daemon verification for P2.
#
# Real: NixOS systemd unit from modules/nixos/default.nix, the nod daemon
# process, UDS socket permissions, peer credentials, event journal, follow
# stream, control operations, reload/SIGHUP and drain. The flake is an empty
# local store flake so startup never needs network or a real deployment.
{ pkgs, nod, nodModule, providerExample }:
let
  nodBin = "${nod}/bin/nod";
  harnessBin = "${nod}/libexec/nod/nod-test-harness";
  runuser = "${pkgs.util-linux}/bin/runuser";
  envBin = "${pkgs.coreutils}/bin/env";
  exampleProviderBin = "${providerExample}/bin/nod-provider-example";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-daemon-flake";
    destination = "/flake.nix";
    text = ''
      {
        inputs = {};
        outputs = { self }: {
          nixosConfigurations.machine.config = {
            nod = {
              enable = true;
              peerEndpoint = "machine";
              expectedCapabilities = [];
              build = {};
              rollout = {};
              healthChecks = { systemd = {}; };
              hooks = {};
              daemon = { enable = true; socket = "/run/nod/daemon.sock"; };
              node = {
                gitops = { all = true; };
              };
            };
            system.build.toplevel = derivation {
              name = "nod-vm-daemon-closure";
              system = "x86_64-linux";
              builder = "/bin/sh";
              args = [ "-c" "mkdir -p $out" ];
            };
          };
        };
      }
    '';
  };
  policyFile = pkgs.writeText "nod-vm-policy.toml" ''
    version = 1
    default = "deny"
    approvers = ["user:operator"]

    [[rules]]
    id = "root-cli"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"

    [[rules]]
    id = "daemon-service"
    actors = ["user:nod"]
    capabilities = ["sync_apply", "integration_apply"]
    effect = "allow"

    [[rules]]
    id = "operator-agents"
    actors = ["user:operator"]
    capabilities = ["agents_manage", "audit_list"]
    effect = "allow"

    [[rules]]
    id = "operator-trigger"
    actors = ["user:operator"]
    capabilities = ["daemon_trigger"]
    effect = "allow"

    [[rules]]
    id = "operator-cli-init"
    actors = ["user:operator"]
    capabilities = ["cli_init"]
    effect = "allow"

    [[rules]]
    id = "ci-trigger"
    actors = ["agent:ci"]
    capabilities = ["daemon_trigger"]
    effect = "allow"

    [[rules]]
    id = "reader-read"
    actors = ["user:reader"]
    capabilities = ["daemon_status", "daemon_events"]
    effect = "allow"

    [[rules]]
    id = "reader-trigger-denied"
    actors = ["user:reader"]
    capabilities = ["daemon_trigger"]
    effect = "deny"

    [[rules]]
    id = "reader-integration-plan"
    actors = ["user:reader"]
    capabilities = ["integration_plan"]
    effect = "allow"

    [[rules]]
    id = "reader-integration-approval"
    actors = ["user:reader"]
    capabilities = ["integration_apply"]
    effect = "require_approval"
  '';
in
{
  name = "nod-vm-daemon";

  nodes.machine = { pkgs, ... }: {
    imports = [ nodModule ];

    system.stateVersion = "24.11";
    networking.firewall.enable = false;

    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.git
      pkgs.util-linux
      pkgs.coreutils
      pkgs.bash
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;

    users.groups.reader = { };
    users.groups.operator = { };
    users.users.reader = {
      isNormalUser = true;
      group = "reader";
      extraGroups = [ "nod" ];
    };
    users.users.operator = {
      isNormalUser = true;
      group = "operator";
      extraGroups = [ "nod" ];
    };

    nod = {
      enable = true;
      peerEndpoint = "machine";
      roles = [ "server" ];
      tags = [ "vm-test" ];
      node = {
        identity.keyPath = "/var/lib/nod/private/node.key";
        capabilities.enabled = [ "transport.iroh" "desired.gitops" ];
        transport.iroh = {
          enabled = true;
          relayMode = "direct_only";
          bindAddr = "127.0.0.1";
          ipv4 = true;
          ipv6 = false;
          port = 0;
        };
        gitops = {
          all = true;
          intervalSecs = 60;
          gateIntervalSecs = 0;
        };
      };
      daemon = {
        enable = true;
        package = nod;
        flakePath = "${minimalFlake}";
        policyFile = "${policyFile}";
        stateDir = "/var/lib/nod";
        socket = "/run/nod/daemon.sock";
        timeoutStopSec = 30;
      };
    };
  };

  testScript = ''
    import datetime as dt
    import json
    import shlex
    import time

    nod = "${nodBin}"
    harness = "${harnessBin}"
    runuser = "${runuser}"
    env_bin = "${envBin}"
    example_provider = "${exampleProviderBin}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(cmd, timeout=60):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        assert status == 0, f"{cmd} failed with {status}: {out}"
        return parse_json(out)

    def wait_for_json(cmd, predicate, label, timeout=60):
        deadline = time.time() + timeout
        last = None
        wait_timeout = dt.timedelta(seconds=timeout)
        while time.time() < deadline:
            status, out = machine.execute(cmd, timeout=wait_timeout)
            if status == 0:
                try:
                    value = parse_json(out)
                    if predicate(value):
                        return value
                except Exception as error:
                    last = f"{error}: {out!r}"
            else:
                last = f"status {status}: {out!r}"
            time.sleep(0.25)
        raise AssertionError(f"timed out waiting for {label}; last={last}")

    start_all()
    machine.wait_for_unit("nod-daemon.service")
    machine.wait_until_succeeds("test -S /run/nod/daemon.sock")
    mode = machine.succeed("stat -c '%a' /run/nod/daemon.sock").strip()
    assert mode == "660", f"socket mode is {mode}, expected 660"
    owner_group = machine.succeed("stat -c '%U:%G' /run/nod/daemon.sock").strip()
    assert owner_group == "nod:nod", f"socket owner is {owner_group}, expected nod:nod"
    service_user = machine.succeed("systemctl show -p User --value nod-daemon.service").strip()
    assert service_user == "nod", f"daemon service user is {service_user}, expected nod"
    service_env = machine.succeed("systemctl show -p Environment --value nod-daemon.service").strip()
    assert "NOD_AUDIT_PATH" not in service_env, service_env
    state_mode = machine.succeed("stat -c '%a' /var/lib/nod").strip()
    state_owner = machine.succeed("stat -c '%U:%G' /var/lib/nod").strip()
    assert state_mode == "750", f"state dir mode is {state_mode}, expected 750"
    assert state_owner == "nod:nod", f"state dir owner is {state_owner}, expected nod:nod"
    private_mode = machine.succeed("stat -c '%a' /var/lib/nod/private").strip()
    assert private_mode == "700", f"private dir mode is {private_mode}, expected 700"
    shared_mode = machine.succeed("stat -c '%a' /var/lib/nod/shared").strip()
    assert shared_mode == "2770", f"shared dir mode is {shared_mode}, expected 2770"
    machine.wait_until_succeeds("test -e /var/lib/nod/shared/sync.lock")
    file_mode = machine.succeed("stat -c '%a' /var/lib/nod/shared/sync.lock").strip()
    file_group = machine.succeed("stat -c '%G' /var/lib/nod/shared/sync.lock").strip()
    assert file_mode == "660", f"sync.lock mode is {file_mode}, expected 660"
    assert file_group == "nod", f"sync.lock group is {file_group}, expected nod"
    machine.wait_until_succeeds("test -e /var/lib/nod/shared/runtime.lock")
    runtime_mode = machine.succeed("stat -c '%a' /var/lib/nod/shared/runtime.lock").strip()
    assert runtime_mode == "660", f"runtime.lock mode is {runtime_mode}, expected 660"

    status = wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value.get("ok")
        and value["data"]["snapshot"]["lifecycle"] == "running",
        "daemon running",
    )
    snapshot = status["data"]["snapshot"]
    assert snapshot["schema_version"] == 1
    assert snapshot["paused"] is False
    assert snapshot["flake_path"] == "${minimalFlake}"
    assert snapshot["state_dir"] == "/var/lib/nod"
    assert snapshot["repo"] == "origin/main", snapshot["repo"]
    assert snapshot["scope"]["all"] is True

    # Iroh node identity is generated in private state with 0600 and the
    # daemon advertises a ready direct-only transport (no inbound TCP listener).
    node_key = "/var/lib/nod/private/node.key"
    key_mode = machine.succeed(f"stat -c '%a' {node_key}").strip()
    key_owner = machine.succeed(f"stat -c '%U:%G' {node_key}").strip()
    assert key_mode == "600", f"node key mode is {key_mode}, expected 600"
    assert key_owner == "nod:nod", f"node key owner is {key_owner}, expected nod:nod"
    node_id = snapshot["node_descriptor"]["node_id"]
    assert len(node_id) == 64 and all(c in "0123456789abcdef" for c in node_id), node_id
    transports = snapshot["node_descriptor"]["transports"]
    iroh = [entry for entry in transports if entry["transport"] == "iroh"]
    assert len(iroh) == 1 and iroh[0]["ready"], transports
    assert iroh[0]["address"].startswith("nod-iroh:v1:"), iroh[0]
    assert iroh[0]["relay_mode"] == "direct_only", iroh[0]

    # The official package carries no SSH dependency; operator rescue/bootstrap
    # stays out-of-band and is not a nod transport.
    closure = machine.succeed("nix-store -qR ${nod}")
    assert "openssh" not in closure, closure

    # TLS fallback transport path in a real VM (loopback mTLS/HTTP2 gateway).
    tls = run_json(f"{harness} tls")
    assert tls["ok"] is True and tls["transport"] == "tls_fallback", tls
    assert tls["echo"]["tls"] is True, tls

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle",
    )

    machine.wait_until_succeeds("test -s /var/lib/nod/shared/events.jsonl")
    events_mode = machine.succeed("stat -c '%a' /var/lib/nod/shared/events.jsonl").strip()
    events_group = machine.succeed("stat -c '%G' /var/lib/nod/shared/events.jsonl").strip()
    assert events_mode == "660", f"events.jsonl mode is {events_mode}, expected 660"
    assert events_group == "nod", f"events.jsonl group is {events_group}, expected nod"
    page = run_json(f"{nod} --json daemon events --tail 50")
    records = page["data"]["records"]
    assert records, "expected event records in the journal"
    kinds = [record["event"]["type"] for record in records]
    assert "daemon_started" in kinds, kinds
    assert "cycle_started" in kinds, kinds
    assert page["data"]["latest_cursor"], page["data"]

    before_cursor = page["data"]["latest_cursor"]
    trigger = run_json(f"{nod} --json daemon trigger")
    assert trigger["data"]["outcome"] in ("started", "queued"), trigger
    page = wait_for_json(
        f"{nod} --json daemon events --after {shlex.quote(before_cursor)}",
        lambda value: any(
            record["event"]["type"] == "cycle_started"
            and record["event"]["data"]["trigger"] == "manual"
            for record in value["data"]["records"]
        ),
        "manual cycle_started event",
    )
    assert page["data"]["next_cursor"], page["data"]

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle after manual trigger",
    )

    paused = run_json(f"{nod} --json daemon pause")
    assert paused["data"]["paused"] is True
    status = run_json(f"{nod} --json daemon status")
    assert status["data"]["snapshot"]["paused"] is True

    status_code, out = machine.execute(f"{nod} --json daemon trigger")
    assert status_code == 3, f"paused trigger exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["kind"] == "refused", value["error"]
    assert value["error"]["code"] == "daemon.paused", value["error"]

    resumed = run_json(f"{nod} --json daemon resume")
    assert resumed["data"]["paused"] is False
    status = run_json(f"{nod} --json daemon status")
    assert status["data"]["snapshot"]["paused"] is False

    machine.succeed(
        f"{nod} --json-stream daemon events --follow > /tmp/follow.ndjson 2> /tmp/follow.err & echo $! > /tmp/follow.pid"
    )
    time.sleep(1)
    run_json(f"{nod} --json daemon pause")
    run_json(f"{nod} --json daemon resume")
    machine.wait_until_succeeds(
        "grep -q '\"daemon_paused\"' /tmp/follow.ndjson && grep -q '\"daemon_resumed\"' /tmp/follow.ndjson"
    )
    machine.succeed("kill $(cat /tmp/follow.pid) 2>/dev/null || true")

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle before reload",
    )
    reload = run_json(f"{nod} --json daemon reload")
    assert reload["data"]["integrations"] == 0, reload
    page = run_json(f"{nod} --json daemon events --tail 100")
    reloaded = sum(
        1
        for record in page["data"]["records"]
        if record["event"]["type"] == "daemon_reloaded"
    )
    assert reloaded >= 1, "control reload should emit daemon_reloaded"

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle before SIGHUP",
    )
    machine.succeed("systemctl kill --signal=HUP nod-daemon.service")
    page = wait_for_json(
        f"{nod} --json daemon events --tail 100",
        lambda value: sum(
            1
            for record in value["data"]["records"]
            if record["event"]["type"] == "daemon_reloaded"
        )
        > reloaded,
        "SIGHUP daemon_reloaded event",
    )

    latest = run_json(f"{nod} --json daemon events --tail 1")["data"]["latest_cursor"]
    after_latest = run_json(
        f"{nod} --json daemon events --after {shlex.quote(latest)}"
    )
    assert after_latest["data"]["records"] == [], after_latest

    status_code, out = machine.execute(
        f"{nod} --json daemon events --after bogus:999"
    )
    assert status_code == 2, f"expired cursor exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["code"] == "daemon.cursor_expired", value["error"]

    reader_status = run_json(
        f"{runuser} -u reader -- {nod} --json daemon status"
    )
    assert reader_status["ok"] is True
    assert reader_status["data"]["snapshot"]["lifecycle"] == "running"
    reader_events = run_json(
        f"{runuser} -u reader -- {nod} --json daemon events --tail 1"
    )
    assert reader_events["ok"] is True

    status_code, out = machine.execute(
        f"{runuser} -u reader -- {nod} --json daemon trigger"
    )
    assert status_code == 3, f"policy-denied trigger exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["kind"] == "refused", value["error"]
    assert value["error"]["code"] == "policy.denied", value["error"]

    operator_trigger = run_json(
        f"{runuser} -u operator -- {nod} --json daemon trigger"
    )
    assert operator_trigger["data"]["outcome"] in ("started", "queued"), operator_trigger

    # Per-agent credential over the real socket: operator (agents_manage)
    # issues a token bound to reader, the token authenticates reader as
    # agent:ci, invalid/revoked tokens fail closed.
    agent_add = run_json(
        f"{runuser} -u operator -- {nod} --json agent add ci "
        "--owner reader --socket /run/nod/daemon.sock"
    )
    assert agent_add["data"]["agent"] == "ci", agent_add
    assert agent_add["data"]["owner_user"] == "reader", agent_add
    agent_token = agent_add["data"]["token"]
    assert agent_token.startswith("nod_"), agent_token
    private_mode = machine.succeed("stat -c '%a' /var/lib/nod/private").strip()
    assert private_mode == "700", f"private dir mode is {private_mode}, expected 700"
    agents_mode = machine.succeed("stat -c '%a' /var/lib/nod/private/agents.json").strip()
    agents_owner = machine.succeed("stat -c '%U:%G' /var/lib/nod/private/agents.json").strip()
    assert agents_mode == "600", f"agents.json mode is {agents_mode}, expected 600"
    assert agents_owner == "nod:nod", f"agents.json owner is {agents_owner}, expected nod:nod"

    agent_trigger = run_json(
        f"{runuser} -u reader -- {env_bin} NOD_AGENT_TOKEN={agent_token} "
        f"{nod} --json daemon trigger"
    )
    assert agent_trigger["data"]["outcome"] in ("started", "queued"), agent_trigger

    status_code, out = machine.execute(
        f"{runuser} -u reader -- {env_bin} NOD_AGENT_TOKEN=nod_invalid "
        f"{nod} --json daemon status"
    )
    assert status_code == 1, f"invalid token exit {status_code}: {out}"
    value = parse_json(out)
    assert value["error"]["kind"] == "auth", value["error"]
    assert value["error"]["code"] == "auth.invalid_token", value["error"]

    run_json(
        f"{runuser} -u operator -- {nod} --json agent revoke ci "
        "--socket /run/nod/daemon.sock"
    )
    status_code, out = machine.execute(
        f"{runuser} -u reader -- {env_bin} NOD_AGENT_TOKEN={agent_token} "
        f"{nod} --json daemon status"
    )
    assert status_code == 1, f"revoked token exit {status_code}: {out}"
    value = parse_json(out)
    assert value["error"]["code"] == "auth.invalid_token", value["error"]

    # Cross-user approvals and shared audit/provider state: the operator
    # approves a provider plan and the reader consumes it. Both accounts are
    # only in group nod, never the owner of the state directory.
    machine.succeed("mkdir -p /tmp/nod-provider && chmod 755 /tmp/nod-provider")
    machine.succeed(
        "cat > /tmp/nod-provider/desired.json <<'EOF'\n"
        '{"resources": []}\n'
        "EOF\n"
    )
    machine.succeed(
        "cat > /tmp/nod-provider/config.toml <<'EOF'\n"
        "[integrations.example]\n"
        f'command = "{example_provider}"\n'
        'desired = "/tmp/nod-provider/desired.json"\n'
        "apply = true\n\n"
        "[integrations.example.settings]\n"
        'state = "/tmp/nod-provider-state.json"\n'
        "EOF\n"
    )
    machine.succeed("chmod 644 /tmp/nod-provider/*.json /tmp/nod-provider/config.toml")
    reader_common = (
        f"{runuser} -u reader -- {env_bin} "
        f"NOD_STATE_DIR=/var/lib/nod {nod} --policy /etc/nod/policy.toml "
        f"--json integration plan example --config /tmp/nod-provider/config.toml "
        "--state-dir /var/lib/nod "
        "--flake /tmp/nod-provider"
    )
    plan = run_json(reader_common)
    assert plan["operation"] == "integration_plan", plan
    plan_hash = plan["data"]["plan_hash"]
    assert plan_hash.startswith("sha256:"), plan_hash

    approve = run_json(
        f"{runuser} -u operator -- {nod} --policy /etc/nod/policy.toml "
        "--json approve --capability integration_apply "
        f"--plan-hash {plan_hash} --ttl 5m --state-dir /var/lib/nod"
    )
    approval_id = approve["data"]["id"]
    private_approvals = "/var/lib/nod/private/approvals.json"
    file_mode = machine.succeed(f"stat -c '%a' {private_approvals}").strip()
    file_owner = machine.succeed(f"stat -c '%U:%G' {private_approvals}").strip()
    assert file_mode == "600", f"{private_approvals} mode is {file_mode}, expected 600"
    assert file_owner == "nod:nod", f"{private_approvals} owner is {file_owner}, expected nod:nod"
    assert machine.execute("test ! -e /var/lib/nod/approvals.json")[0] == 0

    applied = run_json(
        f"{reader_common.replace('integration plan', 'integration apply')} --plan-hash {plan_hash} "
        f"--approval-id {approval_id}",
        timeout=120,
    )
    assert applied["operation"] == "integration_apply", applied

    approvals = run_json(
        f"{runuser} -u operator -- {nod} --json approvals --state-dir /var/lib/nod"
    )
    entry = next(
        item for item in approvals["data"]["approvals"] if item["id"] == approval_id
    )
    assert entry["used_at"] is not None, entry
    assert entry["created_by"]["user"] == "operator", entry

    for path in [
        "/var/lib/nod/shared/integrations",
        "/var/lib/nod/shared/integrations/example.ownership.json",
    ]:
        file_mode = machine.succeed(f"stat -c '%a' {path}").strip()
        file_group = machine.succeed(f"stat -c '%G' {path}").strip()
        expected = "2770" if path.endswith("integrations") else "660"
        assert file_mode == expected, f"{path} mode is {file_mode}, expected {expected}"
        assert file_group == "nod", f"{path} group is {file_group}, expected nod"
    for path in [
        "/var/lib/nod/private/audit.jsonl",
        "/var/lib/nod/private/audit.key",
    ]:
        file_mode = machine.succeed(f"stat -c '%a' {path}").strip()
        file_owner = machine.succeed(f"stat -c '%U:%G' {path}").strip()
        assert file_mode == "600", f"{path} mode is {file_mode}, expected 600"
        assert file_owner == "nod:nod", f"{path} owner is {file_owner}, expected nod:nod"
    file_mode = machine.succeed("stat -c '%a' /var/lib/nod/audit.pub").strip()
    file_owner = machine.succeed("stat -c '%U:%G' /var/lib/nod/audit.pub").strip()
    assert file_mode == "644", f"audit.pub mode is {file_mode}, expected 644"
    assert file_owner == "nod:nod", f"audit.pub owner is {file_owner}, expected nod:nod"

    audit = run_json(
        f"{runuser} -u operator -- {nod} --json audit "
        "--flake /tmp/nod-provider"
    )
    entries = audit["data"]["entries"]
    assert any(
        entry.get("actor") and entry["actor"]["user"] == "reader"
        for entry in entries
    ), entries
    assert all(entry.get("signature") for entry in entries), entries
    verified = run_json(
        f"{runuser} -u operator -- {nod} --json audit --verify"
    )
    assert verified["operation"] == "audit_verify", verified
    assert verified["data"]["valid"] is True, verified
    assert verified["data"]["entries"] >= 1, verified

    # Mutating CLI-only commands are authorized by CLI capability and audited
    # through the daemon when it is active.
    machine.succeed(
        f"{runuser} -u operator -- {nod} init /tmp/nod-cli-init "
        "--template minimal --name vm-cli"
    )
    audit = run_json(
        f"{runuser} -u operator -- {nod} --json audit "
        "--flake /tmp/nod-provider"
    )
    assert any(
        entry.get("operation") == "cli"
        and "cli_init" in (entry.get("detail") or "")
        and entry.get("actor", {}).get("user") == "operator"
        for entry in audit["data"]["entries"]
    ), audit["data"]["entries"]

    # RuntimeDirectoryPreserve keeps /run/nod (activation record, logs and
    # lock file) across a daemon stop/restart during self-activation.
    machine.succeed("printf preserved > /run/nod/activation-preserve-check")
    machine.succeed("systemctl restart nod-daemon.service")
    machine.wait_for_unit("nod-daemon.service")
    machine.wait_until_succeeds("test -S /run/nod/daemon.sock")
    assert machine.succeed("cat /run/nod/activation-preserve-check").strip() == "preserved"
    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["lifecycle"] == "running",
        "daemon running after restart",
    )

    drain = run_json(f"{nod} --json daemon drain")
    assert drain["data"]["draining"] is True
    machine.wait_until_fails("systemctl is-active --quiet nod-daemon.service")
    machine.wait_until_succeeds("test ! -e /run/nod/daemon.sock")
  '';
}
