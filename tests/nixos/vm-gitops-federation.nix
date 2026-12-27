# Real five-VM federated shared-builder verification.
#
# Real: two independent GitOps controller daemons (distinct identities, state
# roots, endpoints and deployment scopes) share one explicit distributed
# builder node. The builder grants each coordinator a quota limited to one
# slot (`coordinator_quotas`) while keeping two global slots, so both
# coordinators build concurrently without double booking and retries/denials
# are recorded in builder metrics/audit. Targets are capability-push targets
# over direct-only Iroh. Offline/deterministic: no public relays, no SSH.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  busybox = pkgs.pkgsStatic.busybox;
  busyboxBin = "${busybox}/bin/busybox";
  coreutilsPath = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-gitops-federation-minimal-flake";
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
    cat "$LEAF_A" "$LEAF_B" > "$out/builders"
    cat > "$out/bin/switch-to-configuration" <<'SH'
    #!/bin/sh
    set -euo pipefail
    closure="''${0%/bin/switch-to-configuration}"
    ${coreutilsPath}/mkdir -p /run/nod-test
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
      nod pkgs.nix pkgs.git pkgs.util-linux pkgs.coreutils pkgs.bash pkgs.gawk
      pkgs.gnugrep pkgs.gnused pkgs.iproute2 pkgs.openssl pkgs.findutils
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-gitops-federation";

  nodes.control_a = mkNode "control-a";
  nodes.control_b = mkNode "control-b";
  nodes.builder = mkNode "builder";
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
        assert lines, "expected JSON output"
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
        assert len(node_id) == 64, node_id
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

    def builder_config(builder_ip, port, control1_id, control1_ticket, control2_id, control2_ticket, targets):
        trusted = [control1_id, control2_id] + targets
        trusted_toml = ", ".join(f'"{item}"' for item in trusted)
        target_peer_blocks = "\n".join(
            f'[peers.target-{index}]\nnode_id = "{target_id}"\nstore_serve = true\n'
            for index, target_id in enumerate(targets)
        )
        return f"""
    [identity]
    key_path = "/root/builder-node.key"
    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control1_id}", "{control2_id}"]
    [state]
    root = "/var/lib/nod-builder"
    [capabilities]
    enabled = ["transport.iroh", "build.execute", "exec.build", "store.pull", "store.serve"]
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{builder_ip}"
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
    slots = 2
    lease_ttl_secs = 120
    lease_renew_interval_secs = 30
    step_timeout_secs = 300
    min_free_bytes = 0
    platforms = ["x86_64-linux"]
    [build.coordinator_quotas]
    "node:{control1_id}" = 1
    "node:{control2_id}" = 1
    [peers.control1]
    node_id = "{control1_id}"
    endpoint = "{control1_ticket}"
    expected_capabilities = ["desired.gitops", "store.serve", "store.pull"]
    store_serve = true
    [peers.control2]
    node_id = "{control2_id}"
    endpoint = "{control2_ticket}"
    expected_capabilities = ["desired.gitops", "store.serve", "store.pull"]
    store_serve = true

    {target_peer_blocks}
    """

    def target_config(name, key, ip, port, control_ids, builder_id, trusted):
        trusted_all = [builder_id] + control_ids + trusted
        trusted_unique = sorted(set(trusted_all))
        trusted_toml = ", ".join(f'"{item}"' for item in trusted_unique)
        anchors = ", ".join(f'"{item}"' for item in control_ids)
        return f"""
    [identity]
    key_path = "/root/{name}-node.key"
    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = [{anchors}]
    [state]
    root = "/var/lib/nod-{name}"
    [capabilities]
    enabled = ["transport.iroh", "store.pull", "exec.activate", "exec.rollback", "exec.health", "exec.probe", "exec.status"]
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = {port}
    [store.trust]
    trusted_nodes = [{trusted_toml}]
    require_nix_signatures = false
    [store.staging]
    min_free_bytes = 0
    """

    def target_policy(control_ids):
        actors = ", ".join(['"user:root"'] + [f'"node:{item}"' for item in control_ids])
        return f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "target"
    actors = [{actors}]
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

    def controller_config(name, key, ip, port, target_name, builder_id, builder_ticket, target_id, target_ticket, other_ids):
        nod_repo = "nod1" if name == "control1" else "nod2"
        trusted = sorted(set([builder_id, target_id] + other_ids))
        trusted_toml = ", ".join(f'"{item}"' for item in trusted)
        anchors = sorted(set([builder_id, target_id] + other_ids))
        return f"""
    [identity]
    key_path = "/root/{name}-node.key"
    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = [{", ".join(f'"{item}"' for item in anchors)}]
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
    min_free_bytes = 0
    platforms = ["x86_64-linux"]
    [gitops]
    remote = "origin"
    branch = "main"
    flake_path = "/srv/{nod_repo}"
    interval_secs = 15
    gate_interval_secs = 15
    targets = ["{target_name}"]
    strategy = "all"
    concurrency = 1
    auto_rollback = false
    [gitops.build]
    pool = ["tag:builder"]
    allow_self_build = false
    allow_local_fallback = false
    max_parallel = 2
    distributed = "required"
    verification = "trusted-builder"
    [peers.builder]
    node_id = "{builder_id}"
    endpoint = "{builder_ticket}"
    expected_capabilities = ["build.execute", "exec.build", "store.serve", "store.pull"]
    store_serve = true
    [peers.{target_name}]
    node_id = "{target_id}"
    endpoint = "{target_ticket}"
    expected_capabilities = ["store.pull", "exec.activate", "exec.rollback", "exec.health", "exec.probe", "exec.status"]
    store_serve = true
    """

    def flake_text(control1_id, control1_ticket, control2_id, control2_ticket, builder_id, builder_ticket, target_a_id, target_a_ticket, target_b_id, target_b_ticket):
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
        controller_meta = lambda flake_path, target_name: (
            '              capabilities.enabled = [ "desired.gitops" "transport.iroh" "store.serve" "store.pull" ];\n'
            '              artifacts.enabled = true;\n'
            '              artifacts.maxBlobBytes = 16384;\n'
            f'              artifacts.trustedNodes = [ "{builder_id}" "{control1_id}" "{control2_id}" "{target_a_id}" "{target_b_id}" ];\n'
            f'              store.trust.trustedNodes = [ "{builder_id}" "{control1_id}" "{control2_id}" "{target_a_id}" "{target_b_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
            '              store.serve.enabled = true;\n'
            f'              gitops = {{ targets = [ "{target_name}" ]; flake_path = "{flake_path}"; }};\n'
        )
        builder_meta = (
            '              capabilities.enabled = [ "build.execute" "exec.build" "store.pull" "store.serve" "transport.iroh" ];\n'
            '              artifacts.enabled = true;\n'
            '              artifacts.maxBlobBytes = 16384;\n'
            f'              artifacts.trustedNodes = [ "{control1_id}" "{control2_id}" "{target_a_id}" "{target_b_id}" ];\n'
            f'              store.trust.trustedNodes = [ "{control1_id}" "{control2_id}" "{target_a_id}" "{target_b_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
            '              store.serve.enabled = true;\n'
            '              build = { adapters = [ "nix" ]; slots = 2; platforms = [ "x86_64-linux" ]; };\n'
        )
        target_meta = (
            '              capabilities.enabled = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" "transport.iroh" ];\n'
            f'              store.trust.trustedNodes = [ "{builder_id}" "{control1_id}" "{control2_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
        )
        blocks = [
            host_block("control-a", control1_id, control1_ticket, '"controller"',
                       '"desired.gitops" "store.serve" "store.pull"',
                       'mkLeaf "nod-fed-control-a" "control-a"',
                       controller_meta("/srv/nod1", "target-a"), daemon_enable=True),
            host_block("control-b", control2_id, control2_ticket, '"controller"',
                       '"desired.gitops" "store.serve" "store.pull"',
                       'mkLeaf "nod-fed-control-b" "control-b"',
                       controller_meta("/srv/nod2", "target-b"), daemon_enable=True),
            host_block("builder", builder_id, builder_ticket, '"builder"',
                       '"build.execute" "exec.build" "store.serve" "store.pull"',
                       'mkTarget "builder-host"', builder_meta),
            host_block("target-a", target_a_id, target_a_ticket, '"target"',
                       '"store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status"',
                       'mkTarget "target-a"', target_meta),
            host_block("target-b", target_b_id, target_b_ticket, '"target"',
                       '"store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status"',
                       'mkTarget "target-b"', target_meta),
        ]
        return (
            "{\n"
            '  description = "nod vm gitops federation";\n'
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
            "    mkTarget = target: let\n"
            '      leafA = mkLeaf "nod-fed-leaf-a" "leaf-a-''${target}";\n'
            '      leafB = mkLeaf "nod-fed-leaf-b" "leaf-b-''${target}";\n'
            "    in derivation {\n"
            '      name = "nod-fed-''${target}";\n'
            '      system = "x86_64-linux";\n'
            "      builder = ./busybox;\n"
            '      PATH = "''${self}/bin";\n'
            '      LEAF_A = "''${leafA}";\n'
            '      LEAF_B = "''${leafB}";\n'
            '      args = [ "sh" "-e" "-c" (builtins.readFile ./closure.sh) ];\n'
            "    };\n"
            "  in {\n"
            "    nixosConfigurations = {\n"
            + "".join(blocks)
            + "    };\n"
            "  };\n"
            "}\n"
        )

    def activation_rows(machine):
        status, out = machine.execute(
            "cat /run/nod-test/activations.log 2>/dev/null || true"
        )
        assert status == 0, out
        return [
            line.split()
            for line in out.strip().splitlines()
            if len(line.split()) == 2
        ]

    def wait_for_activation(machine, expected=1, timeout=300):
        deadline = time.time() + timeout
        while time.time() < deadline:
            rows = activation_rows(machine)
            if len(rows) >= expected:
                return rows
            time.sleep(1.0)
        raise AssertionError(f"timed out waiting for {expected} activation(s)")

    start_all()
    for machine in [control_a, control_b, builder, target_a, target_b]:
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    control_a_ip = global_ip(control_a)
    control_b_ip = global_ip(control_b)
    builder_ip = global_ip(builder)
    target_a_ip = global_ip(target_a)
    target_b_ip = global_ip(target_b)
    assert all([control_a_ip, control_b_ip, builder_ip, target_a_ip, target_b_ip])

    for machine, name in [
        (control_a, "control1"),
        (control_b, "control2"),
        (builder, "builder"),
        (target_a, "target-a"),
        (target_b, "target-b"),
    ]:
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    control1_id = node_id_for_key(control_a, "/root/control1-node.key")
    control2_id = node_id_for_key(control_b, "/root/control2-node.key")
    builder_id = node_id_for_key(builder, "/root/builder-node.key")
    target_a_id = node_id_for_key(target_a, "/root/target-a-node.key")
    target_b_id = node_id_for_key(target_b, "/root/target-b-node.key")

    # Discover fixed-port controller tickets once.
    tickets = {}
    for machine, name, ip, key in [
        (control_a, "control1", control_a_ip, "control1"),
        (control_b, "control2", control_b_ip, "control2"),
    ]:
        temp_config = f"""
    [identity]
    key_path = "/root/{key}-node.key"
    [trust]
    tenant = "vm"
    trust_domain = "default"
    [state]
    root = "/var/lib/nod-{name}-temp"
    [capabilities]
    enabled = ["transport.iroh"]
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = 4200
    """
        write_file(machine, f"/root/{name}-temp.toml", temp_config)
        snapshot = start_daemon(
            machine,
            f"nod-{name}-temp",
            f"/root/{name}-temp.toml",
            f"/run/nod-{name}-temp.sock",
            f"/var/lib/nod-{name}-temp",
        )
        tickets[name] = iroh_ticket(snapshot)
        stop_daemon(machine, f"nod-{name}-temp")
        machine.succeed(f"rm -rf /var/lib/nod-{name}-temp /root/{name}-temp.toml /run/nod-{name}-temp.sock")

    write_file(
        builder,
        "/root/builder-node.toml",
        builder_config(
            builder_ip, 4202, control1_id, tickets["control1"], control2_id,
            tickets["control2"], [target_a_id, target_b_id],
        ),
    )
    builder.succeed("mkdir -p /run/nod-test")
    builder_snapshot = start_daemon(
        builder,
        "nod-builder",
        "/root/builder-node.toml",
        "/run/nod-builder.sock",
        "/var/lib/nod-builder",
    )
    builder_ticket = iroh_ticket(builder_snapshot)

    write_file(
        target_a,
        "/root/target-a-node.toml",
        target_config(
            "target-a",
            "target-a-node.key",
            target_a_ip,
            4203,
            [control1_id, control2_id],
            builder_id,
            [target_b_id],
        ),
    )
    write_file(
        target_b,
        "/root/target-b-node.toml",
        target_config(
            "target-b",
            "target-b-node.key",
            target_b_ip,
            4204,
            [control1_id, control2_id],
            builder_id,
            [target_a_id],
        ),
    )
    write_file(target_a, "/root/target-a-policy.toml", target_policy([control1_id, control2_id]))
    write_file(target_b, "/root/target-b-policy.toml", target_policy([control1_id, control2_id]))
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

    flake_source = flake_text(
        control1_id, tickets["control1"], control2_id, tickets["control2"],
        builder_id, builder_ticket, target_a_id, target_a_ticket, target_b_id, target_b_ticket,
    )
    for machine, name, flake_path in [
        (control_a, "control-a", "/srv/nod1"),
        (control_b, "control-b", "/srv/nod2"),
    ]:
        machine.succeed(f"mkdir -p {flake_path} /root/remote.git")
        machine.succeed("git init --bare /root/remote.git")
        machine.succeed("git -C /root/remote.git symbolic-ref HEAD refs/heads/main")
        machine.succeed(f"cd {flake_path} && git init -b main")
        machine.succeed(f"cd {flake_path} && git remote add origin file:///root/remote.git")
        write_file(machine, f"{flake_path}/closure.sh", closure_script)
        write_file(machine, f"{flake_path}/flake.nix", flake_source)
        machine.succeed(
            f"cp {busybox_bin} {flake_path}/busybox && chmod +x {flake_path}/busybox"
        )
        machine.succeed(
            f"mkdir -p {flake_path}/bin && for app in "
            "sh mkdir ln cat date sleep chmod head od tr; do "
            f"ln -sfn ../busybox {flake_path}/bin/$app; done"
        )
        machine.succeed(
            f"cd {flake_path} && git add -A && "
            "git -c user.email=nod@vm -c user.name=nod commit -m initial && "
            "git push -u origin main"
        )

    write_file(
        control_a,
        "/root/control1-node.toml",
        controller_config(
            "control1",
            "control1-node.key",
            control_a_ip,
            4200,
            "target-a",
            builder_id,
            builder_ticket,
            target_a_id,
            target_a_ticket,
            [control2_id],
        ),
    )
    write_file(
        control_b,
        "/root/control2-node.toml",
        controller_config(
            "control2",
            "control2-node.key",
            control_b_ip,
            4200,
            "target-b",
            builder_id,
            builder_ticket,
            target_b_id,
            target_b_ticket,
            [control1_id],
        ),
    )
    start_daemon(
        control_a,
        "nod-control1",
        "/root/control1-node.toml",
        "/run/nod-control1.sock",
        "/var/lib/nod-control1",
    )
    start_daemon(
        control_b,
        "nod-control2",
        "/root/control2-node.toml",
        "/run/nod-control2.sock",
        "/var/lib/nod-control2",
    )

    rows_a = wait_for_activation(target_a, 1, timeout=360)
    rows_b = wait_for_activation(target_b, 1, timeout=360)
    assert rows_a[0][1] == "switch", rows_a
    assert rows_b[0][1] == "switch", rows_b
    target_a.succeed(f"grep -q 'leaf-a-target-a' {rows_a[0][0]}/builders")
    target_b.succeed(f"grep -q 'leaf-b-target-b' {rows_b[0][0]}/builders")

    # Both independent campaigns were scheduled on the same shared builder
    # node and completed under their explicit quota grants.
    def campaign_states(machine, state_root):
        status, out = machine.execute(
            f"for f in {state_root}/shared/build-campaigns/*.json; do [ -f \"$f\" ] && echo \"$f\"; done; true"
        )
        assert status == 0, out
        states = []
        for path in [line.strip() for line in out.splitlines() if line.strip()]:
            try:
                states.append(json.loads(machine.succeed(f"cat {path}")))
            except Exception:
                pass
        return states

    states1 = [state for state in campaign_states(control_a, "/var/lib/nod-control1") if state.get("phase") == "completed"]
    states2 = [state for state in campaign_states(control_b, "/var/lib/nod-control2") if state.get("phase") == "completed"]
    assert states1 and states2, (states1, states2)
    for states in [states1, states2]:
        latest = max(states, key=lambda state: state.get("plan_hash") or "")
        lease_builders = {lease["builder_node_id"] for lease in latest["leases"]}
        assert builder_id in lease_builders, lease_builders

    # Builder admission refusal metrics and quota/audit evidence show the
    # shared quota was enforced locally without overcommitting slots.
    _, builder_status = run_json(
        builder,
        f"{nod} --json daemon status --socket /run/nod-builder.sock --flake {flake_meta}",
        timeout=60,
    )
    metrics = builder_status["data"]["snapshot"]["metrics"]
    assert metrics["build_leases_rejected"] >= 1, metrics
    assert metrics["build_steps_completed"] >= 6, metrics
    status, out = builder.execute("cat /var/lib/nod-builder/private/build/state.json")
    assert status == 0, out
    state = json.loads(out)
    coordinator_ids = {
        entry["lease"]["coordinator_node_id"]
        for entry in state["leases"]
    }
    assert control1_id in coordinator_ids and control2_id in coordinator_ids, coordinator_ids
    active_slots = sum(
        1
        for entry in state["leases"]
        if entry["status"] in ("queued", "running")
        for step in entry["lease"]["steps"]
    )
    assert active_slots <= 2, active_slots

    for machine, unit in [
        (control_a, "nod-control1"),
        (control_b, "nod-control2"),
        (builder, "nod-builder"),
        (target_a, "nod-target-a"),
        (target_b, "nod-target-b"),
    ]:
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
  '';
}
