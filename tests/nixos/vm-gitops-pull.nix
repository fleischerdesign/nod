# Real two-VM GitOps pull-permit verification.
#
# Real: a controller CLI node and a runtime-only target over direct-only Iroh.
# The controller builds the target closure locally, serves it through core
# store-path serving, issues signed `gitops-permit-v2` permits carrying closure
# digest and store sources, and polls target status/health. The target runs
# `[gitops.pull]`, accepts verified permits, enforces local policy on the
# worker actor, delta-pulls and verifies the store closure, activates locally
# under the deployment lock and records results. Cache and artifacts are
# disabled. The check covers offline failure/retry, target policy denial
# without activation and a later successful retry with monotonic authority
# epoch/permit sequence. Offline/deterministic: no public relays, no SSH, no
# substituters; local VM network only.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsPath = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-gitops-pull-minimal-flake";
    destination = "/flake.nix";
    text = ''
      {
        inputs = {};
        outputs = { self }: {
          nixosConfigurations = {};
        };
      }
    '';
  };

  closureBuilder = ''
    set -euo pipefail
    mkdir -p "$out/bin"
    cat > "$out/bin/switch-to-configuration" <<'SH'
    #!/bin/sh
    set -euo pipefail
    closure="''${0%/bin/switch-to-configuration}"
    mkdir -p /run/nod-test
    printf '%s %s\n' "$closure" "$1" >> /run/nod-test/activations.log
    SH
    chmod +x "$out/bin/switch-to-configuration"
  '';

  mkNode = hostName: { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.hostName = hostName;
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ minimalFlake ];

    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.git
      pkgs.util-linux
      pkgs.coreutils
      pkgs.bash
      pkgs.gawk
      pkgs.gnugrep
      pkgs.gnused
      pkgs.iproute2
      pkgs.openssl
      pkgs.findutils
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-gitops-pull";

  nodes.control = mkNode "control";
  nodes.target = mkNode "target";

  testScript = ''
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    flake = "${minimalFlake}"
    bash_bin = "${bashBin}"
    coreutils_path = "${coreutilsPath}"
    closure_builder = r"""
    ${closureBuilder}
    """
    closure_builder = closure_builder.replace(
        "mkdir -p /run/nod-test", f"{coreutils_path}/mkdir -p /run/nod-test"
    )

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=240, expect_ok=True):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        if expect_ok:
            assert status == 0, f"{cmd} failed with {status}: {out}"
        value = parse_json(out) if out.strip() else None
        if expect_ok and value is not None:
            assert value.get("ok") is True, value
        return status, value

    def global_ip(machine):
        return machine.succeed(
            "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
        ).strip()

    def node_id_for_key(machine, key_path):
        machine.succeed(
            "printf '\\x30\\x2e\\x02\\x01\\x00\\x30\\x05\\x06\\x03\\x2b\\x65\\x70\\x04\\x22\\x04\\x20' > /root/key.der"
        )
        machine.succeed(f"cat {key_path} >> /root/key.der")
        raw = machine.succeed(
            "openssl pkey -inform DER -in /root/key.der -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \\n'"
        )
        node_id = raw.strip()
        assert len(node_id) == 64 and all(c in "0123456789abcdef" for c in node_id), node_id
        return node_id

    def write_file(machine, path, content):
        machine.succeed(f"cat > {path} <<'EOF'\n{content}\nEOF")

    def wait_for_daemon(machine, socket, label, timeout=120):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            status, out = machine.execute(
                f"{nod} --json daemon status --socket {socket} --flake {flake}",
                timeout=dt.timedelta(seconds=30),
            )
            if status == 0:
                try:
                    value = parse_json(out)
                    if value.get("ok") and value["data"]["snapshot"]["lifecycle"] == "running":
                        return value["data"]["snapshot"]
                    last = value
                except Exception as error:
                    last = f"{error}: {out!r}"
            else:
                last = f"status {status}: {out!r}"
            time.sleep(0.5)
        raise AssertionError(f"timed out waiting for {label}; last={last}")

    def iroh_ticket(snapshot):
        transports = snapshot["node_descriptor"]["transports"]
        iroh = [entry for entry in transports if entry["transport"] == "iroh"]
        assert len(iroh) == 1 and iroh[0]["ready"], transports
        ticket = iroh[0]["address"]
        assert ticket.startswith("nod-iroh:v1:"), ticket
        return ticket

    def start_daemon(machine, unit, config_path, socket, policy_path, state_dir):
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --node-config {config_path} --policy {policy_path} "
            f"--socket {socket} --state-dir {state_dir}"
        )
        machine.wait_until_succeeds(f"test -S {socket}", timeout=90)
        return wait_for_daemon(machine, socket, f"{unit} daemon running")

    def pull_status(machine):
        _, value = run_json(
            machine,
            f"{nod} --json sync --flake {flake} --node-config /root/target-node.toml pull-status",
            timeout=60,
        )
        return value["data"]

    def activation_rows():
        status, out = target.execute("cat /run/nod-test/activations.log 2>/dev/null || true")
        assert status == 0, out
        rows = []
        for line in out.strip().splitlines():
            parts = line.split()
            if len(parts) == 2:
                rows.append(parts)
        return rows

    def rollout_state(machine):
        return json.loads(
            machine.succeed("cat /var/lib/nod-control/shared/gitops-rollout.json")
        )

    start_all()
    machines = [control, target]
    for machine in machines:
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )

    control_ip = global_ip(control)
    target_ip = global_ip(target)
    assert control_ip and target_ip, (control_ip, target_ip)

    for machine, name in [(control, "control"), (target, "target")]:
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    control_id = node_id_for_key(control, "/root/control-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")

    control_config = f"""
    [identity]
    key_path = "/root/control-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-control"

    [capabilities]
    enabled = ["desired.gitops", "transport.iroh", "store.serve", "store.pull", "exec.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{control_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [store.trust]
    trusted_nodes = ["{target_id}"]
    require_nix_signatures = false
    [store.serve]
    enabled = true
    [store.staging]
    min_free_bytes = 0

    [peers.target]
    node_id = "{target_id}"
    store_serve = true

    [gitops]
    all = true

    [gitops.build]
    pool = []
    allow_self_build = false
    allow_local_fallback = true
    max_parallel = 1
    """
    target_config = f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control_id}"]

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = [
      "desired.gitops",
      "transport.iroh",
      "store.pull",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "exec.probe",
      "exec.status",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 4101

    [store.trust]
    trusted_nodes = ["{control_id}"]
    require_nix_signatures = false
    [store.staging]
    min_free_bytes = 0
    [authority]
    kind = "local_gitops"

    [gitops.pull]
    enabled = true
    actions = ["switch", "boot", "rollback"]
    """
    write_file(control, "/root/control-node.toml", control_config)
    write_file(target, "/root/target-node.toml", target_config)

    deny_policy = f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "read-only"
    actors = ["user:root", "node:{control_id}"]
    capabilities = [
      "exec.status",
      "exec.health",
      "exec.probe",
      "fleet_status",
      "fleet_plan",
    ]
    effect = "allow"
    """
    allow_policy = f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "coordinator-pull"
    actors = ["user:root", "node:{control_id}"]
    capabilities = [
      "store.pull",
      "store_pull",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "exec.status",
      "exec.probe",
      "fleet_status",
      "fleet_plan",
      "deploy_apply",
      "rollback_apply",
    ]
    effect = "allow"
    """
    write_file(target, "/root/target-deny-policy.toml", deny_policy)
    write_file(target, "/root/target-allow-policy.toml", allow_policy)

    target.succeed("mkdir -p /root/fleet /nix/var/nix/profiles /run/nod-test")
    target.succeed(f"cp {flake}/flake.nix /root/fleet/flake.nix")
    target.succeed("rm -rf /var/lib/nod-target")

    target_snapshot = start_daemon(
        target,
        "nod-target",
        "/root/target-node.toml",
        "/run/nod-target.sock",
        "/root/target-deny-policy.toml",
        "/var/lib/nod-target",
    )
    target_ticket = iroh_ticket(target_snapshot)
    assert target_snapshot["node_descriptor"]["node_id"] == target_id

    control.succeed("mkdir -p /root/fleet /var/lib/nod-control")
    write_file(control, "/root/fleet/closure.sh", closure_builder)
    write_file(
        control,
        "/root/fleet/flake.nix",
        (
            "{\n"
            '  description = "nod vm gitops pull";\n'
            "  inputs = {};\n"
            "  outputs = { self }: let\n"
            '    mkTarget = target: derivation {\n'
            '      name = "nod-gitops-''${target}";\n'
            '      system = "x86_64-linux";\n'
            f'      builder = "{bash_bin}";\n'
            f'      PATH = "{coreutils_path}";\n'
            "      TARGET = target;\n"
            '      args = [ "-e" "-c" (builtins.readFile ./closure.sh) ];\n'
            "    };\n"
            "  in {\n"
            "    nixosConfigurations = {\n"
            "      target = {\n"
            "        config = {\n"
            "          nod = {\n"
            "            enable = true;\n"
            f'            peerEndpoint = "{target_ticket}";\n'
            f'            nodeId = "{target_id}";\n'
            '            tags = [ "target" ];\n'
            '            expectedCapabilities = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" ];\n'
            "            build = { };\n"
            "            rollout = { };\n"
            "            healthChecks = { systemd = { }; };\n"
            "            hooks = { };\n"
            "            daemon = { enable = false; };\n"
            "            node = {\n"
            '              capabilities.enabled = [ "desired.gitops" "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" "transport.iroh" ];\n'
            f'              store.trust.trustedNodes = [ "{control_id}" ];\n'
            "              store.trust.requireNixSignatures = false;\n"
            '              gitops.pull = { enabled = true; actions = [ "switch" "boot" "rollback" ]; };\n'
            '              authority = { kind = "local_gitops"; };\n'
            "            };\n"
            "          };\n"
            "          system.build.toplevel = mkTarget \"target\";\n"
            "        };\n"
            "      };\n"
            "    };\n"
            "  };\n"
            "}\n"
        ),
    )

    control_env = (
        "NOD_NODE_CONFIG=/root/control-node.toml "
        "NOD_STATE_DIR=/var/lib/nod-control "
    )
    switch_cmd = (
        f"{control_env}{nod} --json switch target --flake /root/fleet "
        "--action boot --strategy all --concurrency 1 --auto-rollback"
    )

    # 1. Target is offline: permit delivery fails, no silent success and no
    #    local activation; the failed rollout is persisted.
    target.succeed("systemctl stop nod-target")
    status, offline = run_json(control, switch_cmd, timeout=300, expect_ok=False)
    assert status != 0, offline
    details = (offline.get("error") or {}).get("details") or {}
    outcomes = details.get("outcomes") or []
    assert any(outcome.get("host") == "target" and not outcome.get("ok") for outcome in outcomes), offline
    assert activation_rows() == []
    assert rollout_state(control)["phase"] == "failed"

    # 2. Target returns with a policy that denies pull-store execution for the
    #    permit signer: the permit is accepted, execution fails at policy and
    #    the coordinator records a failed target without activating anything.
    restarted = start_daemon(
        target,
        "nod-target",
        "/root/target-node.toml",
        "/run/nod-target.sock",
        "/root/target-deny-policy.toml",
        "/var/lib/nod-target",
    )
    assert iroh_ticket(restarted) == target_ticket, "fixed-port target ticket changed across restart"
    status, denied = run_json(control, switch_cmd, timeout=300, expect_ok=False)
    assert status != 0, denied
    denied_details = (denied.get("error") or {}).get("details") or {}
    denied_outcomes = denied_details.get("outcomes") or []
    assert any(outcome.get("host") == "target" and not outcome.get("ok") for outcome in denied_outcomes), denied
    assert activation_rows() == []
    denied_status = pull_status(target)
    assert denied_status["executed_count"] >= 1, denied_status
    denied_result = denied_status["latest_result"]
    assert denied_result["status"] == "failed", denied_result
    assert denied_result["stage"] == "policy", denied_result
    assert "policy.denied" in (denied_result.get("detail") or ""), denied_result
    denied_sequence = denied_result["sequence"]
    denied_epoch = denied_result["authority_epoch"]
    assert rollout_state(control)["phase"] == "failed"

    # 3. Target policy allows the signer: the next permit has a newer epoch
    #    and sequence, transfers and verifies the artifact, activates the
    #    closure locally and reports healthy to the coordinator.
    target.succeed("systemctl stop nod-target")
    allowed = start_daemon(
        target,
        "nod-target",
        "/root/target-node.toml",
        "/run/nod-target.sock",
        "/root/target-allow-policy.toml",
        "/var/lib/nod-target",
    )
    assert iroh_ticket(allowed) == target_ticket, "fixed-port target ticket changed across restart"
    _, switched = run_json(control, switch_cmd, timeout=300)
    assert switched["ok"] is True, switched
    switched_outcomes = switched["data"]["outcomes"]
    assert len(switched_outcomes) == 1, switched_outcomes
    assert switched_outcomes[0]["host"] == "target", switched_outcomes
    assert switched_outcomes[0]["ok"] is True, switched_outcomes

    rows = activation_rows()
    assert len(rows) == 1, rows
    closure_path, action = rows[0]
    assert closure_path.startswith("/nix/store/"), rows
    assert action == "boot", rows
    target.succeed(f"test -x {closure_path}/bin/switch-to-configuration")
    assert target.execute("test ! -e /var/lib/nod-target/shared/artifacts")[0] == 0
    assert target.execute("test ! -e /var/lib/nod-target/shared/cache")[0] == 0
    assert control.execute("test ! -e /var/lib/nod-control/shared/artifacts")[0] == 0
    profile = target.succeed("readlink -f /nix/var/nix/profiles/system").strip()
    assert closure_path in profile, (closure_path, profile)

    final_status = pull_status(target)
    assert final_status["executed_count"] >= 2, final_status
    latest = final_status["latest_result"]
    assert latest["status"] == "succeeded", latest
    assert latest["stage"] == "completed", latest
    assert latest["sequence"] > denied_sequence, (latest, denied_sequence)
    assert latest["authority_epoch"] > denied_epoch, (latest, denied_epoch)
    assert latest["expected_closure"] == closure_path, (latest, closure_path)
    state = rollout_state(control)
    assert state["phase"] == "completed", state
    assert state["hosts"]["target"]["state"] == "deployed", state
    assert state["hosts"]["target"]["last_permit_sequence"] >= latest["sequence"], state

    _, daemon_status = run_json(
        target,
        f"{nod} --json daemon status --socket /run/nod-target.sock --flake {flake}",
        timeout=60,
    )
    snapshot = daemon_status["data"]["snapshot"]
    assert snapshot["workers"]["pull"] is True, snapshot
    assert snapshot["workers"]["gitops"] is False, snapshot
    assert snapshot["pull"]["status"]["latest_result"]["status"] == "succeeded", snapshot

    target.execute("systemctl stop nod-target 2>/dev/null || true")
  '';
}
