# Real five-VM GitOps build fan-out, fallback and distribution verification.
#
# Real: a controller CLI node, two runtime-only builder daemons and two runtime
# targets over direct-only Iroh. The controller plans over a pool of builder
# candidates, pins the flake source snapshot, provisions the pinned source to
# builders through the artifact plane, fans out batched `exec.build` calls with
# bounded parallelism, retries a failed builder on the next candidate, pulls
# built closures directly from the trusted builder artifact on targets and
# refuses distribution when no trust path exists. Offline/deterministic: no
# public relays, no SSH, no substituters; local VM network only.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsPath = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-gitops-minimal-flake";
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
    read -r host < /proc/sys/kernel/hostname
    printf '%s\n' "$host" > "$out/builder"
    printf '%s\n' "$TARGET" > "$out/target"
    cat > "$out/bin/switch-to-configuration" <<'SH'
    #!/bin/sh
    set -euo pipefail
    closure="''${0%/bin/switch-to-configuration}"
    read -r target < "$closure/target" || true
    read -r builder < "$closure/builder" || true
    mkdir -p /run/nod-test
    printf '%s %s %s %s\n' "$target" "$builder" "$1" "$closure" >> /run/nod-test/activations.log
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
  name = "nod-vm-gitops-build";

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
        snapshot = wait_for_daemon(machine, socket, f"{unit} daemon running")
        return snapshot

    def flake_text(targets, trusted_nodes, untrusted=False):
        def host_block(name, node_id, ticket, tags, expected, build_attr, node_meta):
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
                f'            daemon = {{ enable = false; }};\n'
                f'            node = {{\n'
                f'{node_meta}'
                f'            }};\n'
                f'          }};\n'
                f'          system.build.toplevel = {build_attr};\n'
                f'        }};\n'
                f'      }};\n'
            )

        builder_meta = lambda control_id: (
            '              capabilities.enabled = [ "exec.build" "store.pull" "store.serve" "transport.iroh" ];\n'
            f'              artifacts.enabled = true;\n'
            f'              artifacts.trustedNodes = [ "{control_id}" ];\n'
            f'              store.trust.trustedNodes = [ "{control_id}" ];\n'
            '              store.trust.requireNixSignatures = false;\n'
            '              store.serve.enabled = true;\n'
        )
        target_meta = (
            '              capabilities.enabled = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" "transport.iroh" ];\n'
            '              artifacts.enabled = true;\n'
            + (
                '              artifacts.trustedNodes = [ ];\n'
                '              store.trust.trustedNodes = [ ];\n'
                if untrusted
                else '              artifacts.trustedNodes = [ '
                + " ".join(f'"{item}"' for item in trusted_nodes)
                + ' ];\n'
                + '              store.trust.trustedNodes = [ '
                + " ".join(f'"{item}"' for item in trusted_nodes)
                + ' ];\n'
            )
            + '              store.trust.requireNixSignatures = false;\n'
        )
        blocks = []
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
                    '"exec.build" "store.serve" "store.pull"',
                    'derivation { name = "nod-builder-dummy"; system = "x86_64-linux"; builder = "'
                    + bash_bin
                    + '"; args = [ "-c" "mkdir -p $out" ]; }',
                    builder_meta(control_id),
                )
            )
        for target_name in targets:
            ticket = target_a_ticket if target_name == "target-a" else target_b_ticket
            node_id = target_a_id if target_name == "target-a" else target_b_id
            blocks.append(
                host_block(
                    target_name,
                    node_id,
                    ticket,
                    '"target"',
                    '"store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status"',
                    f'mkTarget "{target_name}"',
                    target_meta,
                )
            )
        return (
            "{\n"
            '  description = "nod vm gitops build";\n'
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
            + "".join(blocks)
            + "    };\n"
            "  };\n"
            "}\n"
        )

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

    def builder_config(name, key, ip, trusted):
        trusted_toml = ", ".join(f'"{item}"' for item in trusted)
        return f"""
    [identity]
    key_path = "/root/{key}"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control_id}"]

    [state]
    root = "/var/lib/nod-{name}"

    [capabilities]
    enabled = ["transport.iroh", "exec.build", "store.pull", "store.serve"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [artifacts]
    enabled = true
    trusted_nodes = [{trusted_toml}]


    [store.trust]
    trusted_nodes = [{trusted_toml}]
    require_nix_signatures = false
    [store.serve]
    enabled = true
    """

    def target_config(name, key, ip, trusted):
        trusted_toml = ", ".join(f'"{item}"' for item in trusted)
        return f"""
    [identity]
    key_path = "/root/{key}"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control_id}"]

    [state]
    root = "/var/lib/nod-{name}"

    [capabilities]
    enabled = [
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
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [artifacts]
    enabled = true
    trusted_nodes = [{trusted_toml}]

    [store.trust]
    trusted_nodes = [{trusted_toml}]
    require_nix_signatures = false
    """

    control_config = f"""
    [identity]
    key_path = "/root/control-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-control"

    [capabilities]
    enabled = ["desired.gitops", "transport.iroh", "store.serve", "store.pull"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{control_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [artifacts]
    enabled = true
    trusted_nodes = [
      "{builder_a_id}",
      "{builder_b_id}",
      "{target_a_id}",
      "{target_b_id}",
    ]


    [store.trust]
    trusted_nodes = [
      "{builder_a_id}",
      "{builder_b_id}",
      "{target_a_id}",
      "{target_b_id}",
    ]
    require_nix_signatures = false

    [store.serve]
    enabled = true

    [gitops]
    all = true

    [gitops.build]
    pool = ["tag:builder"]
    allow_self_build = false
    allow_local_fallback = false
    max_parallel = 2
    """
    write_file(control, "/root/control-node.toml", control_config)
    write_file(
        builder_a,
        "/root/builder-a-node.toml",
        builder_config(
            "builder-a",
            "builder-a-node.key",
            builder_a_ip,
            [control_id, target_a_id, target_b_id],
        ),
    )
    write_file(
        builder_b,
        "/root/builder-b-node.toml",
        builder_config(
            "builder-b",
            "builder-b-node.key",
            builder_b_ip,
            [control_id, target_a_id, target_b_id],
        ),
    )
    write_file(
        target_a,
        "/root/target-a-node.toml",
        target_config(
            "target-a",
            "target-a-node.key",
            target_a_ip,
            [builder_a_id, builder_b_id, control_id],
        ),
    )
    write_file(
        target_b,
        "/root/target-b-node.toml",
        target_config(
            "target-b",
            "target-b-node.key",
            target_b_ip,
            [builder_a_id, builder_b_id, control_id],
        ),
    )

    for machine, name, caps in [
        (
            builder_a,
            "builder-a",
            '["exec.build", "store.pull", "store.serve", "store_pull", "store_serve", "fleet_plan", "fleet_status"]',
        ),
        (
            builder_b,
            "builder-b",
            '["exec.build", "store.pull", "store.serve", "store_pull", "store_serve", "fleet_plan", "fleet_status"]',
        ),
        (
            target_a,
            "target-a",
            '["store.pull", "store_pull", "exec.activate", "exec.rollback", "exec.health", "exec.probe", "exec.status", "fleet_status", "fleet_plan", "deploy_apply", "rollback_apply"]',
        ),
        (
            target_b,
            "target-b",
            '["store.pull", "store_pull", "exec.activate", "exec.rollback", "exec.health", "exec.probe", "exec.status", "fleet_status", "fleet_plan", "deploy_apply", "rollback_apply"]',
        ),
    ]:
        write_file(
            machine,
            f"/root/{name}-policy.toml",
            "version = 1\n"
            'default = "deny"\n'
            "[[rules]]\n"
            'id = "gitops"\n'
            f'actors = ["user:root", "node:{control_id}"]\n'
            f"capabilities = {caps}\n"
            'effect = "allow"\n',
        )

    for machine, name, state in [
        (target_a, "target-a", "/var/lib/nod-target-a"),
        (target_b, "target-b", "/var/lib/nod-target-b"),
    ]:
        machine.succeed("mkdir -p /nix/var/nix/profiles /run/nod-test")
        machine.succeed("rm -rf " + state)

    builder_a_snapshot = start_daemon(
        builder_a,
        "nod-builder-a",
        "/root/builder-a-node.toml",
        "/run/nod-builder-a.sock",
        "/root/builder-a-policy.toml",
        "/var/lib/nod-builder-a",
    )
    builder_b_snapshot = start_daemon(
        builder_b,
        "nod-builder-b",
        "/root/builder-b-node.toml",
        "/run/nod-builder-b.sock",
        "/root/builder-b-policy.toml",
        "/var/lib/nod-builder-b",
    )
    target_a_snapshot = start_daemon(
        target_a,
        "nod-target-a",
        "/root/target-a-node.toml",
        "/run/nod-target-a.sock",
        "/root/target-a-policy.toml",
        "/var/lib/nod-target-a",
    )
    target_b_snapshot = start_daemon(
        target_b,
        "nod-target-b",
        "/root/target-b-node.toml",
        "/run/nod-target-b.sock",
        "/root/target-b-policy.toml",
        "/var/lib/nod-target-b",
    )
    builder_a_ticket = iroh_ticket(builder_a_snapshot)
    builder_b_ticket = iroh_ticket(builder_b_snapshot)
    target_a_ticket = iroh_ticket(target_a_snapshot)
    target_b_ticket = iroh_ticket(target_b_snapshot)

    control.succeed("mkdir -p /root/fleet")
    write_file(control, "/root/fleet/closure.sh", closure_builder)

    def write_flake(untrusted=False):
        text = flake_text(
            ["target-a", "target-b"],
            [builder_a_id, builder_b_id],
            untrusted=untrusted,
        )
        write_file(control, "/root/fleet/flake.nix", text)

    control_env = (
        "NOD_NODE_CONFIG=/root/control-node.toml "
        "NOD_STATE_DIR=/var/lib/nod-control "
    )
    write_flake()
    _, planned = run_json(
        control,
        f"{control_env}{nod} --json plan --tag target --flake /root/fleet",
        timeout=240,
    )
    assert planned["ok"] is True, planned
    control_plan = planned["data"]
    gitops = control_plan["gitops_plan"]
    assert gitops is not None, control_plan
    assert gitops["plan_hash"] == control_plan["plan_hash"], gitops["plan_hash"]
    groups = {target: group for group in gitops["build_groups"] for target in group["targets"]}
    assert groups["target-a"]["primary"]["host"] == "builder-a", groups
    assert groups["target-b"]["primary"]["host"] == "builder-b", groups
    assert groups["target-a"]["candidates"][1]["host"] == "builder-b", groups
    assert groups["target-b"]["candidates"][1]["host"] == "builder-a", groups
    assert len(gitops["distribution"]) == 2, gitops["distribution"]
    for entry in gitops["distribution"]:
        assert entry["sources"][0]["kind"] == "builder_artifact", entry
    builder_a.succeed("systemctl is-active --quiet nod-builder-a")

    _, switched = run_json(
        control,
        f"{control_env}{nod} --json switch --tag target --flake /root/fleet --strategy all --concurrency 2",
        timeout=420,
    )
    assert switched["ok"] is True, switched
    assert all(outcome["ok"] for outcome in switched["data"]["outcomes"]), switched["data"]["outcomes"]

    def activation_rows(machine, target=None):
        status, out = machine.execute("cat /run/nod-test/activations.log 2>/dev/null || true")
        assert status == 0, out
        rows = []
        for line in out.strip().splitlines():
            parts = line.split()
            if len(parts) == 4 and (target is None or parts[0] == target):
                rows.append(parts)
        return rows

    a_acts = activation_rows(target_a, "target-a")
    b_acts = activation_rows(target_b, "target-b")
    assert a_acts, a_acts
    assert b_acts, b_acts
    assert a_acts[0][1] == "builder-a" and a_acts[0][2] == "switch", a_acts
    assert b_acts[0][1] == "builder-b" and b_acts[0][2] == "switch", b_acts
    target_a_closure = a_acts[0][3]
    target_b_closure = b_acts[0][3]
    builder_a.succeed(f"test -e {target_a_closure}")
    builder_b.succeed(f"test -e {target_b_closure}")
    assert builder_a.execute(f"test -e {target_b_closure}")[0] != 0
    assert builder_b.execute(f"test -e {target_a_closure}")[0] != 0
    target_a.succeed(f"test -e {target_a_closure}/bin/switch-to-configuration")
    target_b.succeed(f"test -e {target_b_closure}/bin/switch-to-configuration")

    # Stop builder-a: target-a's primary candidate fails and only that target
    # is retried on builder-b, which realizes the closure from the pinned source.
    builder_a.succeed("systemctl stop nod-builder-a")
    builder_b.succeed(f"test ! -e {target_a_closure}")
    status, out = control.execute(
        f"{control_env}{nod} build --tag target --flake /root/fleet --concurrency 2",
        timeout=dt.timedelta(seconds=420),
    )
    assert status == 0, out
    builder_b.succeed(f"test -e {target_a_closure}")

    # Restart builder-a for the untrusted distribution check.
    builder_a_snapshot = start_daemon(
        builder_a,
        "nod-builder-a",
        "/root/builder-a-node.toml",
        "/run/nod-builder-a.sock",
        "/root/builder-a-policy.toml",
        "/var/lib/nod-builder-a",
    )
    builder_a_ticket = iroh_ticket(builder_a_snapshot)
    before = len(activation_rows(target_b, "target-b"))
    write_flake(untrusted=True)
    status, refused = run_json(
        control,
        f"{control_env}{nod} --json switch target-b --flake /root/fleet --strategy all --concurrency 1",
        timeout=300,
        expect_ok=False,
    )
    assert status != 0, refused
    error = refused["error"]
    details = error.get("details") or {}
    outcomes = details.get("outcomes") or []
    assert any("trust" in (outcome.get("failure") or "") for outcome in outcomes), refused
    assert len(activation_rows(target_b, "target-b")) == before

    for machine, unit in [
        (builder_a, "nod-builder-a"),
        (builder_b, "nod-builder-b"),
        (target_a, "nod-target-a"),
        (target_b, "nod-target-b"),
    ]:
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
  '';
}
