# Real five-VM distributed GitOps build verification.
#
# Real: a GitOps controller daemon, two runtime-only distributed builders
# (`build.execute`) and two targets (capability push + signed pull permit) over
# direct-only Iroh. The controller evaluates a pinned flake DAG, runs a
# daemon-managed distributed build campaign, spreads independent derivation
# steps across both builders (real Nix builds), verifies/pulls outputs through
# the artifact plane, distributes the final closure with G2/G3 trust checks,
# rolls out both targets, survives offline builder failover and a controller
# restart/resume, and checks deterministic auto-fallback preview and policy
# denial. Offline/deterministic: no public relays, no SSH, no substituters; local
# VM network only.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  busybox = pkgs.pkgsStatic.busybox;
  busyboxBin = "${busybox}/bin/busybox";
  coreutilsPath = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-gitops-distributed-minimal-flake";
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

  closureScript = ''
    set -euo pipefail
    mkdir -p "$out/bin"
    ln -s /run/nod-base-system/sw "$out/sw"
    if [ "''${NONDET:-0}" = "1" ]; then
      { date +%s; head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n'; } > "$out/builders"
    else
      cat "$LEAF_A" "$LEAF_B" > "$out/builders"
    fi
    if [ "''${SLEEP_SECS:-0}" != "0" ]; then
      sleep "''${SLEEP_SECS}"
    fi
    cat > "$out/bin/switch-to-configuration" <<'SH'
    #!/bin/sh
    set -euo pipefail
    closure="''${0%/bin/switch-to-configuration}"
    ${coreutilsPath}/mkdir -p /run/nod-test
    ${coreutilsPath}/ln -sfn "$closure" /run/current-system
    printf '%s %s\n' "$closure" "$1" >> /run/nod-test/activations.log
    SH
    chmod +x "$out/bin/switch-to-configuration"
  '';

  mkNode = hostName: { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.hostName = hostName;
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ minimalFlake busybox ];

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
      pkgs.curl
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-gitops-distributed";

  nodes.control = mkNode "control";
  nodes.builder_a = mkNode "builder-a";
  nodes.builder_b = mkNode "builder-b";
  nodes.target_a = mkNode "target-a";
  nodes.target_b = mkNode "target-b";

  testScript = ''
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    flake_meta = "${minimalFlake}"
    busybox_bin = "${busyboxBin}"
    closure_script = r"""
    ${closureScript}
    """

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=300, expect_ok=True):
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
                f"{nod} --json daemon status --socket {socket} --flake {flake_meta}",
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

    def start_daemon(machine, unit, config_path, socket, state_dir, policy_path=None):
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
        machine.execute(f"systemctl reset-failed {unit} 2>/dev/null || true")
        policy_arg = f"--policy {policy_path} " if policy_path else ""
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --node-config {config_path} {policy_arg}"
            f"--socket {socket} --state-dir {state_dir}"
        )
        machine.wait_until_succeeds(f"test -S {socket}", timeout=90)
        return wait_for_daemon(machine, socket, f"{unit} daemon running")

    def stop_daemon(machine, unit):
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")

    def builder_config(name, key, ip, port, control_id, control_ticket, other_id, other_ip, targets, other_port=None):
        trusted = [control_id]
        if other_id:
            trusted.append(other_id)
        trusted.extend(targets)
        trusted_toml = ", ".join(f'"{item}"' for item in sorted(set(trusted)))
        target_peer_blocks = "\n".join(
            f'[peers.target-{index}]\nnode_id = "{target_id}"\nstore_serve = true\n'
            for index, target_id in enumerate(targets)
        )
        other_builder_peer = (
            f'\n[peers.builder-peer]\nnode_id = "{other_id}"\nstore_serve = true\n'
            if other_id
            else ""
        )
        return f"""
    [identity]
    key_path = "/root/{name}-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control_id}"]

    [state]
    root = "/var/lib/nod-{name}"

    [capabilities]
    enabled = ["transport.iroh", "build.execute", "exec.build", "store.pull", "store.serve"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = {port}

    [artifacts]
    enabled = true
    max_blob_bytes = 16384
    trusted_nodes = [{trusted_toml}]

    [store.trust]
    trusted_nodes = [{trusted_toml}]
    require_nix_signatures = false
    [store.serve]
    enabled = true
    [store.staging]
    min_free_bytes = 0

    [build]
    adapters = ["nix"]
    slots = 1
    lease_ttl_secs = 120
    lease_renew_interval_secs = 30
    step_timeout_secs = 300
    min_free_bytes = 0
    platforms = ["x86_64-linux"]

    [build.coordinator_quotas]
    "node:{control_id}" = 2

    [peers.control]
    node_id = "{control_id}"
    endpoint = "{control_ticket}"
    expected_capabilities = ["desired.gitops", "store.serve", "store.pull"]
    store_serve = true

    {target_peer_blocks}
    {other_builder_peer}
    """

    def builder_policy(control_id):
        return f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "builder"
    actors = ["user:root", "node:{control_id}"]
    capabilities = [
      "exec.build",
      "build.execute",
      "store.pull",
      "store_pull",
      "store.serve",
      "store_serve",
      "fleet_plan",
      "fleet_status",
    ]
    effect = "allow"
    """

    def target_config(name, key, ip, port, control_id, trusted, pull=False):
        trusted_all = list(trusted)
        if control_id not in trusted_all:
            trusted_all.append(control_id)
        trusted_toml = ", ".join(f'"{item}"' for item in trusted_all)
        caps = [
            "transport.iroh",
            "store.pull",
            "exec.activate",
            "exec.rollback",
            "exec.health",
            "exec.probe",
            "exec.status",
        ]
        if pull:
            caps.insert(0, "desired.gitops")
        capabilities = ", ".join(f'"{cap}"' for cap in caps)
        pull_section = ""
        if pull:
            pull_section = """
    [authority]
    kind = "local_gitops"

    [gitops.pull]
    enabled = true
    actions = ["switch", "boot", "rollback"]
    """
        return f"""
    [identity]
    key_path = "/root/{name}-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control_id}"]

    [state]
    root = "/var/lib/nod-{name}"

    [capabilities]
    enabled = [{capabilities}]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = {port}

    {pull_section}

    [store.trust]
    trusted_nodes = [{trusted_toml}]
    require_nix_signatures = false
    [store.staging]
    min_free_bytes = 0
    """

    def target_policy(control_id):
        return f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "target"
    actors = ["user:root", "node:{control_id}"]
    capabilities = [
      "store.pull",
      "store_pull",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "exec.probe",
      "exec.status",
      "fleet_plan",
      "fleet_status",
      "deploy_apply",
      "rollback_apply",
    ]
    effect = "allow"
    """

    def control_config(name, key, ip, port, control_id, peers, distributed="required", pool="tag:builder", verification="trusted-builder"):
        peer_blocks = ""
        for peer_name, peer_id, peer_ticket in peers:
            if peer_name.startswith("builder"):
                caps = '["build.execute", "exec.build", "store.serve", "store.pull"]'
            else:
                caps = '["store.pull", "exec.activate", "exec.rollback", "exec.health", "exec.probe", "exec.status"]'
            peer_blocks += f"""
    [peers.{peer_name}]
    node_id = "{peer_id}"
    endpoint = "{peer_ticket}"
    expected_capabilities = {caps}
    store_serve = true
    """
        trust_anchors = sorted({peer[1] for peer in peers if peer[0].startswith("builder") or peer[0].startswith("target")})
        anchors_toml = ", ".join(f'"{item}"' for item in trust_anchors)
        adapter_settings = ""
        if verification == "rebuild-verify":
            adapter_settings = "[build.adapter_settings]\n    rebuild_verify_names = \"nod-dist-leaf-a nod-dist-leaf-b nod-dist-target-a nod-dist-target-b\"\n"
        return f"""
    [identity]
    key_path = "/root/{key}"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = [{anchors_toml}]

    [state]
    root = "/var/lib/nod-{name}"

    [capabilities]
    enabled = ["desired.gitops", "transport.iroh", "store.serve", "store.pull"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = {port}

    [artifacts]
    enabled = true
    max_blob_bytes = 16384
    trusted_nodes = [{", ".join(f'"{peer[1]}"' for peer in peers if peer[0].startswith("builder") or peer[0].startswith("target"))}]

    [store.trust]
    trusted_nodes = [{", ".join(f'"{peer[1]}"' for peer in peers if peer[0].startswith("builder") or peer[0].startswith("target"))}]
    require_nix_signatures = false
    [store.serve]
    enabled = true
    [store.staging]
    min_free_bytes = 0

    [build]
    adapters = ["nix"]
    slots = 1
    min_free_bytes = 0
    platforms = ["x86_64-linux"]
    {adapter_settings}

    [gitops]
    remote = "origin"
    branch = "main"
    flake_path = "/srv/nod"
    interval_secs = 15
    gate_interval_secs = 15
    tag = "target"
    strategy = "all"
    concurrency = 2
    fail_fast = false
    auto_rollback = false

    [gitops.build]
    pool = ["{pool}"]
    allow_self_build = false
    allow_local_fallback = false
    max_parallel = 2
    distributed = "{distributed}"
    verification = "{verification}"
    """ + peer_blocks

    def flake_text(control_id, control_ticket, builder_a_id, builder_a_ticket, builder_b_id, builder_b_ticket, target_a_id, target_a_ticket, target_b_id, target_b_ticket, version, sleep_secs=0):
        nondet = "1" if version == "bad" else "0"
        control_meta = (
            '              capabilities.enabled = [ "desired.gitops" "transport.iroh" "store.serve" "store.pull" ];\n'
            '              artifacts.enabled = true;\n'
            '              artifacts.maxBlobBytes = 16384;\n'
            f'              artifacts.trustedNodes = [ "{builder_a_id}" "{builder_b_id}" "{target_a_id}" "{target_b_id}" ];\n'
            f'              store.trust.trustedNodes = [ "{builder_a_id}" "{builder_b_id}" "{target_a_id}" "{target_b_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
            '              store.serve.enabled = true;\n'
            '              gitops = { tag = "target"; flake_path = "/srv/nod"; };\n'
        )
        builder_meta = lambda: (
            '              capabilities.enabled = [ "build.execute" "exec.build" "store.pull" "store.serve" "transport.iroh" ];\n'
            '              artifacts.enabled = true;\n'
            '              artifacts.maxBlobBytes = 16384;\n'
            f'              artifacts.trustedNodes = [ "{control_id}" "{builder_a_id}" "{builder_b_id}" ];\n'
            f'              store.trust.trustedNodes = [ "{control_id}" "{builder_a_id}" "{builder_b_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
            '              store.serve.enabled = true;\n'
            '              build = { adapters = [ "nix" ]; slots = 1; platforms = [ "x86_64-linux" ]; };\n'
        )
        target_meta = lambda pull: (
            '              capabilities.enabled = [ '
            + ('"desired.gitops" ' if pull else "")
            + '"store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" "transport.iroh" ];\n'
            f'              store.trust.trustedNodes = [ "{control_id}" "{builder_a_id}" "{builder_b_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
            + ('              gitops.pull = { enabled = true; actions = [ "switch" "boot" "rollback" ]; };\n' if pull else "")
            + ('              authority = { kind = "local_gitops"; };\n' if pull else "")
        )
        def host_block(name, node_id, ticket, tags, expected, build_attr, node_meta, daemon_enable=False):
            daemon_flag = "true" if daemon_enable else "false"
            return (
                f'      {name} = {{\n'
                f'        config = {{\n'
                f'          nod = {{\n'
                f'            enable = true;\n'
                f'            peerEndpoint = "{ticket}";\n'
                f'            nodeId = "{node_id}";\n'
                f'            tags = [ {tags} ];\n'
                f'            expectedCapabilities = [ {expected} ];\n'
                f'            build = {{ }};\n'
                f'            rollout = {{ }};\n'
                f'            healthChecks = {{ systemd = {{ }}; }};\n'
                f'            hooks = {{ }};\n'
                f'            daemon = {{ enable = {daemon_flag}; }};\n'
                f'            node = {{\n'
                f'{node_meta}'
                f'            }};\n'
                f'          }};\n'
                f'          system.build.toplevel = {build_attr};\n'
                f'        }};\n'
                f'      }};\n'
            )
        blocks = [
            host_block(
                "control",
                control_id,
                control_ticket,
                '"controller"',
                '"desired.gitops" "store.serve" "store.pull"',
                f'mkLeaf "nod-dist-control" "control-{version}"',
                control_meta,
                daemon_enable=True,
            ),
        ]
        for name, node_id, ticket in [
            ("builder-a", builder_a_id, builder_a_ticket),
            ("builder-b", builder_b_id, builder_b_ticket),
        ]:
            blocks.append(
                host_block(
                    name,
                    node_id,
                    ticket,
                    '"builder"',
                    '"build.execute" "exec.build" "store.serve" "store.pull"',
                    f'mkTarget "builder-{name}" "{version}"',
                    builder_meta(),
                )
            )
        for target_name, node_id, ticket, pull in [
            ("target-a", target_a_id, target_a_ticket, False),
            ("target-b", target_b_id, target_b_ticket, True),
        ]:
            blocks.append(
                host_block(
                    target_name,
                    node_id,
                    ticket,
                    '"target"',
                    '"store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status"',
                    f'mkTarget "{target_name}" "{version}"',
                    target_meta(pull),
                )
            )
        return (
            "{\n"
            '  description = "nod vm gitops distributed build";\n'
            "  inputs = {};\n"
            "  outputs = { self }: let\n"
            "    mkLeaf = name: tag: derivation {\n"
            '      inherit name;\n'
            '      system = "x86_64-linux";\n'
            "      builder = ./busybox;\n"
            '      PATH = "''${self}/bin";\n'
            "      TAG = tag;\n"
            '      args = [ "sh" "-e" "-c" "echo \\"$TAG\\" > \\"$out\\"" ];\n'
            "    };\n"
            "    mkTarget = target: version: let\n"
            '      leafA = mkLeaf "nod-dist-leaf-a" "leaf-a-''${version}";\n'
            '      leafB = mkLeaf "nod-dist-leaf-b" "leaf-b-''${version}";\n'
            "    in derivation {\n"
            '      name = "nod-dist-''${target}";\n'
            '      system = "x86_64-linux";\n'
            "      builder = ./busybox;\n"
            '      PATH = "''${self}/bin";\n'
            '      LEAF_A = "''${leafA}";\n'
            '      LEAF_B = "''${leafB}";\n'
            f'      SLEEP_SECS = "{sleep_secs}";\n'
            f'      NONDET = "{nondet}";\n'
            '      args = [ "sh" "-e" "-c" (builtins.readFile ./closure.sh) ];\n'
            "    };\n"
            "  in {\n"
            "    nixosConfigurations = {\n"
            + "".join(blocks)
            + "    };\n"
            "  };\n"
            "}\n"
        )

    def campaign_files(control, state_root="/var/lib/nod-control"):
        status, out = control.execute(
            f"for f in {state_root}/shared/build-campaigns/*.json; do [ -f \"$f\" ] && echo \"$f\"; done; true"
        )
        assert status == 0, out
        paths = [line.strip() for line in out.splitlines() if line.strip()]
        result = []
        for path in paths:
            try:
                result.append(json.loads(control.succeed(f"cat {path}")))
            except Exception:
                pass
        return result

    def activation_count(machine):
        status, out = machine.execute(
            "if [ -f /run/nod-test/activations.log ]; then wc -l < /run/nod-test/activations.log; else echo 0; fi"
        )
        assert status == 0, out
        return int(out.strip() or "0")

    def activation_rows(machine):
        status, out = machine.execute("cat /run/nod-test/activations.log 2>/dev/null || true")
        rows = []
        for line in out.strip().splitlines():
            parts = line.split()
            if len(parts) == 2:
                rows.append(parts)
        return rows

    def push_repo(control, version, sleep_secs=0):
        text = flake_text(
            control_id,
            control_ticket,
            builder_a_id,
            builder_a_ticket,
            builder_b_id,
            builder_b_ticket,
            target_a_id,
            target_a_ticket,
            target_b_id,
            target_b_ticket,
            version,
            sleep_secs,
        )
        write_file(control, "/srv/nod/flake.nix", text)
        write_file(control, "/srv/nod/closure.sh", closure_script)
        control.succeed(
            "cd /srv/nod && git add -A && "
            "git -c user.email=nod@vm -c user.name=nod commit -m " + f"'{version}'"
        )
        control.succeed("cd /srv/nod && git push origin main")

    start_all()
    machines = [control, builder_a, builder_b, target_a, target_b]
    for machine in machines:
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    control_ip = global_ip(control)
    builder_a_ip = global_ip(builder_a)
    builder_b_ip = global_ip(builder_b)
    target_a_ip = global_ip(target_a)
    target_b_ip = global_ip(target_b)
    assert all([control_ip, builder_a_ip, builder_b_ip, target_a_ip, target_b_ip])
    base_system = control.succeed("readlink -f /run/current-system").strip()
    for target in [target_a, target_b]:
        target.succeed(f"ln -sfn {base_system} /run/nod-base-system")

    for machine, name in [
        (control, "control"),
        (builder_a, "builder-a"),
        (builder_b, "builder-b"),
        (target_a, "target-a"),
        (target_b, "target-b"),
    ]:
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    control_id = node_id_for_key(control, "/root/control-node.key")
    builder_a_id = node_id_for_key(builder_a, "/root/builder-a-node.key")
    builder_b_id = node_id_for_key(builder_b, "/root/builder-b-node.key")
    target_a_id = node_id_for_key(target_a, "/root/target-a-node.key")
    target_b_id = node_id_for_key(target_b, "/root/target-b-node.key")

    # Discover the controller's fixed-port Iroh ticket once (same key/ip/port
    # stays stable across restarts and is a direct-only local endpoint).
    control_ticket_config = f"""
    [identity]
    key_path = "/root/control-node.key"
    [trust]
    tenant = "vm"
    trust_domain = "default"
    [state]
    root = "/var/lib/nod-control-temp"
    [capabilities]
    enabled = ["transport.iroh"]
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{control_ip}"
    ipv4 = true
    ipv6 = false
    port = 4100
    """
    write_file(control, "/root/control-temp.toml", control_ticket_config)
    temp_snapshot = start_daemon(
        control,
        "nod-control-temp",
        "/root/control-temp.toml",
        "/run/nod-control-temp.sock",
        "/var/lib/nod-control-temp",
    )
    control_ticket = iroh_ticket(temp_snapshot)
    stop_daemon(control, "nod-control-temp")
    control.succeed("rm -rf /var/lib/nod-control-temp /root/control-temp.toml /run/nod-control-temp.sock")

    write_file(
        builder_a,
        "/root/builder-a-node.toml",
        builder_config(
            "builder-a",
            "builder-a-node.key",
            builder_a_ip,
            4101,
            control_id,
            control_ticket,
            builder_b_id,
            builder_b_ip,
            [target_a_id, target_b_id],
        ),
    )
    write_file(
        builder_b,
        "/root/builder-b-node.toml",
        builder_config(
            "builder-b",
            "builder-b-node.key",
            builder_b_ip,
            4102,
            control_id,
            control_ticket,
            builder_a_id,
            builder_a_ip,
            [target_a_id, target_b_id],
        ),
    )
    write_file(builder_a, "/root/builder-a-policy.toml", builder_policy(control_id))
    write_file(builder_b, "/root/builder-b-policy.toml", builder_policy(control_id))

    builder_a_snapshot = start_daemon(
        builder_a,
        "nod-builder-a",
        "/root/builder-a-node.toml",
        "/run/nod-builder-a.sock",
        "/var/lib/nod-builder-a",
        "/root/builder-a-policy.toml",
    )
    builder_b_snapshot = start_daemon(
        builder_b,
        "nod-builder-b",
        "/root/builder-b-node.toml",
        "/run/nod-builder-b.sock",
        "/var/lib/nod-builder-b",
        "/root/builder-b-policy.toml",
    )
    builder_a_ticket = iroh_ticket(builder_a_snapshot)
    builder_b_ticket = iroh_ticket(builder_b_snapshot)

    write_file(
        target_a,
        "/root/target-a-node.toml",
        target_config(
            "target-a",
            "target-a-node.key",
            target_a_ip,
            4103,
            control_id,
            [builder_a_id, builder_b_id],
            pull=False,
        ),
    )
    write_file(
        target_b,
        "/root/target-b-node.toml",
        target_config(
            "target-b",
            "target-b-node.key",
            target_b_ip,
            4104,
            control_id,
            [builder_a_id, builder_b_id],
            pull=True,
        ),
    )
    write_file(target_a, "/root/target-a-policy.toml", target_policy(control_id))
    write_file(target_b, "/root/target-b-policy.toml", target_policy(control_id))
    target_a.succeed("mkdir -p /nix/var/nix/profiles /run/nod-test")
    target_b.succeed("mkdir -p /nix/var/nix/profiles /run/nod-test")

    target_a_snapshot = start_daemon(
        target_a,
        "nod-target-a",
        "/root/target-a-node.toml",
        "/run/nod-target-a.sock",
        "/var/lib/nod-target-a",
        "/root/target-a-policy.toml",
    )
    target_b_snapshot = start_daemon(
        target_b,
        "nod-target-b",
        "/root/target-b-node.toml",
        "/run/nod-target-b.sock",
        "/var/lib/nod-target-b",
        "/root/target-b-policy.toml",
    )
    target_a_ticket = iroh_ticket(target_a_snapshot)
    target_b_ticket = iroh_ticket(target_b_snapshot)

    # Prepare the controller's local git remote/repository and flake.
    control.succeed("mkdir -p /srv/nod /root/remote.git /var/lib/nod-control")
    control.succeed("git init --bare /root/remote.git")
    control.succeed("git -C /root/remote.git symbolic-ref HEAD refs/heads/main")
    control.succeed("cd /srv/nod && git init -b main")
    control.succeed("cd /srv/nod && git remote add origin file:///root/remote.git")
    write_file(control, "/srv/nod/closure.sh", closure_script)
    control.succeed(f"cp {busybox_bin} /srv/nod/busybox && chmod +x /srv/nod/busybox")
    control.succeed(
        "mkdir -p /srv/nod/bin && for app in "
        "sh mkdir ln cat date sleep chmod head od tr; do "
        "ln -sfn ../busybox /srv/nod/bin/$app; done"
    )
    push_repo(control, "v1")

    control_toml = control_config(
        "control",
        "control-node.key",
        control_ip,
        4100,
        control_id,
        [
            ("builder-a", builder_a_id, builder_a_ticket),
            ("builder-b", builder_b_id, builder_b_ticket),
            ("target-a", target_a_id, target_a_ticket),
            ("target-b", target_b_id, target_b_ticket),
        ],
        distributed="required",
        pool="tag:builder",
        verification="trusted-builder",
    )
    write_file(control, "/root/control-node.toml", control_toml)

    control_snapshot = start_daemon(
        control,
        "nod-control",
        "/root/control-node.toml",
        "/run/nod-control.sock",
        "/var/lib/nod-control",
    )
    assert iroh_ticket(control_snapshot) == control_ticket

    def wait_for_activations(target_a_expected, target_b_expected, timeout=300):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if (
                activation_count(target_a) >= target_a_expected
                and activation_count(target_b) >= target_b_expected
            ):
                return
            time.sleep(1.0)
        details = []
        for cmd in [
            f"{nod} --json daemon status --socket /run/nod-control.sock --flake {flake_meta}",
            "journalctl -u nod-control --no-pager | tail -80",
            "systemctl is-active nod-target-a nod-target-b nod-builder-a nod-builder-b || true",
            "tail -80 /var/lib/nod-control/shared/events.jsonl 2>/dev/null || true",
            "cat /var/lib/nod-control/shared/state.json 2>/dev/null || true",
            "ls -la /var/lib/nod-control/shared /var/lib/nod-control/shared/build-campaigns 2>/dev/null || true",
        ]:
            status, out = control.execute(cmd)
            details.append(f"CMD {cmd!r} status={status}\n{out}")
        for machine, label in [(target_a, "target-a"), (target_b, "target-b"), (builder_a, "builder-a"), (builder_b, "builder-b")]:
            for cmd in [
                f"journalctl -u nod-{label} --no-pager | tail -60",
                f"systemctl is-active nod-{label} || true",
            ]:
                status, out = machine.execute(cmd)
                details.append(f"CMD {label} {cmd!r} status={status}\n{out}")
        raise AssertionError(
            f"timed out waiting for activations a={activation_count(target_a)} b={activation_count(target_b)} "
            f"expected {target_a_expected}/{target_b_expected}\n" + "\n".join(details)
        )

    def completion_states(control):
        return [state for state in campaign_files(control) if state.get("phase") == "completed"]

    # 1. Real distributed multi-builder DAG fan-out + G2/G3 distribution/rollout.
    wait_for_activations(1, 1, timeout=360)
    time.sleep(1)
    states = completion_states(control)
    assert states, "expected at least one completed distributed build campaign"
    latest = max(states, key=lambda state: state.get("updated_at") or "")
    assert latest["verification"] == "trusted-builder", latest
    lease_builders = {lease["builder_node_id"] for lease in latest["leases"]}
    assert builder_a_id in lease_builders and builder_b_id in lease_builders, (
        f"expected both builders to execute steps, got {lease_builders}"
    )
    provenance_builders = {
        output["provenance"]["builder_node_id"]
        for step in latest["steps"].values()
        for output in step.get("outputs", [])
    }
    assert builder_a_id in provenance_builders and builder_b_id in provenance_builders, (
        f"expected both builders to execute steps, got {provenance_builders}"
    )
    for target, expected_id in [(target_a, target_a_id), (target_b, target_b_id)]:
        rows = activation_rows(target)
        assert rows, f"no activation on {target.name if hasattr(target, 'name') else 'target'}"
        closure = rows[0][0]
        assert closure.startswith("/nix/store/"), rows
        builders = target.succeed(f"cat {closure}/builders 2>/dev/null || cat {closure}/../builders 2>/dev/null || true")
    # Both targets activated the new closure with both leaf outputs present.
    for target in [target_a, target_b]:
        rows = activation_rows(target)
        assert rows and rows[0][1] == "switch", rows
    rows_a = activation_rows(target_a)
    rows_b = activation_rows(target_b)
    target_a.succeed(f"test -x {rows_a[0][0]}/bin/switch-to-configuration")
    target_b.succeed(f"test -x {rows_b[0][0]}/bin/switch-to-configuration")
    target_a.succeed(f"grep -q 'leaf-a-v1' {rows_a[0][0]}/builders")
    target_a.succeed(f"grep -q 'leaf-b-v1' {rows_a[0][0]}/builders")
    # Pull-permit target executed a signed permit end-to-end.
    _, pull_status = run_json(
        target_b,
        f"{nod} --json sync --flake {flake_meta} --node-config /root/target-b-node.toml pull-status",
        timeout=60,
    )
    assert pull_status["data"]["latest_result"]["status"] == "succeeded", pull_status

    # 2. Offline builder failover: stop builder-b, publish a new revision; the
    #    campaign retries on builder-a and still distributes/rolls out.
    stop_daemon(builder_b, "nod-builder-b")
    push_repo(control, "v2")
    wait_for_activations(2, 2, timeout=420)
    states = completion_states(control)
    latest_v2 = max(states, key=lambda state: state.get("updated_at") or "")
    v2_builders = {lease["builder_node_id"] for lease in latest_v2["leases"]}
    assert builder_a_id in v2_builders, v2_builders
    rows_a = activation_rows(target_a)
    assert "leaf-a-v2" in target_a.succeed(f"cat {rows_a[-1][0]}/builders")
    assert "leaf-b-v2" in target_a.succeed(f"cat {rows_a[-1][0]}/builders")

    # 3. Coordinator restart/resume: publish a slow revision, stop the
    #    controller while a lease is active, restart and verify resume completes.
    push_repo(control, "v3-resume", sleep_secs=8)
    deadline = time.time() + 180
    active = False

    def builder_a_slow_step_accepted():
        for state in campaign_files(control):
            if state.get("phase") == "completed":
                continue
            leases = {
                lease.get("lease_id"): lease
                for lease in state.get("leases", [])
            }
            steps = state.get("steps", {})
            for step_id, step in steps.items():
                active_lease = step.get("active_lease") or {}
                lease = leases.get(active_lease.get("lease_id")) or {}
                if (
                    active_lease.get("builder_node_id") != builder_a_id
                    or step.get("status") not in ("leased", "running")
                    or lease.get("builder_node_id") != builder_a_id
                    # The coordinator persists the lease before send_lease()
                    # returns, so a merely persisted `leased` step may still
                    # be in flight and never reach builder-a. SIGKILL at that
                    # point leaves an orphaned lease that only expires after
                    # TTL + skew, permanently disqualifying builder-a for the
                    # step. Require the builder acknowledgement persisted in
                    # the lease ledger before killing the coordinator.
                    or lease.get("status") != "accepted"
                ):
                    continue
                # Only the slow target derivation sleeps; wait for both leaf
                # dependencies to finish so the accepted lease is for that
                # slow step (and its inputs are ready), not an early leaf.
                if all(
                    other.get("status")
                    in ("done", "verified", "consumed", "skipped_cached")
                    for other_id, other in steps.items()
                    if other_id != step_id
                ):
                    return True
        return False

    while time.time() < deadline:
        if builder_a_slow_step_accepted():
            active = True
            break
        time.sleep(0.2)
    assert active, "expected an active distributed campaign before restart"
    # Simulate an abrupt coordinator crash (SIGKILL, no graceful drain wait).
    control.execute("systemctl kill --signal=KILL nod-control 2>/dev/null || true")
    time.sleep(2.0)
    control.execute("rm -f /run/nod-control.sock")
    start_daemon(
        control,
        "nod-control",
        "/root/control-node.toml",
        "/run/nod-control.sock",
        "/var/lib/nod-control",
    )
    wait_for_activations(3, 3, timeout=420)
    states = completion_states(control)
    resumed = [state for state in states if state.get("resume", {}).get("resume_count", 0) >= 1]
    assert resumed, "expected a resumed campaign after controller restart"
    rows_b = activation_rows(target_b)
    assert "leaf-a-v3-resume" in target_b.succeed(f"cat {rows_b[-1][0]}/builders")
    # Resumed campaign result was still distributed to the capability target.
    rows_a = activation_rows(target_a)
    assert len(rows_a) >= 3, rows_a
    stop_daemon(control, "nod-control")

    # 3b. RebuildVerify mismatch: a non-deterministic derivation is rebuilt
    # independently on the second builder and rejected before activation.
    before_bad_a = activation_count(target_a)
    # RebuildVerify needs an independent second builder, so bring builder-b
    # back online after the offline-failover phase.
    builder_b_snapshot = start_daemon(
        builder_b,
        "nod-builder-b",
        "/root/builder-b-node.toml",
        "/run/nod-builder-b.sock",
        "/var/lib/nod-builder-b",
        "/root/builder-b-policy.toml",
    )
    assert iroh_ticket(builder_b_snapshot) == builder_b_ticket
    push_repo(control, "bad")
    control.succeed("mkdir -p /var/lib/nod-control-bad")
    bad_config = control_config(
        "control-bad",
        "control-node.key",
        control_ip,
        4100,
        control_id,
        [
            ("builder-a", builder_a_id, builder_a_ticket),
            ("builder-b", builder_b_id, builder_b_ticket),
            ("target-a", target_a_id, target_a_ticket),
            ("target-b", target_b_id, target_b_ticket),
        ],
        distributed="required",
        pool="tag:builder",
        verification="rebuild-verify",
    )
    write_file(control, "/root/control-bad-node.toml", bad_config)
    start_daemon(
        control,
        "nod-control-bad",
        "/root/control-bad-node.toml",
        "/run/nod-control-bad.sock",
        "/var/lib/nod-control-bad",
    )
    deadline = time.time() + 240
    bad_failure = None
    while time.time() < deadline:
        for state in campaign_files(control, "/var/lib/nod-control-bad"):
            if state.get("phase") == "failed":
                bad_failure = state.get("failure")
        if bad_failure:
            break
        time.sleep(1.0)
    assert bad_failure, "expected rebuild-verify mismatch campaign failure"
    assert bad_failure["code"] == "build.verification_failed", bad_failure
    assert activation_count(target_a) == before_bad_a
    stop_daemon(control, "nod-control-bad")

    # 4. Deterministic auto fallback preview (no build/activation) and typed
    #    required failure when no distributed candidate is eligible.
    auto_config = control_config(
        "control-auto",
        "control-node.key",
        control_ip,
        4100,
        control_id,
        [
            ("builder-a", builder_a_id, builder_a_ticket),
            ("builder-b", builder_b_id, builder_b_ticket),
            ("target-a", target_a_id, target_a_ticket),
            ("target-b", target_b_id, target_b_ticket),
        ],
        distributed="auto",
        pool="tag:not-a-builder-tag",
        verification="trusted-builder",
    )
    write_file(control, "/root/control-auto.toml", auto_config)
    _, planned = run_json(
        control,
        f"NOD_NODE_CONFIG=/root/control-auto.toml NOD_STATE_DIR=/var/lib/nod-control-auto "
        f"{nod} --json plan --tag target --flake /srv/nod",
        timeout=240,
    )
    gitops = planned["data"]["gitops_plan"]
    distributed = gitops["distributed_build"]
    assert distributed["mode"] == "auto", distributed
    assert distributed["targets"], distributed
    assert all(target["status"] == "fallback" for target in distributed["targets"]), distributed
    required_config = control_config(
        "control-required",
        "control-node.key",
        control_ip,
        4100,
        control_id,
        [
            ("builder-a", builder_a_id, builder_a_ticket),
            ("builder-b", builder_b_id, builder_b_ticket),
            ("target-a", target_a_id, target_a_ticket),
            ("target-b", target_b_id, target_b_ticket),
        ],
        distributed="required",
        pool="tag:not-a-builder-tag",
        verification="trusted-builder",
    )
    write_file(control, "/root/control-required.toml", required_config)
    status, failed = run_json(
        control,
        f"NOD_NODE_CONFIG=/root/control-required.toml NOD_STATE_DIR=/var/lib/nod-control-required "
        f"{nod} --json plan --tag target --flake /srv/nod",
        timeout=240,
        expect_ok=False,
    )
    assert status != 0 and failed["ok"] is False, failed

    # 5. Policy denial: a CLI sync policy denying sync_apply refuses before any
    #    build/transfer/activation on the current revision.
    before_a = activation_count(target_a)
    before_b = activation_count(target_b)
    deny_policy = """
    version = 1
    default = "deny"

    [[rules]]
    id = "read-only"
    actors = ["user:root"]
    capabilities = ["fleet_plan", "fleet_status"]
    effect = "allow"
    """
    write_file(control, "/root/deny-policy.toml", deny_policy)
    status, denied = run_json(
        control,
        f"NOD_NODE_CONFIG=/root/control-node.toml NOD_STATE_DIR=/var/lib/nod-control-deny "
        f"{nod} --json --policy /root/deny-policy.toml sync --once --flake /srv/nod",
        timeout=240,
        expect_ok=False,
    )
    assert status != 0, denied
    time.sleep(2)
    assert activation_count(target_a) == before_a
    assert activation_count(target_b) == before_b

    for machine, unit in [
        (control, "nod-control"),
        (builder_a, "nod-builder-a"),
        (builder_b, "nod-builder-b"),
        (target_a, "nod-target-a"),
        (target_b, "nod-target-b"),
    ]:
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
  '';
}
