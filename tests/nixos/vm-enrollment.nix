# Real two-VM remote enrollment verification (M2.2, ADR-092).
#
# Real: two NixOS VMs (coordinator + device), systemd-run nod daemons, a local
# self-hosted manual-TLS Iroh relay, relay-only loopback-bound endpoints, the
# nod-node/1 enrollment protocol and screenless device worker. Offline and
# deterministic: no public relays, no SSH, no substituters, firewall enabled
# with no open ports on the device.
{ pkgs, nod, nodModule }:
let
  system = pkgs.stdenv.hostPlatform.system;
  nodBin = "${nod}/bin/nod";
  harnessBin = "${nod}/libexec/nod/nod-test-harness";
  irohRelayBin = "${pkgs.iroh-relay}/bin/iroh-relay";
  coreutilsPath = "${pkgs.coreutils}/bin";
  bashBin = "${pkgs.bash}/bin/bash";

  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-enrollment-flake";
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

  coordinatorPolicy = pkgs.writeText "nod-vm-enrollment-coordinator-policy.toml" ''
    version = 1
    default = "deny"

    [[rules]]
    id = "root-local"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"
  '';

  devicePolicy = pkgs.writeText "nod-vm-enrollment-device-policy.toml" ''
    version = 1
    default = "deny"

    [[rules]]
    id = "root-local"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"
  '';

  vmBase = { lib, ... }: {
    system.stateVersion = "24.11";
    virtualisation.memorySize = 1024;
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
      pkgs.jq
      pkgs.gnugrep
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-enrollment";

  nodes.coordinator = { lib, pkgs, ... }: {
    imports = [ vmBase ];
    networking.firewall.enable = false;
    environment.systemPackages = [ pkgs.iroh-relay ];
  };

  nodes.device = { lib, pkgs, ... }: {
    imports = [ vmBase ];
    networking.firewall = {
      enable = true;
      allowedTCPPorts = [ ];
      allowedUDPPorts = [ ];
    };
    services.openssh.enable = false;
  };

  testScript = ''
    import base64
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    harness = "${harnessBin}"
    iroh_relay = "${irohRelayBin}"
    minimal_flake = "${minimalFlake}"
    coordinator_policy = "${coordinatorPolicy}"
    device_policy = "${devicePolicy}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def ticket_has_relay(ticket):
        payload = ticket.split("nod-iroh:v1:", 1)[1]
        payload += "=" * ((4 - len(payload) % 4) % 4)
        address = json.loads(base64.urlsafe_b64decode(payload))
        return any("Relay" in entry for entry in address.get("addrs", []))

    def run_json(machine, cmd, timeout=60):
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

    def wait_for_socket(machine, socket, timeout=60):
        deadline = time.time() + timeout
        while time.time() < deadline:
            status, _ = machine.execute(f"test -S {socket}")
            if status == 0:
                return
            time.sleep(0.25)
        raise AssertionError(f"timed out waiting for socket {socket}")

    def wait_for_daemon(machine, socket, flake, label, timeout=60):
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
            time.sleep(0.25)
        raise AssertionError(f"timed out waiting for {label}; last={last}")

    def stop_unit(machine, unit, socket):
        machine.succeed(f"systemctl stop {unit}.service || true")
        machine.wait_until_succeeds(f"test ! -S {socket}", timeout=20)

    def start_unit(machine, unit, config_path, socket, state_dir, policy_path):
        machine.succeed(
            "systemd-run --unit="
            + unit
            + " --collect --setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            + "--setenv=NOD_NODE_CONFIG="
            + config_path
            + " --setenv=NOD_POLICY="
            + policy_path
            + " --setenv=NOD_STATE_DIR="
            + state_dir
            + " "
            + nod
            + " daemon --flake /root/fleet --node-config "
            + config_path
            + " --socket "
            + socket
            + " --state-dir "
            + state_dir
        )
        wait_for_socket(machine, socket)

    def write_file(machine, path, content):
        machine.succeed(f"install -d -m 755 {path.rsplit('/', 1)[0]}")
        machine.succeed(
            "cat > " + path + " <<'EOF'\n" + content + "\nEOF"
        )

    def write_token(machine, state_dir, token):
        machine.succeed(f"rm -rf {state_dir}")
        machine.succeed(f"install -d -m 700 {state_dir}/private")
        machine.succeed(
            "cat > " + state_dir + "/private/enrollment.token <<'EOF'\n"
            + json.dumps(token, separators=(",", ":"))
            + "\nEOF"
        )
        machine.succeed(f"chmod 600 {state_dir}/private/enrollment.token")

    def read_json(machine, path):
        status, out = machine.execute(f"cat {path}")
        assert status == 0, f"cannot read {path}: {out}"
        return json.loads(out)

    def wait_status(machine, state_dir, predicate, label, timeout=45):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            status, out = machine.execute(f"cat {state_dir}/enrollment-status.json")
            if status == 0:
                try:
                    value = json.loads(out)
                    if predicate(value):
                        return value
                    last = value
                except Exception as error:
                    last = f"{error}: {out!r}"
            else:
                last = f"status {status}: {out!r}"
            time.sleep(0.25)
        raise AssertionError(f"timed out waiting for {label}; last={last}")

    def device_config(
        state_dir,
        token_path,
        coord_id,
        coord_ticket,
        relay_url,
        remote=True,
        label="VM Device",
    ):
        if remote:
            enrollment = f"""
    [enrollment]
    remote = true
    token_file = "{token_path}"
    coordinator_node_id = "{coord_id}"
    coordinator_addresses = ["{coord_ticket}"]
    display_label = "{label}"
    retry_interval_secs = 1
    max_backoff_secs = 4
    """
            iroh = f"""
    [transport.iroh]
    enabled = true
    relay_mode = "configured"
    relay_urls = ["{relay_url}"]
    relay_tls_roots = ["/root/relay-ca.crt"]
    bind_addr = "127.0.0.1"
    ipv4 = true
    ipv6 = false
    port = 0
    """
        else:
            enrollment = f"""
    [enrollment]
    token_file = "{token_path}"
    coordinator_node_id = "{coord_id}"
    """
            iroh = """
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "127.0.0.1"
    ipv4 = true
    ipv6 = false
    port = 0
    """
        return f"""
    [identity]
    key_path = "{state_dir}/private/node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "{state_dir}"

    [capabilities]
    enabled = ["transport.iroh"]

    {iroh}
    {enrollment}
    """

    start_all()
    coordinator.wait_for_unit("network.target")
    device.wait_for_unit("network.target")
    coordinator.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    device.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    coordinator_ip = coordinator.succeed(
        "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
    ).strip()
    assert coordinator_ip, coordinator_ip

    coordinator.succeed(
        "head -c 32 /dev/urandom > /root/coord.key && chmod 600 /root/coord.key"
    )
    coord_id = node_id_for_key(coordinator, "/root/coord.key")
    coordinator.succeed("mkdir -p /root/fleet")
    coordinator.succeed(f"cp {minimal_flake}/flake.nix /root/fleet/flake.nix")
    device.succeed("mkdir -p /root/fleet")
    device.succeed(f"cp {minimal_flake}/flake.nix /root/fleet/flake.nix")
    coordinator.succeed(f"cp {coordinator_policy} /root/coord-policy.toml")
    device.succeed(f"cp {device_policy} /root/device-policy.toml")

    # Local self-hosted relay with manual TLS (no public relays).
    coordinator.succeed(
        "openssl req -x509 -newkey rsa:2048 -nodes -keyout /root/relay-ca.key "
        "-out /root/relay-ca.crt -days 1 -subj '/CN=nod-vm-enrollment-relay-ca' "
        "-addext 'basicConstraints=critical,CA:TRUE' "
        "-addext 'keyUsage=critical,keyCertSign,digitalSignature'"
    )
    coordinator.succeed(
        "openssl req -newkey rsa:2048 -nodes -keyout /root/relay.key "
        "-out /root/relay.csr -subj '/CN=localhost'"
    )
    coordinator.succeed(
        "printf 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:%s\\nextendedKeyUsage=serverAuth\\nkeyUsage=critical,digitalSignature,keyEncipherment\\nbasicConstraints=critical,CA:FALSE\\n' '"
        + coordinator_ip
        + "' > /root/relay.ext"
    )
    coordinator.succeed(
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
    coordinator.succeed("cat > /root/relay.toml <<'EOF'\n" + relay_config + "\nEOF")
    coordinator.succeed(
        f"systemd-run --unit=nod-relay --collect --property=Type=simple {iroh_relay} -c /root/relay.toml"
    )
    coordinator.wait_until_succeeds("ss -ltn | grep -q ':3443'", timeout=30)
    relay_cert = coordinator.succeed("cat /root/relay-ca.crt")
    device.succeed("cat > /root/relay-ca.crt <<'EOF'\n" + relay_cert + "\nEOF")
    relay_url = f"https://{coordinator_ip}:3443"

    # P0: legacy local enrollment.token_file path (no coordinator contact).
    legacy_token = run_json(
        coordinator,
        f"{harness} legacy-token --key-file /root/coord.key --token-id legacy-vm-token-1 "
        "--tenant vm --trust-domain default --ttl-secs 3600",
    )
    write_token(device, "/var/lib/nod-legacy", legacy_token)
    legacy_config = device_config(
        "/var/lib/nod-legacy",
        "/var/lib/nod-legacy/private/enrollment.token",
        coord_id,
        "",
        relay_url,
        remote=False,
    )
    write_file(device, "/root/legacy-node.toml", legacy_config)
    stop_unit(device, "nod-legacy", "/run/nod/legacy.sock")
    start_unit(
        device,
        "nod-legacy",
        "/root/legacy-node.toml",
        "/run/nod/legacy.sock",
        "/var/lib/nod-legacy",
        "/root/device-policy.toml",
    )
    wait_for_daemon(device, "/run/nod/legacy.sock", "/root/fleet", "legacy daemon running")
    legacy_state = read_json(device, "/var/lib/nod-legacy/private/identity-state.json")
    assert len(legacy_state["enrollment"]["nodes"]) == 1, legacy_state
    legacy_record = next(iter(legacy_state["enrollment"]["nodes"].values()))
    assert legacy_record["status"] == "active", legacy_record
    device_hostname = device.succeed("hostname").strip()
    assert legacy_record["hostname"] == device_hostname, legacy_record
    stop_unit(device, "nod-legacy", "/run/nod/legacy.sock")

    # Coordinator daemon with the enrollment registry and protocol handler.
    coordinator_config = f"""
    [identity]
    key_path = "/root/coord.key"
    node_id = "{coord_id}"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-coord"

    [capabilities]
    enabled = ["transport.iroh", "exec.probe"]

    [transport.iroh]
    enabled = true
    relay_mode = "configured"
    relay_urls = ["{relay_url}"]
    relay_tls_roots = ["/root/relay-ca.crt"]
    bind_addr = "127.0.0.1"
    ipv4 = true
    ipv6 = false
    port = 0

    [coordinator]
    enabled = true
    node_id = "{coord_id}"

    [coordinator.enrollment]
    enabled = true
    pending_ttl_secs = 3600
    max_pending_devices = 16
    max_tokens = 32
    rate_limit_per_minute = 100
    """
    write_file(coordinator, "/root/coord-node.toml", coordinator_config)
    coordinator.succeed("rm -rf /var/lib/nod-coord")
    coordinator.succeed(
        "systemd-run --unit=nod-coordinator --collect --setenv=PATH=/run/current-system/sw/bin "
        "--setenv=HOME=/root --setenv=NOD_NODE_CONFIG=/root/coord-node.toml "
        "--setenv=NOD_POLICY=/root/coord-policy.toml --setenv=NOD_STATE_DIR=/var/lib/nod-coord "
        f"{nod} daemon --flake /root/fleet --node-config /root/coord-node.toml "
        "--socket /run/nod/coord.sock --state-dir /var/lib/nod-coord"
    )
    wait_for_socket(coordinator, "/run/nod/coord.sock")
    coord_snapshot = wait_for_daemon(
        coordinator, "/run/nod/coord.sock", "/root/fleet", "coordinator daemon running"
    )
    assert coord_snapshot["node_descriptor"]["node_id"] == coord_id, coord_snapshot
    coord_transports = coord_snapshot["node_descriptor"]["transports"]
    coord_iroh = [entry for entry in coord_transports if entry["transport"] == "iroh"]
    assert len(coord_iroh) == 1 and coord_iroh[0]["ready"], coord_transports
    coord_ticket = coord_iroh[0]["address"]
    assert ticket_has_relay(coord_ticket), coord_iroh[0]
    coord_env = (
        "NOD_NODE_CONFIG=/root/coord-node.toml NOD_STATE_DIR=/var/lib/nod-coord "
        "NOD_POLICY=/root/coord-policy.toml NOD_DAEMON_SOCKET=/run/nod/coord.sock "
    )

    def coord_enrollment(args, timeout=60):
        return run_json(
            coordinator,
            f"{coord_env}{nod} --json coordinator enrollment {args} "
            "--node-config /root/coord-node.toml --state-dir /var/lib/nod-coord",
            timeout=timeout,
        )

    def coord_devices(state="all"):
        return coord_enrollment(f"device list --state {state}")["data"]["devices"]

    # P1: single-device token activates immediately; no credential in journal.
    single_issued = coord_enrollment(
        "token issue --kind single-device --host vm-enroll --ttl-secs 600"
    )
    single_token = single_issued["data"]["token"]
    assert single_token is not None, single_issued
    write_token(device, "/var/lib/nod-device", single_token)
    data_config = device_config(
        "/var/lib/nod-device",
        "/var/lib/nod-device/private/enrollment.token",
        coord_id,
        coord_ticket,
        relay_url,
    )
    write_file(device, "/root/device-node.toml", data_config)
    stop_unit(device, "nod-device", "/run/nod/device.sock")
    start_unit(
        device,
        "nod-device",
        "/root/device-node.toml",
        "/run/nod/device.sock",
        "/var/lib/nod-device",
        "/root/device-policy.toml",
    )
    wait_for_daemon(device, "/run/nod/device.sock", "/root/fleet", "device daemon running")
    p1_status = wait_status(
        device,
        "/var/lib/nod-device",
        lambda value: value.get("state") == "active",
        "P1 active status",
        timeout=30,
    )
    p1_node_id = p1_status["node_id"]
    active_devices = coord_devices("active")
    assert any(
        entry["node_id"] == p1_node_id and entry["hostname"] == "vm-enroll"
        for entry in active_devices
    ), active_devices
    p1_state = read_json(device, "/var/lib/nod-device/private/identity-state.json")
    assert p1_state["enrollment"]["nodes"][p1_node_id]["status"] == "active", p1_state
    assert p1_state["enrollment"]["hostnames"]["vm-enroll"] == p1_node_id, p1_state
    device_journal = device.succeed("journalctl -u nod-device --no-pager")
    assert "nod-enroll: state=active" in device_journal, device_journal
    assert single_token["signature"] not in device_journal, device_journal
    assert single_token["nonce"] not in device_journal, device_journal
    coordinator_journal = coordinator.succeed("journalctl -u nod-coordinator --no-pager")
    assert single_token["signature"] not in coordinator_journal, coordinator_journal
    assert single_token["nonce"] not in coordinator_journal, coordinator_journal
    device_console = device.succeed(
        "ss -ltnH | grep -E '0\\.0\\.0\\.0|\\[::\\]|\\*:' || true"
    ).strip()
    assert device_console == "", device_console
    device_udp = device.succeed("ss -lunpH")
    for line in device_udp.splitlines():
        if "nod" in line and "127.0.0.1" not in line:
            raise AssertionError(f"device nod process has non-loopback UDP listener: {line}")
    registry_path = "/var/lib/nod-coord/private/enrollment-registry.json"

    # P2: wipe key/identity, batch token pending with display code/label,
    # operator accept activates within 30 seconds.
    stop_unit(device, "nod-device", "/run/nod/device.sock")
    batch_issued = coord_enrollment("token issue --kind batch --max-uses 2 --ttl-secs 600")
    batch_token = batch_issued["data"]["token"]
    write_token(device, "/var/lib/nod-device", batch_token)
    start_unit(
        device,
        "nod-device",
        "/root/device-node.toml",
        "/run/nod/device.sock",
        "/var/lib/nod-device",
        "/root/device-policy.toml",
    )
    p2_pending = wait_status(
        device,
        "/var/lib/nod-device",
        lambda value: value.get("state") == "pending" and value.get("code"),
        "P2 pending status",
        timeout=30,
    )
    pending_devices = coord_devices("pending")
    p2_node_id = p2_pending["node_id"]
    pending_entry = next(
        entry for entry in pending_devices if entry["node_id"] == p2_node_id
    )
    assert pending_entry["display_code"] == p2_pending["code"], pending_entry
    assert pending_entry["display_label"] == "VM Device", pending_entry
    pending_journal = device.succeed("journalctl -u nod-device --no-pager")
    assert (
        f"nod-enroll: state=pending code={p2_pending['code']} label=\"VM Device\""
        in pending_journal
    ), pending_journal
    accept_started = time.time()
    accepted = coord_enrollment(
        f"device accept {p2_node_id} --hostname vm-accepted --profile vm-profile"
    )
    assert accepted["data"]["device"]["state"] == "active", accepted
    p2_active = wait_status(
        device,
        "/var/lib/nod-device",
        lambda value: value.get("state") == "active",
        "P2 active status",
        timeout=30,
    )
    assert time.time() - accept_started <= 30.5, "pending poll exceeded 30s cap"
    assert p2_active["node_id"] == p2_node_id
    active_devices = coord_devices("active")
    assert any(
        entry["node_id"] == p2_node_id and entry["hostname"] == "vm-accepted"
        for entry in active_devices
    ), active_devices
    p2_state = read_json(device, "/var/lib/nod-device/private/identity-state.json")
    assert p2_state["enrollment"]["nodes"][p2_node_id]["hostname"] == "vm-accepted", p2_state
    device.succeed("cp /var/lib/nod-device/private/node.key /root/active-device.key")
    device.succeed("chmod 600 /root/active-device.key")
    assert not any(
        entry["node_id"] == p2_node_id
        for entry in coord_devices("revoked")
    )

    # P3: replaying the consumed single-device token with a new key fails
    # token_exhausted without registering a device.
    stop_unit(device, "nod-device", "/run/nod/device.sock")
    write_token(device, "/var/lib/nod-device", single_token)
    start_unit(
        device,
        "nod-device",
        "/root/device-node.toml",
        "/run/nod/device.sock",
        "/var/lib/nod-device",
        "/root/device-policy.toml",
    )
    p3_status = wait_status(
        device,
        "/var/lib/nod-device",
        lambda value: value.get("state") == "failed:enrollment.token_exhausted",
        "P3 token_exhausted status",
        timeout=30,
    )
    assert p3_status["last_error_code"] == "enrollment.token_exhausted", p3_status
    assert not any(
        entry["node_id"] == p3_status["node_id"] for entry in coord_devices("all")
    ), coord_devices("all")
    stop_unit(device, "nod-device", "/run/nod/device.sock")

    # P4: unknown-key heartbeat probe gets one-exchange session_limited with
    # registry bytes unchanged.
    registry_before = coordinator.succeed(f"sha256sum {registry_path}")
    probe = run_json(
        device,
        f"{harness} enrollment-probe --message heartbeat --seed 99 "
        f"--target-ticket '{coord_ticket}' --tenant vm --trust-domain default "
        f"--relay-mode configured --relay-url {relay_url} "
        "--relay-tls-root /root/relay-ca.crt --bind 127.0.0.1",
        timeout=120,
    )
    assert probe["ok"] is True, probe
    assert probe["handshake"] == "completed", probe
    assert probe["error_code"] == "enrollment.session_limited", probe
    assert probe["operation_id"] == "enrollment", probe
    assert probe["stream_closed"] is True, probe
    registry_after = coordinator.succeed(f"sha256sum {registry_path}")
    assert registry_before == registry_after, (registry_before, registry_after)

    # P5: re-enrollment bound to the active old hostname goes pending until
    # operator acceptance, revokes the old key, and old-key handshake is refused.
    reenroll_issued = coord_enrollment(
        f"token issue --kind single-device --host vm-accepted --replace-node-id {p2_node_id} --ttl-secs 600"
    )
    reenroll_token = reenroll_issued["data"]["token"]
    write_token(device, "/var/lib/nod-device", reenroll_token)
    start_unit(
        device,
        "nod-device",
        "/root/device-node.toml",
        "/run/nod/device.sock",
        "/var/lib/nod-device",
        "/root/device-policy.toml",
    )
    p5_pending = wait_status(
        device,
        "/var/lib/nod-device",
        lambda value: value.get("state") == "pending" and value.get("code"),
        "P5 re-enrollment pending status",
        timeout=30,
    )
    p5_node_id = p5_pending["node_id"]
    pending_devices = coord_devices("pending")
    p5_pending_entry = next(
        entry for entry in pending_devices if entry["node_id"] == p5_node_id
    )
    assert p5_pending_entry["replaces_node_id"] == p2_node_id, p5_pending_entry
    assert p5_pending_entry["hostname"] == "vm-accepted", p5_pending_entry
    assert any(
        entry["node_id"] == p2_node_id for entry in coord_devices("active")
    ), coord_devices("active")
    coord_enrollment(f"device accept {p5_node_id}")
    p5_active = wait_status(
        device,
        "/var/lib/nod-device",
        lambda value: value.get("state") == "active",
        "P5 active status",
        timeout=30,
    )
    assert p5_active["node_id"] == p5_node_id
    revoked = coord_devices("revoked")
    old_revoked = next(entry for entry in revoked if entry["node_id"] == p2_node_id)
    assert old_revoked["replaced_by"] == p5_node_id, old_revoked
    assert any(
        entry["node_id"] == p5_node_id and entry["hostname"] == "vm-accepted"
        for entry in coord_devices("active")
    ), coord_devices("active")
    old_probe = run_json(
        device,
        f"{harness} enrollment-probe --message heartbeat --key-file /root/active-device.key "
        f"--target-ticket '{coord_ticket}' --tenant vm --trust-domain default "
        f"--relay-mode configured --relay-url {relay_url} "
        "--relay-tls-root /root/relay-ca.crt --bind 127.0.0.1",
        timeout=120,
    )
    assert old_probe["ok"] is True, old_probe
    assert old_probe["handshake"] == "refused", old_probe
    assert old_probe["error_code"] == "enrollment.key_revoked", old_probe

    # P6: enrollment alone grants no deployment/capability authority: after an
    # explicit operator trust anchor is added (so the non-anchor/delegation
    # check passes), the active device capability call is refused by the
    # coordinator's default-deny policy. Restarting also checks that the
    # persisted registry keeps the accepted device active.
    stop_unit(coordinator, "nod-coordinator", "/run/nod/coord.sock")
    coordinator_config_anchor = coordinator_config.replace(
        'trust_domain = "default"',
        'trust_domain = "default"'
        + chr(10)
        + 'trust_anchors = ["'
        + p5_node_id
        + '"]',
    )
    assert coordinator_config_anchor != coordinator_config
    write_file(coordinator, "/root/coord-node.toml", coordinator_config_anchor)
    coordinator.succeed(
        "systemd-run --unit=nod-coordinator --collect --setenv=PATH=/run/current-system/sw/bin "
        "--setenv=HOME=/root --setenv=NOD_NODE_CONFIG=/root/coord-node.toml "
        "--setenv=NOD_POLICY=/root/coord-policy.toml --setenv=NOD_STATE_DIR=/var/lib/nod-coord "
        f"{nod} daemon --flake /root/fleet --node-config /root/coord-node.toml "
        "--socket /run/nod/coord.sock --state-dir /var/lib/nod-coord"
    )
    wait_for_socket(coordinator, "/run/nod/coord.sock")
    coord_snapshot = wait_for_daemon(
        coordinator, "/run/nod/coord.sock", "/root/fleet", "coordinator daemon restarted"
    )
    assert any(
        entry["node_id"] == p5_node_id for entry in coord_devices("active")
    ), coord_devices("active")
    coord_transports = coord_snapshot["node_descriptor"]["transports"]
    coord_iroh = [entry for entry in coord_transports if entry["transport"] == "iroh"]
    assert len(coord_iroh) == 1 and coord_iroh[0]["ready"], coord_transports
    coord_ticket = coord_iroh[0]["address"]
    assert ticket_has_relay(coord_ticket), coord_iroh[0]
    capability_probe = run_json(
        device,
        f"{harness} capability-probe --key-file /var/lib/nod-device/private/node.key "
        f"--target-ticket '{coord_ticket}' --tenant vm --trust-domain default "
        f"--relay-mode configured --relay-url {relay_url} "
        "--relay-tls-root /root/relay-ca.crt --bind 127.0.0.1 "
        "--capability exec.probe",
        timeout=120,
    )
    assert capability_probe["ok"] is True, capability_probe
    assert capability_probe["allowed"] is False, capability_probe
    assert capability_probe["error_code"] == "policy.denied", capability_probe

    stop_unit(device, "nod-device", "/run/nod/device.sock")
    coordinator.succeed("systemctl stop nod-coordinator.service || true")
    coordinator.succeed("systemctl stop nod-relay.service || true")
  '';
}
