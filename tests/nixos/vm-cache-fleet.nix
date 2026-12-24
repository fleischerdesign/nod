# Deterministic offline multi-node cache fleet verification (I10c-2).
#
# Four VMs over real /nix/store and Iroh: a trusted builder (`exec.build` +
# `store.serve`), a Tier 2 cache node (policy-gated build-through, prefetch,
# opt-in stock Nix HTTP frontend, pins + closure-aware GC), a target node, and
# a local self-hosted Iroh relay. Exercises direct prefetch before fetch,
# build-through, stock Nix HTTP `nix copy --from` with cache signing key,
# offline cache fallback to Tier 0 builder then reconnect, and a relay-only
# fetch where both endpoints bind loopback so cross-VM direct dialing is
# impossible. No public relays, discovery or SSH.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsBin = "${pkgs.coreutils}/bin";
  irohRelayBin = "${pkgs.iroh-relay}/bin/iroh-relay";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-cache-fleet-flake";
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
  mkNode = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.coreutils
      pkgs.bash
      pkgs.gawk
      pkgs.gnugrep
      pkgs.gnused
      pkgs.curl
      pkgs.openssl
      pkgs.util-linux
      pkgs.iproute2
      pkgs.python3
      pkgs.iroh-relay
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-cache-fleet";

  nodes.builder = mkNode;
  nodes.cache = mkNode;
  nodes.target = mkNode;
  nodes.relay = mkNode;

  testScript = ''
    import base64
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    flake = "${minimalFlake}"
    bash_bin = "${bashBin}"
    coreutils_bin = "${coreutilsBin}"
    iroh_relay = "${irohRelayBin}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=180, expect_ok=True):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        if expect_ok:
            assert status == 0, f"{cmd} failed with {status}: {out}"
        return status, parse_json(out) if out.strip() else None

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

    def iroh_entry(snapshot):
        transports = snapshot["node_descriptor"]["transports"]
        iroh = [entry for entry in transports if entry["transport"] == "iroh"]
        assert len(iroh) == 1 and iroh[0]["ready"], transports
        ticket = iroh[0]["address"]
        assert ticket.startswith("nod-iroh:v1:"), ticket
        return iroh[0]

    def ticket_has_relay(ticket):
        payload = ticket.split("nod-iroh:v1:", 1)[1]
        payload += "=" * ((4 - len(payload) % 4) % 4)
        address = json.loads(base64.urlsafe_b64decode(payload))
        return any("Relay" in entry for entry in address.get("addrs", []))

    def start_daemon(machine, unit, config_path, socket, policy=None):
        machine.succeed(f"systemctl stop {unit} 2>/dev/null || true")
        policy_arg = f"--policy {policy} " if policy else ""
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --flake {flake} --node-config {config_path} {policy_arg}"
            f"--socket {socket} --state-dir /var/lib/nod --all --interval 3600 --gate-interval 0"
        )
        machine.wait_until_succeeds(f"test -S {socket}", timeout=90)
        snapshot = wait_for_daemon(machine, socket, f"{unit} daemon")
        entry = iroh_entry(snapshot)
        if entry.get("relay_mode") == "configured":
            deadline = time.time() + 30
            while not ticket_has_relay(entry["address"]) and time.time() < deadline:
                time.sleep(0.25)
                snapshot = wait_for_daemon(machine, socket, f"{unit} daemon")
                entry = iroh_entry(snapshot)
            assert ticket_has_relay(entry["address"]), entry
        return entry["address"]

    def fixture_nix(name, command):
        return (
            "derivation {\n"
            f'  name = "{name}";\n'
            '  system = "x86_64-linux";\n'
            f'  builder = "{bash_bin}";\n'
            f'  PATH = "{coreutils_bin}";\n'
            f'  args = [ "-c" "{command}" ];\n'
            "}\n"
        )

    def build_fixture(machine, filename, name, command):
        write_file(machine, f"/root/{filename}.nix", fixture_nix(name, command))
        path = machine.succeed(f"nix-build --no-out-link /root/{filename}.nix").strip()
        assert path.startswith("/nix/store/"), path
        return path

    def cache_limits():
        return (
            "\n[cache.chunking]\n"
            "min = 4096\navg = 8192\nmax = 16384\n"
            "\n[cache.limits]\n"
            "max_nar_bytes = 104857600\nmax_chunk_bytes = 1048576\nmax_chunks = 100000\n"
            "max_manifest_bytes = 1048576\nmax_narinfo_bytes = 1048576\nmax_closure_paths = 1000\n"
            "\n[cache.quota]\n"
            "max_bytes = 1073741824\nmax_manifests = 1000\nmax_chunks = 100000\nmax_pins = 100\n"
        )

    def cache_trust(trusted_builders=None):
        text = (
            "\n[cache.trust]\n"
            "allow_unsigned = true\n"
            "require_manifest_signature = true\n"
            "require_nix_signatures = false\n"
            "require_closure_complete = true\n"
        )
        if trusted_builders:
            text += "trusted_builders = [" + ", ".join(f'"{item}"' for item in trusted_builders) + "]\n"
        return text

    def cache_config(
        bind_ip,
        port,
        builder_id,
        builder_ticket,
        relay_url=None,
        relay_roots=None,
        http=False,
    ):
        if relay_url:
            transport = (
                "[transport.iroh]\n"
                "enabled = true\n"
                'relay_mode = "configured"\n'
                f'relay_urls = ["{relay_url}"]\n'
                f'relay_tls_roots = ["{relay_roots}"]\n'
                f'bind_addr = "{bind_ip}"\n'
                "ipv4 = true\nipv6 = false\nport = 0\n"
            )
        else:
            transport = (
                "[transport.iroh]\n"
                "enabled = true\n"
                'relay_mode = "direct_only"\n'
                f'bind_addr = "{bind_ip}"\n'
                "ipv4 = true\nipv6 = false\n"
                f"port = {port}\n"
            )
        http_block = (
            "\n[cache.http]\n"
            "enabled = true\n"
            f'listen = "{bind_ip}:18080"\n'
            'read_policy = "public"\n'
            "allow_agent_tokens = false\n"
            "max_body_bytes = 104857600\n"
            "rate_limit_per_sec = 0\n"
            "max_concurrent_requests = 16\n"
            "staging_ttl_secs = 60\n"
            "priority = 40\n"
            if http
            else "\n[cache.http]\nenabled = false\n"
        )
        return f"""
    [identity]
    key_path = "/root/cache-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = ["transport.iroh", "cache.serve", "cache.status", "cache.peers", "cache.fetch", "cache.push", "cache.gc", "cache.pin", "cache.unpin", "cache.verify", "cache.rebuild", "cache.scrub", "cache.repair", "cache.prefetch"]

    {transport}
    [peers.target]
    node_id = "{target_id}"
    namespaces = ["default"]
    expected_capabilities = ["cache.fetch"]
    max_concurrent_requests = 4

    [peers.builder]
    node_id = "{builder_id}"
    endpoint = "{builder_ticket}"
    namespaces = ["default"]
    expected_capabilities = ["store.serve"]
    max_concurrent_requests = 4

    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"
    signing_key_paths = ["/root/cache-signing.key"]

    [cache.signing]
    primary_key = "cache-fleet-1"

    [cache.prefetch]
    enabled = true
    namespaces = ["default"]
    allow_store = true
    allow_tier1b = false
    max_paths = 8

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 20
    quarantine_secs = 10
    """ + cache_limits() + cache_trust([builder_id, cache_id]) + f"""
    [[cache.build_through.builders]]
    node_id = "{builder_id}"
    endpoint = "{builder_ticket}"
    capabilities = ["exec.build", "store.serve"]
    namespaces = ["default"]
    max_concurrent_builds = 1
    max_requests_per_sec = 0
    timeout_secs = 120

    [cache.build_through]
    enabled = true
    namespaces = ["default"]
    max_concurrent_builds = 1
    max_requests_per_sec = 0
    timeout_secs = 120
    negative_cache_ttl_secs = 30
    negative_cache_max_entries = 32
    recursion_budget = 16
    allowed_derivers = []
    allowed_store_paths = []
    min_free_bytes = 0
    sign_outputs = false
    """ + http_block

    def target_config(cache_ticket, builder_ticket=None, relay_url=None, relay_roots=None):
        if relay_url:
            transport = (
                "[transport.iroh]\n"
                "enabled = true\n"
                'relay_mode = "configured"\n'
                f'relay_urls = ["{relay_url}"]\n'
                f'relay_tls_roots = ["{relay_roots}"]\n'
                'bind_addr = "127.0.0.1"\n'
                "ipv4 = true\nipv6 = false\nport = 0\n"
            )
        else:
            transport = (
                "[transport.iroh]\n"
                "enabled = true\n"
                'relay_mode = "direct_only"\n'
                f'bind_addr = "{target_ip}"\n'
                "ipv4 = true\nipv6 = false\nport = 0\n"
            )
        builder_peer = ""
        if builder_ticket:
            builder_peer = f"""
    [peers.builder]
    node_id = "{builder_id}"
    endpoint = "{builder_ticket}"
    expected_capabilities = ["store.serve"]
    namespaces = ["default"]
    max_concurrent_requests = 4
    """
        return f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    {transport}
    [peers.cache]
    node_id = "{cache_id}"
    endpoint = "{cache_ticket}"
    expected_capabilities = ["cache.serve"]
    namespaces = ["default"]
    max_concurrent_requests = 4
    {builder_peer}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 20
    quarantine_secs = 10
    """ + cache_limits() + cache_trust()

    start_all()
    for machine in (builder, cache, target, relay):
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    builder_ip = global_ip(builder)
    cache_ip = global_ip(cache)
    target_ip = global_ip(target)
    relay_ip = global_ip(relay)
    assert builder_ip and cache_ip and target_ip and relay_ip

    for machine, name in (
        (builder, "builder"),
        (cache, "cache"),
        (target, "target"),
    ):
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    builder_id = node_id_for_key(builder, "/root/builder-node.key")
    cache_id = node_id_for_key(cache, "/root/cache-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")
    cache.succeed(
        "nix key generate-secret --key-name cache-fleet-1 > /root/cache-signing.key && chmod 600 /root/cache-signing.key"
    )
    cache_public = cache.succeed(
        "nix key convert-secret-to-public < /root/cache-signing.key"
    ).strip()

    # Deterministic fixtures: prefetch/relay/offline are built on the builder;
    # build-through stays unbuilt until requested.
    fixture_p = build_fixture(
        builder,
        "fixture-p",
        "nod-fleet-prefetch",
        "mkdir -p $out; echo 'fleet-prefetch-payload-0123456789' > $out/data.txt",
    )
    fixture_reconnect = build_fixture(
        builder,
        "fixture-reconnect",
        "nod-fleet-reconnect",
        "mkdir -p $out; echo 'fleet-reconnect-payload-abcdef0123456789' > $out/data.txt",
    )
    fixture_relay = build_fixture(
        builder,
        "fixture-relay",
        "nod-fleet-relay",
        "mkdir -p $out; echo 'fleet-relay-payload-9876543210fedcba' > $out/data.txt",
    )
    fixture_offline = build_fixture(
        builder,
        "fixture-offline",
        "nod-fleet-offline",
        "mkdir -p $out; echo 'fleet-offline-fallback-0123456789' > $out/data.txt",
    )
    write_file(
        builder,
        "/root/fixture-bt.nix",
        fixture_nix(
            "nod-fleet-build-through",
            "mkdir -p $out; echo 'fleet-build-through-payload-fedcba9876543210' > $out/data.txt",
        ),
    )
    drv_bt = builder.succeed("nix-instantiate /root/fixture-bt.nix").strip()
    out_bt = builder.succeed(f"nix-store --query --outputs {drv_bt}").strip()
    assert drv_bt.endswith(".drv") and out_bt.startswith("/nix/store/"), (drv_bt, out_bt)
    builder.succeed(f"test ! -e {out_bt}")
    cache.succeed(f"test ! -e {out_bt}")
    target.succeed(f"test ! -e {out_bt}")
    target.succeed(f"test ! -e {fixture_p}")
    target.succeed(f"test ! -e {fixture_reconnect}")
    target.succeed(f"test ! -e {fixture_relay}")
    target.succeed(f"test ! -e {fixture_offline}")

    # Local self-hosted relay with manual TLS (no public relays).
    relay.succeed(
        "openssl req -x509 -newkey rsa:2048 -nodes -keyout /root/relay-ca.key "
        "-out /root/relay-ca.crt -days 1 -subj '/CN=nod-vm-fleet-relay-ca' "
        "-addext 'basicConstraints=critical,CA:TRUE' "
        "-addext 'keyUsage=critical,keyCertSign,digitalSignature'"
    )
    relay.succeed(
        "openssl req -newkey rsa:2048 -nodes -keyout /root/relay.key "
        "-out /root/relay.csr -subj '/CN=localhost'"
    )
    relay.succeed(
        "printf 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:%s\\nextendedKeyUsage=serverAuth\\nkeyUsage=critical,digitalSignature,keyEncipherment\\nbasicConstraints=critical,CA:FALSE\\n' "
        f"'{relay_ip}' > /root/relay.ext"
    )
    relay.succeed(
        "openssl x509 -req -in /root/relay.csr -CA /root/relay-ca.crt "
        "-CAkey /root/relay-ca.key -CAcreateserial -out /root/relay.crt "
        "-days 1 -sha256 -extfile /root/relay.ext"
    )
    relay_config = (
        "enable_metrics = false\n"
        'http_bind_addr = "127.0.0.1:18080"\n'
        "[tls]\n"
        'https_bind_addr = "0.0.0.0:3443"\n'
        'cert_mode = "Manual"\n'
        'manual_cert_path = "/root/relay.crt"\n'
        'manual_key_path = "/root/relay.key"\n'
        'hostname = ["localhost"]\n'
    )
    write_file(relay, "/root/relay.toml", relay_config)
    relay.succeed(
        f"systemd-run --unit=nod-fleet-relay --collect --property=Type=simple {iroh_relay} -c /root/relay.toml"
    )
    relay.wait_until_succeeds("ss -ltn | grep -q ':3443'", timeout=30)
    relay_cert = relay.succeed("cat /root/relay-ca.crt")
    cache.succeed(f"cat > /root/relay-ca.crt <<'EOF'\n{relay_cert}\nEOF")
    target.succeed(f"cat > /root/relay-ca.crt <<'EOF'\n{relay_cert}\nEOF")
    relay_url = f"https://{relay_ip}:3443"

    # Builder daemon: explicit exec.build + store.serve with node policy.
    builder_peers = (
        "[trust]\n"
        'tenant = "vm"\n'
        'trust_domain = "default"\n'
        "\n[peers.cache]\n"
        f'node_id = "{cache_id}"\n'
        'namespaces = ["default"]\n'
        'expected_capabilities = ["cache.fetch"]\n'
        "max_concurrent_requests = 4\n"
        "\n[peers.target]\n"
        f'node_id = "{target_id}"\n'
        'namespaces = ["default"]\n'
        'expected_capabilities = ["cache.fetch"]\n'
        "max_concurrent_requests = 4\n"
        "\n[cache]\n"
        "enabled = true\n"
        'namespace = "default"\n'
        'default_compression = "zstd"\n'
        "\n[cache.trust]\n"
        "allow_unsigned = true\n"
        "require_manifest_signature = true\n"
        "require_nix_signatures = false\n"
        "require_closure_complete = true\n"
        "\n[store.serve]\n"
        "enabled = true\n"
        'namespaces = ["default"]\n'
        "max_concurrent_exports = 2\n"
        "max_requests_per_sec = 0\n"
        "max_bandwidth_bytes_per_sec = 0\n"
        "manifest_cache_entries = 64\n"
    )
    builder_config = f"""
    [identity]
    key_path = "/root/builder-node.key"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = ["transport.iroh", "exec.build", "store.serve", "cache.status", "cache.peers"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{builder_ip}"
    ipv4 = true
    ipv6 = false
    port = 0
    """ + builder_peers + cache_limits()
    write_file(builder, "/root/builder-node.toml", builder_config)
    write_file(
        builder,
        "/root/builder-policy.toml",
        'version = 1\ndefault = "deny"\n'
        '[[rules]]\nid = "root"\nactors = ["user:root"]\ncapabilities = ["*"]\neffect = "allow"\n'
        f'[[rules]]\nid = "cache-build"\nactors = ["node:{cache_id}"]\n'
        'capabilities = ["exec.build", "fleet_plan"]\neffect = "allow"\n',
    )
    builder_ticket = start_daemon(
        builder,
        "nod-fleet-builder",
        "/root/builder-node.toml",
        "/run/nod-fleet-builder.sock",
        "/root/builder-policy.toml",
    )

    # Standalone cache operations use a direct config without HTTP; the cache
    # daemon uses the opt-in HTTP frontend and a fixed port for stable tickets.
    cache_prefetch_config = cache_config(cache_ip, 0, builder_id, builder_ticket, http=False)
    write_file(cache, "/root/cache-prefetch.toml", cache_prefetch_config)
    write_file(cache, "/root/cache-cli.toml", cache_prefetch_config)
    cache_node_config = cache_config(cache_ip, 44001, builder_id, builder_ticket, http=True)
    write_file(cache, "/root/cache-node.toml", cache_node_config)
    cache_relay_config = cache_config(
        "127.0.0.1",
        44001,
        builder_id,
        builder_ticket,
        relay_url=relay_url,
        relay_roots="/root/relay-ca.crt",
        http=False,
    )
    write_file(cache, "/root/cache-relay.toml", cache_relay_config)

    # Prefetch before rollout: cache node warms prefetch + relay fixtures from
    # builder Tier 0 into its local store (no target import yet).
    status, prefetched = run_json(
        cache,
        f"{nod} --json cache prefetch --node-config /root/cache-prefetch.toml --flake {flake} "
        f"--path {fixture_p} --path {fixture_reconnect} --path {fixture_relay}",
        timeout=240,
    )
    assert status == 0 and prefetched["ok"], prefetched
    prefetch_data = prefetched["data"]
    assert prefetch_data["target"] == "store", prefetch_data
    imported = set(prefetch_data["imported_paths"])
    assert {fixture_p, fixture_reconnect, fixture_relay}.issubset(imported), prefetch_data
    cache.succeed(f"test -e {fixture_p}/data.txt")
    cache.succeed(f"test -e {fixture_reconnect}/data.txt")
    cache.succeed(f"test -e {fixture_relay}/data.txt")
    assert "fleet-prefetch-payload-0123456789" in cache.succeed(f"cat {fixture_p}/data.txt")
    assert "fleet-reconnect-payload-abcdef0123456789" in cache.succeed(f"cat {fixture_reconnect}/data.txt")
    assert "fleet-relay-payload-9876543210fedcba" in cache.succeed(f"cat {fixture_relay}/data.txt")

    # Start direct cache daemon and fetch the unbuilt derivation through the
    # policy-gated build-through path: target -> cache Tier 2 miss -> trusted
    # builder exec.build -> builder Tier 0 output -> verified Tier 2 ingest.
    cache_ticket_direct = start_daemon(
        cache,
        "nod-fleet-cache-1",
        "/root/cache-node.toml",
        "/run/nod-fleet-cache.sock",
    )
    write_file(
        target,
        "/root/target-cache.toml",
        target_config(cache_ticket_direct),
    )
    status, built = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-cache.toml --flake {flake} "
        f"--path {out_bt} --deriver {drv_bt}",
        timeout=240,
    )
    assert status == 0 and built["ok"], built
    built_data = built["data"]
    assert out_bt in built_data["imported_paths"], built_data
    assert built_data["sources"], built_data
    assert built_data["sources"][0]["tier"] == "tier2", built_data
    assert built_data["sources"][0]["node_id"] == cache_id, built_data
    target.succeed(f"test -e {out_bt}/data.txt")
    assert "fleet-build-through-payload-fedcba9876543210" in target.succeed(f"cat {out_bt}/data.txt")
    builder.succeed(f"test -e {out_bt}/data.txt")
    cache.succeed(f"test ! -e {out_bt}")
    cache.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{cache_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    cache.succeed("systemctl stop nod-fleet-cache-1")
    status, cache_status = run_json(
        cache,
        f"{nod} --json cache status --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    assert status == 0 and cache_status["ok"], cache_status
    bt = cache_status["data"]["build_through"]
    assert bt["enabled"] is True and bt["metrics"]["successes"] >= 1, bt
    assert bt["metrics"]["manifests_admitted"] >= 1, bt

    # Build local GC fixtures on the cache node (closure root -> base).
    gc_base = build_fixture(
        cache,
        "gc-base",
        "nod-fleet-gc-base",
        "mkdir -p $out; echo 'gc-base-payload-0123456789' > $out/data.txt",
    )
    gc_root_expr = (
        "let\n"
        f'  base = builtins.storePath "{gc_base}";\n'
        "in derivation {\n"
        '  name = "nod-fleet-gc-root";\n'
        '  system = "x86_64-linux";\n'
        f'  builder = "{bash_bin}";\n'
        f'  PATH = "{coreutils_bin}";\n'
        "  BASE = base;\n"
        '  args = [ "-c" "mkdir -p $out; ln -s $BASE $out/base; echo gc-root-payload-0123456789 > $out/data.txt" ];\n'
        "}\n"
    )
    write_file(cache, "/root/gc-root.nix", gc_root_expr)
    gc_root = cache.succeed("nix-build --no-out-link /root/gc-root.nix").strip()
    assert gc_base in cache.succeed(f"nix-store --query --references {gc_root}").split(), gc_root
    cache.succeed(f"test ! -e {out_bt}")

    # Standalone push into Tier 2 (http disabled config), pins + closure-aware GC.
    status, pushed = run_json(
        cache,
        f"{nod} --json cache push --node-config /root/cache-cli.toml --flake {flake} "
        f"--path {fixture_p} --path {fixture_reconnect} --path {fixture_relay} --path {gc_root} --closure",
        timeout=240,
    )
    assert status == 0 and pushed["ok"], pushed
    pushed_paths = {entry["store_path"] for entry in pushed["data"]["pushes"]}
    assert {fixture_p, fixture_reconnect, fixture_relay, gc_root}.issubset(pushed_paths), pushed
    for path in (gc_root, fixture_p, fixture_reconnect, fixture_relay):
        status, pin = run_json(
            cache,
            f"{nod} --json cache pin --node-config /root/cache-cli.toml --flake {flake} --path {path} "
            + "--owner fleet --ttl-secs 3600",
            timeout=120,
        )
        assert status == 0 and pin["ok"] and len(pin["data"]["pins"]) == 1, pin
    status, gc_plan = run_json(
        cache,
        f"{nod} --json cache gc --dry-run --grace-secs 0 --node-config /root/cache-cli.toml --flake {flake}",
        timeout=120,
    )
    assert status == 0 and gc_plan["ok"] and gc_plan["data"]["executed"] is False, gc_plan
    retained = {entry["store_path"] for entry in gc_plan["data"]["plan"]["retained"]}
    assert {gc_root, gc_base, fixture_p, fixture_reconnect, fixture_relay}.issubset(retained), retained
    status, gc_exec = run_json(
        cache,
        f"{nod} --json cache gc --grace-secs 0 --node-config /root/cache-cli.toml --flake {flake}",
        timeout=120,
    )
    assert status == 0 and gc_exec["ok"] and gc_exec["data"]["executed"] is True, gc_exec
    assert gc_exec["data"]["manifests_removed"] == 1, gc_exec
    status, after_gc = run_json(
        cache,
        f"{nod} --json cache status --node-config /root/cache-cli.toml --flake {flake}",
        timeout=120,
    )
    assert after_gc["data"]["manifests"] == 5, after_gc
    status, verify = run_json(
        cache,
        f"{nod} --json cache verify --node-config /root/cache-cli.toml --flake {flake}",
        timeout=180,
    )
    assert verify["ok"] and verify["data"]["ok"] is True, verify
    status, scrub = run_json(
        cache,
        f"{nod} --json cache scrub --node-config /root/cache-cli.toml --flake {flake}",
        timeout=180,
    )
    assert scrub["ok"] and scrub["data"]["ok"] is True, scrub

    # Restart direct cache daemon; stock Nix over HTTP verifies the cache
    # signing key; target fetches prefetched fixture over Iroh (Tier 2).
    cache_ticket_direct_2 = start_daemon(
        cache,
        "nod-fleet-cache-2",
        "/root/cache-node.toml",
        "/run/nod-fleet-cache.sock",
    )
    cache.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{cache_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    narinfo = cache.succeed(
        f"curl -sS http://{cache_ip}:18080/{fixture_p.rsplit('/', 1)[1][:32]}.narinfo"
    )
    assert fixture_p in narinfo and "Sig: cache-fleet-1:" in narinfo, narinfo
    target.succeed(
        f"nix copy --from 'http://{cache_ip}:18080' --option trusted-public-keys '{cache_public}' {gc_root} {gc_base}"
    )
    target.succeed(f"test -e {gc_root}/data.txt")
    target.succeed(f"test -e {gc_base}/data.txt")
    write_file(target, "/root/target-cache.toml", target_config(cache_ticket_direct_2))
    status, fetched_p = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-cache.toml --flake {flake} --path {fixture_p}",
        timeout=180,
    )
    assert status == 0 and fetched_p["ok"], fetched_p
    assert fixture_p in fetched_p["data"]["imported_paths"], fetched_p
    assert fetched_p["data"]["sources"][0]["tier"] == "tier2", fetched_p
    assert fetched_p["data"]["sources"][0]["node_id"] == cache_id, fetched_p
    target.succeed(f"test -e {fixture_p}/data.txt")

    # Offline cache node: a cache-only client fails closed with an unreachable
    # fallback metric; adding the builder Tier 0 peer then fetches the closure.
    cache.succeed("systemctl stop nod-fleet-cache-2")
    status, offline_error = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-cache.toml --flake {flake} --path {fixture_offline}",
        timeout=180,
        expect_ok=False,
    )
    assert status != 0 and offline_error and offline_error["ok"] is False, offline_error
    write_file(
        target,
        "/root/target-fallback.toml",
        target_config(cache_ticket_direct_2, builder_ticket=builder_ticket),
    )
    status, fallback = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-fallback.toml --flake {flake} --path {fixture_offline}",
        timeout=180,
    )
    assert status == 0 and fallback["ok"], fallback
    assert fixture_offline in fallback["data"]["imported_paths"], fallback
    assert any(
        source["tier"] == "tier0" and source["node_id"] == builder_id
        for source in fallback["data"]["sources"]
    ), fallback
    status, fallback_peers = run_json(
        target,
        f"{nod} --json cache peers --node-config /root/target-fallback.toml --flake {flake}",
        timeout=120,
    )
    assert fallback_peers["data"]["metrics"]["peer"]["peer_fallbacks"] >= 1, fallback_peers
    fallback_reasons = fallback_peers["data"]["metrics"]["peer"]["fallback_reasons"]
    assert sum(fallback_reasons.values()) >= 1, fallback_reasons
    target.succeed(f"test -e {fixture_offline}/data.txt")

    cache_ticket_direct_3 = start_daemon(
        cache,
        "nod-fleet-cache-3",
        "/root/cache-node.toml",
        "/run/nod-fleet-cache.sock",
    )
    write_file(target, "/root/target-cache.toml", target_config(cache_ticket_direct_3))
    status, reconnected = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-cache.toml --flake {flake} --path {fixture_reconnect}",
        timeout=180,
    )
    assert status == 0 and reconnected["ok"], reconnected
    assert fixture_reconnect in reconnected["data"]["imported_paths"], reconnected
    assert reconnected["data"]["sources"][0]["tier"] == "tier2", reconnected

    # Relay-only phase: both endpoints bind loopback and use the local relay;
    # cross-VM direct dialing is impossible. Target fetches relay fixture from
    # cache Tier 2 through the configured local relay.
    cache.succeed("systemctl stop nod-fleet-cache-3")
    cache_ticket_relay = start_daemon(
        cache,
        "nod-fleet-cache-relay",
        "/root/cache-relay.toml",
        "/run/nod-fleet-cache.sock",
    )
    write_file(
        target,
        "/root/target-relay.toml",
        target_config(
            cache_ticket_relay,
            relay_url=relay_url,
            relay_roots="/root/relay-ca.crt",
        ),
    )
    status, relayed = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-relay.toml --flake {flake} --path {fixture_relay}",
        timeout=240,
    )
    assert status == 0 and relayed["ok"], relayed
    assert relayed["data"]["sources"][0]["tier"] == "tier2", relayed
    assert relayed["data"]["sources"][0]["node_id"] == cache_id, relayed
    target.succeed(f"test -e {fixture_relay}/data.txt")
    assert "fleet-relay-payload-9876543210fedcba" in target.succeed(f"cat {fixture_relay}/data.txt")

    # Bounded cleanup: staging/temp dirs are empty and all units are stopped.
    for unit in ("nod-fleet-cache-relay", "nod-fleet-builder", "nod-fleet-relay"):
        for machine in (builder, cache, relay):
            machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
    assert int(cache.succeed("find /var/lib/nod/shared/cache/tmp -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
  '';
}
