# Real two-VM fleet verification without SSH.
#
# Real: two NixOS VMs with systemd, the nod daemon, a real Iroh direct QUIC
# endpoint, the node protocol capability router, `nix build` on the target,
# local activation under `/run/nod/deploy.lock`, rollback and the target
# deployment lock. Offline/deterministic: direct-only Iroh (no public relays),
# no SSH daemon or SSH client invocation, no substituters.
{ pkgs, nod, nodModule }:
let
  system = pkgs.stdenv.hostPlatform.system;
  nodBin = "${nod}/bin/nod";
  harnessBin = "${nod}/libexec/nod/nod-test-harness";
  irohRelayBin = "${pkgs.iroh-relay}/bin/iroh-relay";
  flockBin = "${pkgs.util-linux}/bin/flock";
  sleepBin = "${pkgs.coreutils}/bin/sleep";
  trueBin = "${pkgs.coreutils}/bin/true";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsPath = "${pkgs.coreutils}/bin";

  switchScript = ''
    #!/bin/sh
    set -euo pipefail
    mkdir -p /run/nod-test
    closure="$(basename "$(dirname "$(dirname "$0")")")"
    printf '%s %s\n' "$closure" "$1" >> /run/nod-test/activations.log
    printf '%s %s\n' "$closure" "$1" > /run/nod-test/last-activation
  '';

  fakeClosureScript = ''
    set -euo pipefail
    mkdir -p "$out/bin"
    cat > "$out/bin/switch-to-configuration" <<'SH'
    ${switchScript}
    SH
    chmod +x "$out/bin/switch-to-configuration"
  '';

  mkFakeClosure = version: builtins.derivation {
    name = "nod-test-closure-${version}";
    inherit system;
    builder = bashBin;
    PATH = coreutilsPath;
    args = [ "-e" "-c" fakeClosureScript ];
  };

  closureV1 = mkFakeClosure "v1";
  closureV2 = mkFakeClosure "v2";

  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-fleet-minimal-flake";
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
in
{
  name = "nod-vm-fleet";

  nodes.control = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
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
      pkgs.iproute2
      pkgs.openssl
      pkgs.iroh-relay
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  nodes.target = { lib, pkgs, ... }: {
    imports = [ nodModule ];

    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ closureV1 closureV2 minimalFlake ];

    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.git
      pkgs.util-linux
      pkgs.coreutils
      pkgs.bash
      pkgs.gawk
      pkgs.iproute2
      pkgs.openssl
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];

    nod = {
      enable = true;
      peerEndpoint = "target";
      roles = [ "vm-target" ];
      tags = [ "vm-test" ];
      daemon = {
        enable = false;
      };
    };
  };

  testScript = ''
    import base64
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    harness = "${harnessBin}"
    iroh_relay = "${irohRelayBin}"
    flock = "${flockBin}"
    sleep_bin = "${sleepBin}"
    true_bin = "${trueBin}"
    bash_bin = "${bashBin}"
    coreutils_path = "${coreutilsPath}"
    minimal_flake = "${minimalFlake}"
    closure_v1 = "${closureV1}"
    closure_v2 = "${closureV2}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def ticket_has_relay(ticket):
        payload = ticket.split("nod-iroh:v1:", 1)[1]
        payload += "=" * ((4 - len(payload) % 4) % 4)
        address = json.loads(base64.urlsafe_b64decode(payload))
        return any("Relay" in entry for entry in address.get("addrs", []))

    def run_json(machine, cmd, timeout=120):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        assert status == 0, f"{cmd} failed with {status}: {out}"
        return parse_json(out)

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

    def wait_for_daemon(machine, socket, flake, label, timeout=90):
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

    def stop_target_daemon():
        target.succeed("systemctl stop nod-target.service || true")
        target.wait_until_succeeds("test ! -S /run/nod/target.sock", timeout=30)

    def start_target_daemon(config_text, label):
        stop_target_daemon()
        target.succeed(f"cat > /root/target-node.toml <<'EOF'\n{config_text}\nEOF")
        target.succeed(
            "systemd-run --unit=nod-target --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            "--setenv=NOD_NODE_CONFIG=/root/target-node.toml "
            "--setenv=NOD_POLICY=/root/target-policy.toml "
            f"{nod} daemon --flake /root/fleet --node-config /root/target-node.toml "
            "--socket /run/nod/target.sock --state-dir /var/lib/nod-target"
        )
        target.wait_until_succeeds("test -S /run/nod/target.sock", timeout=60)
        snapshot = wait_for_daemon(target, "/run/nod/target.sock", "/root/fleet", label)
        transports = snapshot["node_descriptor"]["transports"]
        iroh = [entry for entry in transports if entry["transport"] == "iroh"]
        assert len(iroh) == 1 and iroh[0]["ready"], transports
        if iroh[0]["relay_mode"] == "configured":
            deadline = time.time() + 30
            while not ticket_has_relay(iroh[0]["address"]) and time.time() < deadline:
                time.sleep(0.25)
                snapshot = wait_for_daemon(
                    target, "/run/nod/target.sock", "/root/fleet", label
                )
                transports = snapshot["node_descriptor"]["transports"]
                iroh = [entry for entry in transports if entry["transport"] == "iroh"]
                assert len(iroh) == 1 and iroh[0]["ready"], transports
            assert ticket_has_relay(iroh[0]["address"]), iroh[0]
        return iroh[0]["address"], snapshot

    closure_script = r"""
    set -euo pipefail
    mkdir -p "$out/bin"
    cat > "$out/bin/switch-to-configuration" <<'SH'
    #!/bin/sh
    set -euo pipefail
    export PATH="/run/current-system/sw/bin:/run/wrappers/bin:$PATH"
    mkdir -p /run/nod-test
    closure="$(basename "$(dirname "$(dirname "$0")")")"
    printf '%s %s\n' "$closure" "$1" >> /run/nod-test/activations.log
    printf '%s %s\n' "$closure" "$1" > /run/nod-test/last-activation
    SH
    chmod +x "$out/bin/switch-to-configuration"
    """

    def fleet_flake(ticket, control_id):
        return (
            "{\n"
            "  description = \"nod vm fleet\";\n"
            "  inputs = {};\n"
            "  outputs = { self }: {\n"
            "    nixosConfigurations.target = {\n"
            "      config = {\n"
            "        nod = {\n"
            "          enable = true;\n"
            f"          peerEndpoint = \"{ticket}\";\n"
            "          roles = [ \"vm-target\" ];\n"
            "          tags = [ \"vm-test\" ];\n"
            "          expectedCapabilities = [\n"
            "            \"exec.probe\"\n"
            "            \"exec.status\"\n"
            "            \"exec.build\"\n"
            "            \"exec.activate\"\n"
            "            \"exec.rollback\"\n"
            "            \"exec.health\"\n"
            "            \"store.pull\"\n"
            "          ];\n"
            "          build = {};\n"
            "          rollout = {};\n"
            "          healthChecks = { systemd = {}; };\n"
            "          hooks = {};\n"
            "          daemon = { enable = false; };\n"
            "          node = { gitops = { all = true; }; store.trust.trustedNodes = [ \""
            + control_id
            + "\" ]; store.trust.requireNixSignatures = false; };\n"
            "        };\n"
            "        system.build.toplevel = derivation {\n"
            "          name = \"nod-test-closure-v1\";\n"
            "          system = \"x86_64-linux\";\n"
            f"          builder = \"{bash_bin}\";\n"
            f"          PATH = \"{coreutils_path}\";\n"
            "          args = [ \"-e\" \"-c\" (builtins.readFile ./closure.sh) ];\n"
            "        };\n"
            "      };\n"
            "    };\n"
            "  };\n"
            "}\n"
        )

    start_all()
    control.wait_for_unit("network.target")
    target.wait_for_unit("network.target")
    control.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    target.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )

    control_ip = control.succeed(
        "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
    ).strip()
    target_ip = target.succeed(
        "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
    ).strip()
    assert control_ip and target_ip, (control_ip, target_ip)

    control.succeed("head -c 32 /dev/urandom > /root/control-node.key && chmod 600 /root/control-node.key")
    target.succeed("head -c 32 /dev/urandom > /root/target-node.key && chmod 600 /root/target-node.key")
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
    enabled = [
      "transport.iroh",
      "store.serve",
      "store.pull",
    ]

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
      "exec.probe",
      "exec.status",
      "exec.build",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "store.pull",
      "transport.iroh",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [store.trust]
    trusted_nodes = ["{control_id}"]
    require_nix_signatures = false

    [store.staging]
    min_free_bytes = 0
    """
    control.succeed(f"cat > /root/control-node.toml <<'EOF'\n{control_config}\nEOF")
    target.succeed(f"cat > /root/target-node.toml <<'EOF'\n{target_config}\nEOF")
    target.succeed(
        "cat > /root/target-policy.toml <<'POLICY_EOF'\n"
        "version = 1\n"
        "default = \"deny\"\n"
        "[[rules]]\n"
        "id = \"control-peer\"\n"
        "actors = [\"user:root\"]\n"
        "capabilities = [\n"
        "  \"exec.probe\",\n"
        "  \"exec.status\",\n"
        "  \"exec.build\",\n"
        "  \"exec.activate\",\n"
        "  \"exec.rollback\",\n"
        "  \"exec.health\",\n"
        "  \"store.pull\",\n"
        "  \"store_pull\",\n"
        "  \"fleet_status\",\n"
        "  \"fleet_plan\",\n"
        "  \"deploy_apply\",\n"
        "  \"rollback_apply\",\n"
        "]\n"
        "effect = \"allow\"\n"
        "POLICY_EOF"
    )

    target.succeed("mkdir -p /root/fleet")
    target.succeed(f"cp {minimal_flake}/flake.nix /root/fleet/flake.nix")

    target.succeed(
        "systemd-run --unit=nod-target --collect "
        "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
        f"--setenv=NOD_NODE_CONFIG=/root/target-node.toml "
        f"--setenv=NOD_POLICY=/root/target-policy.toml "
        f"{nod} daemon --flake /root/fleet --node-config /root/target-node.toml "
        "--socket /run/nod/target.sock --state-dir /var/lib/nod-target"
    )
    target.wait_until_succeeds("test -S /run/nod/target.sock", timeout=60)
    snapshot = wait_for_daemon(target, "/run/nod/target.sock", "/root/fleet", "target daemon running")
    assert snapshot["node_descriptor"]["node_id"] == target_id
    capabilities = [entry["id"] for entry in snapshot["node_descriptor"]["capabilities"]]
    for expected in ["exec.build", "exec.activate", "exec.rollback", "exec.probe", "exec.status", "exec.health"]:
        assert expected in capabilities, (expected, capabilities)
    transports = snapshot["node_descriptor"]["transports"]
    iroh = [entry for entry in transports if entry["transport"] == "iroh"]
    assert len(iroh) == 1 and iroh[0]["ready"], transports
    ticket = iroh[0]["address"]
    assert ticket.startswith("nod-iroh:v1:"), ticket

    flake_text = fleet_flake(ticket, control_id)
    control.succeed("mkdir -p /root/fleet")
    control.succeed(f"cat > /root/fleet/flake.nix <<'FLAKE_EOF'\n{flake_text}\nFLAKE_EOF")
    target.succeed(f"cat > /root/fleet/flake.nix <<'FLAKE_EOF'\n{flake_text}\nFLAKE_EOF")
    control.succeed(f"cat > /root/fleet/closure.sh <<'CLOSURE_EOF'\n{closure_script}\nCLOSURE_EOF")
    target.succeed(f"cat > /root/fleet/closure.sh <<'CLOSURE_EOF'\n{closure_script}\nCLOSURE_EOF")

    target.succeed("mkdir -p /nix/var/nix/profiles /run/nod-test")
    target.succeed(f"ln -sfn {closure_v1} /nix/var/nix/profiles/system-10-link")
    target.succeed(f"ln -sfn {closure_v2} /nix/var/nix/profiles/system-11-link")
    target.succeed("ln -sfn system-11-link /nix/var/nix/profiles/system")

    control_env = (
        "NOD_NODE_CONFIG=/root/control-node.toml "
        "NOD_STATE_DIR=/var/lib/nod-control "
    )

    switched = run_json(
        control,
        f"{control_env}{nod} --json switch target --flake /root/fleet --strategy all --concurrency 1",
        timeout=300,
    )
    assert switched["ok"] is True, switched
    assert switched["data"]["outcomes"][0]["host"] == "target", switched
    assert switched["data"]["outcomes"][0]["ok"] is True, switched["data"]["outcomes"][0]
    activations = target.succeed("cat /run/nod-test/activations.log")
    assert "nod-test-closure-v1" in activations, activations
    assert " switch" in activations, activations
    profile = target.succeed("readlink -f /nix/var/nix/profiles/system").strip()
    assert "nod-test-closure-v1" in profile, profile

    rolled_back = run_json(
        control,
        f"{control_env}{nod} --json rollback target --flake /root/fleet",
        timeout=300,
    )
    assert rolled_back["ok"] is True, rolled_back
    assert rolled_back["data"]["rolled_back"] is True, rolled_back
    activations = target.succeed("cat /run/nod-test/activations.log")
    assert "nod-test-closure-v2" in activations, activations
    profile = target.succeed("readlink -f /nix/var/nix/profiles/system").strip()
    assert "nod-test-closure-v2" in profile, profile

    # The target-side deployment lock is held: remote activation must report
    # host.busy without rolling back or touching a second writer.
    target.succeed("mkdir -p /run/nod")
    target.succeed(
        f"systemd-run --unit=hold-nod-lock --collect --property=Type=simple "
        f"{flock} /run/nod/deploy.lock {sleep_bin} 300"
    )
    target.wait_until_succeeds(
        f"test -e /run/nod/deploy.lock && ! {flock} -n /run/nod/deploy.lock {true_bin}"
    )
    status_code, out = control.execute(
        f"{control_env}{nod} --json switch target --flake /root/fleet --strategy all --concurrency 1",
        timeout=dt.timedelta(seconds=300),
    )
    assert status_code == 4, f"busy deploy exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False, value
    assert value["error"]["kind"] == "busy", value["error"]
    assert value["error"]["code"] == "host.busy", value["error"]
    assert value["error"]["retryable"] is True, value["error"]

    target.succeed("systemctl stop hold-nod-lock.service")
    target.wait_until_succeeds(f"{flock} -n /run/nod/deploy.lock {true_bin}")

    # Deterministic gateway keypair (seed 201) used by the coordinator phase.
    control.succeed("printf '\\xc9%.0s' $(seq 1 32) > /root/gateway.key && chmod 600 /root/gateway.key")
    gateway_id = node_id_for_key(control, "/root/gateway.key")

    # Local self-hosted relay with manual TLS (no public relays).
    control.succeed(
        "openssl req -x509 -newkey rsa:2048 -nodes -keyout /root/relay-ca.key "
        "-out /root/relay-ca.crt -days 1 -subj '/CN=nod-vm-relay-ca' "
        "-addext 'basicConstraints=critical,CA:TRUE' "
        "-addext 'keyUsage=critical,keyCertSign,digitalSignature'"
    )
    control.succeed(
        "openssl req -newkey rsa:2048 -nodes -keyout /root/relay.key "
        "-out /root/relay.csr -subj '/CN=localhost'"
    )
    control.succeed(
        "printf 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:%s\\nextendedKeyUsage=serverAuth\\nkeyUsage=critical,digitalSignature,keyEncipherment\\nbasicConstraints=critical,CA:FALSE\\n' "
        f"'{control_ip}' > /root/relay.ext"
    )
    control.succeed(
        "openssl x509 -req -in /root/relay.csr -CA /root/relay-ca.crt "
        "-CAkey /root/relay-ca.key -CAcreateserial -out /root/relay.crt "
        "-days 1 -sha256 -extfile /root/relay.ext"
    )
    relay_config = (
        "enable_metrics = false\n"
        "http_bind_addr = \"127.0.0.1:18080\"\n"
        "[tls]\n"
        "https_bind_addr = \"0.0.0.0:3443\"\n"
        "cert_mode = \"Manual\"\n"
        "manual_cert_path = \"/root/relay.crt\"\n"
        "manual_key_path = \"/root/relay.key\"\n"
        "hostname = [\"localhost\"]\n"
    )
    control.succeed(f"cat > /root/relay.toml <<'EOF'\n{relay_config}\nEOF")
    control.succeed(
        f"systemd-run --unit=nod-relay --collect --property=Type=simple {iroh_relay} -c /root/relay.toml"
    )
    control.wait_until_succeeds("ss -ltn | grep -q ':3443'", timeout=30)
    relay_cert = control.succeed("cat /root/relay-ca.crt")
    target.succeed(f"cat > /root/relay-ca.crt <<'EOF'\n{relay_cert}\nEOF")
    relay_url = f"https://{control_ip}:3443"

    # Relay-only topology: both endpoints bind loopback so cross-VM direct
    # dialing is impossible and the configured local relay carries the traffic.
    target_relay_config = f"""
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
      "exec.probe",
      "exec.status",
      "exec.build",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "store.pull",
      "transport.iroh",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "configured"
    relay_urls = ["{relay_url}"]
    relay_tls_roots = ["/root/relay-ca.crt"]
    bind_addr = "127.0.0.1"
    ipv4 = true
    ipv6 = false
    port = 0

    [store.trust]
    trusted_nodes = ["{control_id}"]
    require_nix_signatures = false

    [store.staging]
    min_free_bytes = 0
    """
    relay_ticket, _ = start_target_daemon(target_relay_config, "relay target daemon running")
    control_relay_config = f"""
    [identity]
    key_path = "/root/control-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-control"

    [capabilities]
    enabled = [
      "transport.iroh",
      "store.serve",
      "store.pull",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "configured"
    relay_urls = ["{relay_url}"]
    relay_tls_roots = ["/root/relay-ca.crt"]
    bind_addr = "127.0.0.1"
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
    """
    control.succeed(f"cat > /root/control-node.toml <<'EOF'\n{control_relay_config}\nEOF")
    relay_flake = fleet_flake(relay_ticket, control_id)
    control.succeed(f"cat > /root/fleet/flake.nix <<'FLAKE_EOF'\n{relay_flake}\nFLAKE_EOF")
    target.succeed(f"cat > /root/fleet/flake.nix <<'FLAKE_EOF'\n{relay_flake}\nFLAKE_EOF")
    relay_switched = run_json(
        control,
        f"{control_env}{nod} --json switch target --flake /root/fleet --strategy all --concurrency 1",
        timeout=300,
    )
    assert relay_switched["ok"] is True, relay_switched
    activations = target.succeed("cat /run/nod-test/activations.log")
    assert "nod-test-closure-v1" in activations, activations

    # Coordinator/customer-gateway topology over Iroh: the harness gateway
    # accepts a platform coordinate.apply intent and drives the real target
    # daemon's desired-state authority over the node protocol.
    target_coordinator_config = f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{control_id}", "{gateway_id}"]

    [authority]
    kind = "coordinator"
    coordinator_node_id = "{gateway_id}"
    tenant = "vm"

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = [
      "exec.probe",
      "exec.status",
      "exec.build",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "store.pull",
      "transport.iroh",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [store.trust]
    trusted_nodes = ["{control_id}"]
    require_nix_signatures = false

    [store.staging]
    min_free_bytes = 0
    """
    stop_target_daemon()
    # The coordinator phase adds a gateway trust anchor; persisted identity
    # state initializes anchors on first use, so start from a clean state dir.
    target.succeed("rm -rf /var/lib/nod-target")
    direct_ticket, _ = start_target_daemon(target_coordinator_config, "coordinator target daemon running")
    coord = run_json(
        control,
        f"{harness} coordinate --bind {control_ip} --target-node-id {target_id} "
        f"--target-ticket '{direct_ticket}' --revision vm-coord-1 "
        "--tenant vm --trust-domain default",
        timeout=120,
    )
    assert coord["ok"] is True, coord
    assert coord["revision"] == "vm-coord-1", coord
    authority = json.loads(
        target.succeed("cat /var/lib/nod-target/private/authority-state.json")
    )
    assert authority["desired"]["revision"] == "vm-coord-1", authority

    stop_target_daemon()
    control.succeed("systemctl stop nod-relay.service || true")
  '';
}
