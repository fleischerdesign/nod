# Real three-VM peer cache verification over direct Iroh.
#
# Real: source and peer NixOS VMs serve existing /nix/store paths on demand
# (Tier 0, zero persistent chunk duplication), target fetches closures and
# imports them into its own store; an active Tier 0 export keeps a temporary
# GC-root lease alive across `nix-store --gc`; a corrupt Tier 2 peer cache is
# rejected and the target falls back to the explicit upstream HTTP cache; an
# explicitly trusted peer without a namespace grant is default-denied; the
# opt-in stock Nix HTTP frontend on the source node keeps working alongside
# peer serving.
# Offline/deterministic: direct-only Iroh, local VM network, no public relays
# or substituters.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsBin = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-cache-peer-flake";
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
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-cache-peer";

  nodes.source = mkNode;
  nodes.peer = mkNode;
  nodes.target = mkNode;

  testScript = ''
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    flake = "${minimalFlake}"
    bash_bin = "${bashBin}"
    coreutils_bin = "${coreutilsBin}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=180):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        assert status == 0, f"{cmd} failed with {status}: {out}"
        return parse_json(out)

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

    def wait_for_daemon(machine, socket, label, timeout=90):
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

    def root_keep(machine, label, path):
        machine.succeed(f"nix-store --add-root /root/keep-{label} -r {path}")

    def cache_trust_enabled():
        return (
            "\n[cache.trust]\n"
            "allow_unsigned = true\n"
            "require_manifest_signature = true\n"
            "require_nix_signatures = false\n"
            "require_closure_complete = true\n"
        )

    start_all()
    for machine in (source, peer, target):
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    source_ip = global_ip(source)
    peer_ip = global_ip(peer)
    target_ip = global_ip(target)
    assert source_ip and peer_ip and target_ip, (source_ip, peer_ip, target_ip)

    # Node identities and a Nix cache signing key for the stock HTTP frontend.
    source.succeed("head -c 32 /dev/urandom > /root/source-node.key && chmod 600 /root/source-node.key")
    peer.succeed("head -c 32 /dev/urandom > /root/peer-node.key && chmod 600 /root/peer-node.key")
    target.succeed("head -c 32 /dev/urandom > /root/target-node.key && chmod 600 /root/target-node.key")
    target.succeed("head -c 32 /dev/urandom > /root/denied-node.key && chmod 600 /root/denied-node.key")
    source.succeed(
        "nix key generate-secret --key-name source-http-1 > /root/cache-signing.key && chmod 600 /root/cache-signing.key"
    )
    cache_public = source.succeed(
        "nix key convert-secret-to-public < /root/cache-signing.key"
    ).strip()
    source_id = node_id_for_key(source, "/root/source-node.key")
    peer_id = node_id_for_key(peer, "/root/peer-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")
    denied_id = node_id_for_key(target, "/root/denied-node.key")

    # Deterministic fixtures exist with identical store paths on source and peer.
    command_a = (
        "mkdir -p $out; yes 'nod-cache-peer-payload-A-0123456789abcdef0123456789' "
        "| head -n 131072 > $out/data.txt"
    )
    fixture_a = build_fixture(source, "fixture-a", "nod-cache-peer-a", command_a)
    fixture_a_peer = build_fixture(peer, "fixture-a", "nod-cache-peer-a", command_a)
    assert fixture_a == fixture_a_peer, (fixture_a, fixture_a_peer)
    fixture_b = build_fixture(source, "fixture-b", "nod-cache-peer-b", "mkdir -p $out; echo fallback-fixture-B > $out/data.txt")
    fixture_b_peer = build_fixture(peer, "fixture-b", "nod-cache-peer-b", "mkdir -p $out; echo fallback-fixture-B > $out/data.txt")
    assert fixture_b == fixture_b_peer, (fixture_b, fixture_b_peer)
    fixture_c = build_fixture(source, "fixture-c", "nod-cache-peer-c", "mkdir -p $out; echo corrupt-fixture-C > $out/data.txt")
    fixture_c_peer = build_fixture(peer, "fixture-c", "nod-cache-peer-c", "mkdir -p $out; echo corrupt-fixture-C > $out/data.txt")
    assert fixture_c == fixture_c_peer, (fixture_c, fixture_c_peer)
    fixture_d = build_fixture(source, "fixture-d", "nod-cache-peer-http", "mkdir -p $out; echo stock-http-fixture-D > $out/data.txt")
    for path in (fixture_a, fixture_b, fixture_c):
        target.succeed(f"test ! -e {path}")

    # Keep B/C (and A on peer) rooted across source GC; A on source stays
    # unrooted except for Tier 0's temporary lease during transfer.
    root_keep(source, "b", fixture_b)
    root_keep(source, "c", fixture_c)
    root_keep(peer, "a", fixture_a)
    root_keep(peer, "b", fixture_b)
    root_keep(peer, "c", fixture_c)

    source_config = f"""
    [identity]
    key_path = "/root/source-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = [
    "transport.iroh",
    "store.serve",
    "cache.serve",
    "cache.status",
    "cache.push",
    "cache.verify",
    "cache.gc",
    "cache.pin",
    "cache.unpin",
    "cache.export",
    "cache.delete",
    "cache.rebuild",
    "cache.fetch",
    "cache.peers",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{source_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [peers.target]
    node_id = "{target_id}"
    expected_capabilities = ["cache.fetch"]
    namespaces = ["default"]

    [peers.peer]
    node_id = "{peer_id}"
    expected_capabilities = ["cache.fetch"]

    [peers.denied]
    node_id = "{denied_id}"
    expected_capabilities = ["cache.fetch"]

    [store.serve]
    enabled = true
    namespaces = ["default"]
    max_concurrent_exports = 2
    max_requests_per_sec = 0
    max_bandwidth_bytes_per_sec = 524288
    manifest_cache_entries = 64

    [cache]
    enabled = true
    namespace = "default"
    signing_key_paths = ["/root/cache-signing.key"]
    default_compression = "zstd"

    [cache.chunking]
    min = 4096
    avg = 8192
    max = 16384

    [cache.quota]
    max_bytes = 1073741824
    max_manifests = 1000
    max_chunks = 100000
    max_pins = 100

    [cache.limits]
    max_nar_bytes = 104857600
    max_chunk_bytes = 1048576
    max_chunks = 100000
    max_manifest_bytes = 1048576
    max_narinfo_bytes = 1048576
    max_closure_paths = 1000

    [cache.http]
    enabled = true
    listen = "{source_ip}:18080"
    read_policy = "public"
    allow_agent_tokens = false
    max_body_bytes = 104857600
    rate_limit_per_sec = 0
    max_concurrent_requests = 16
    staging_ttl_secs = 60
    priority = 40
    """ + cache_trust_enabled()

    peer_config = f"""
    [identity]
    key_path = "/root/peer-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = [
    "transport.iroh",
    "store.serve",
    "cache.serve",
    "cache.status",
    "cache.push",
    "cache.verify",
    "cache.gc",
    "cache.pin",
    "cache.unpin",
    "cache.export",
    "cache.delete",
    "cache.rebuild",
    "cache.fetch",
    "cache.peers",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{peer_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [peers.target]
    node_id = "{target_id}"
    expected_capabilities = ["cache.fetch"]
    namespaces = ["default"]

    [store.serve]
    enabled = true
    namespaces = ["default"]
    max_concurrent_exports = 2
    max_requests_per_sec = 0
    max_bandwidth_bytes_per_sec = 0
    manifest_cache_entries = 64

    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.chunking]
    min = 4096
    avg = 8192
    max = 16384

    [cache.quota]
    max_bytes = 1073741824
    max_manifests = 1000
    max_chunks = 100000
    max_pins = 100

    [cache.limits]
    max_nar_bytes = 104857600
    max_chunk_bytes = 1048576
    max_chunks = 100000
    max_manifest_bytes = 1048576
    max_narinfo_bytes = 1048576
    max_closure_paths = 1000
    """ + cache_trust_enabled()

    source_push_config = source_config.replace(
        "[cache.http]\nenabled = true", "[cache.http]\nenabled = false"
    )
    source.succeed(f"cat > /root/source-node.toml <<'EOF'\n{source_config}\nEOF")
    source.succeed(f"cat > /root/source-push.toml <<'EOF'\n{source_push_config}\nEOF")
    peer.succeed(f"cat > /root/peer-node.toml <<'EOF'\n{peer_config}\nEOF")

    # Seed the stock HTTP cache with D through the CLI before the daemon binds
    # the listener.
    pushed = run_json(
        source,
        f"{nod} --json cache push --node-config /root/source-push.toml --flake {flake} --path {fixture_d} --closure",
        timeout=180,
    )
    assert pushed["ok"], pushed
    pushed_c_source = run_json(
        source,
        f"{nod} --json cache push --node-config /root/source-push.toml --flake {flake} --path {fixture_c} --closure",
        timeout=180,
    )
    assert pushed_c_source["ok"], pushed_c_source
    pushed_c_peer = run_json(
        peer,
        f"{nod} --json cache push --node-config /root/peer-node.toml --flake {flake} --path {fixture_c} --closure",
        timeout=180,
    )
    assert pushed_c_peer["ok"], pushed_c_peer
    # Corrupt the peer's retained Tier 2 chunk objects; manifests stay valid.
    peer.succeed("find /var/lib/nod/shared/cache/chunks -type f -exec truncate -s 0 {} +")

    source.succeed(
        "systemd-run --unit=nod-cp-source --collect "
        "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
        f"{nod} daemon --flake {flake} --node-config /root/source-node.toml "
        "--socket /run/nod-source.sock --state-dir /var/lib/nod"
    )
    source.wait_until_succeeds("test -S /run/nod-source.sock", timeout=60)
    source_snapshot = wait_for_daemon(source, "/run/nod-source.sock", "source daemon")
    source_ticket = iroh_ticket(source_snapshot)

    source.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{source_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    cache_info = source.succeed(f"curl -sS http://{source_ip}:18080/nix-cache-info")
    assert "StoreDir: /nix/store" in cache_info, cache_info

    peer.succeed(
        "systemd-run --unit=nod-cp-peer --collect "
        "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
        f"{nod} daemon --flake {flake} --node-config /root/peer-node.toml "
        "--socket /run/nod-peer.sock --state-dir /var/lib/nod"
    )
    peer.wait_until_succeeds("test -S /run/nod-peer.sock", timeout=60)
    peer_snapshot = wait_for_daemon(peer, "/run/nod-peer.sock", "peer daemon")
    peer_ticket = iroh_ticket(peer_snapshot)

    # The slow Tier 0 fetch holds an export open across `nix-store --gc`; GC
    # and parallel-VM gate load can delay chunk streaming well past a 5s
    # per-chunk timeout and even the 30s product default. Use 60s here so the
    # test remains deterministic under full-gate load without changing product
    # timeouts or assertions.
    def target_config_text(peers_text, upstream_text="", request_timeout_secs=60):
        return f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{source_id}", "{peer_id}"]

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0
    """ + peers_text + f"""
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.chunking]
    min = 4096
    avg = 8192
    max = 16384

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 2
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = {request_timeout_secs}
    quarantine_secs = 30
    """ + cache_trust_enabled() + upstream_text

    source_peer = f"""
    [peers.source]
    node_id = "{source_id}"
    endpoint = "{source_ticket}"
    expected_capabilities = ["store.serve"]
    namespaces = ["default"]
    max_concurrent_requests = 4
    """
    peer_peer = f"""
    [peers.peer]
    node_id = "{peer_id}"
    endpoint = "{peer_ticket}"
    expected_capabilities = ["store.serve"]
    namespaces = ["default"]
    max_concurrent_requests = 4
    """
    peer_tier2 = f"""
    [peers.peer]
    node_id = "{peer_id}"
    endpoint = "{peer_ticket}"
    expected_capabilities = ["cache.serve"]
    namespaces = ["default"]
    max_concurrent_requests = 4
    """
    upstream_source = f"""
    [[cache.upstream_http_caches]]
    base_url = "http://{source_ip}:18080"
    timeout_secs = 5
    """
    write_file(target, "/root/target-source.toml", target_config_text(source_peer))
    write_file(target, "/root/target-both.toml", target_config_text(source_peer + peer_peer))
    write_file(
        target,
        "/root/target-corrupt.toml",
        target_config_text(peer_tier2, upstream_source),
    )

    denied_config = f"""
    [identity]
    key_path = "/root/denied-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-denied"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [peers.source]
    node_id = "{source_id}"
    endpoint = "{source_ticket}"
    expected_capabilities = ["store.serve"]
    namespaces = ["default"]

    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.chunking]
    min = 4096
    avg = 8192
    max = 16384

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 2
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 5
    quarantine_secs = 30
    """ + cache_trust_enabled()
    write_file(target, "/root/denied-node.toml", denied_config)

    # The stock HTTP frontend still serves a stock Nix client while Tier 0
    # peer serving is enabled.
    target.succeed(
        f"nix copy --from 'http://{source_ip}:18080' --option require-sigs false {fixture_d}"
    )
    assert target.succeed(f"cat {fixture_d}/data.txt").strip() == "stock-http-fixture-D"

    # Snapshot source cache chunks created by the HTTP push; Tier 0 serving
    # must not add persistent chunk files.
    source_chunks_before = source.succeed(
        "find /var/lib/nod/shared/cache/chunks -type f | sort"
    )

    # Start a slow Tier 0 fetch of A from source in the background, observe
    # the temporary GC-root lease, run Nix GC during the active export, and
    # prove the path survives and the fetch completes.
    target.succeed("rm -f /root/fetch-a.json /root/fetch-a.err /root/fetch-a.rc")
    target.succeed(
        f"nohup bash -c '{nod} --json cache fetch --node-config /root/target-source.toml "
        f"--flake {flake} --path {fixture_a} > /root/fetch-a.json 2> /root/fetch-a.err; "
        "echo $? > /root/fetch-a.rc' >/dev/null 2>&1 &"
    )
    deadline = time.time() + 45
    observed_lease = False
    while time.time() < deadline:
        rc_ready = target.succeed("test -f /root/fetch-a.rc && echo yes || echo no").strip()
        assert rc_ready != "yes", "Tier 0 fetch finished before the GC-root lease was observed"
        leases = source.succeed(
            "find /var/lib/nod/shared/cache/tier0-gc-root-leases -type l 2>/dev/null | wc -l || true"
        ).strip()
        if int(leases) > 0:
            time.sleep(0.5)
            leases2 = source.succeed(
                "find /var/lib/nod/shared/cache/tier0-gc-root-leases -type l 2>/dev/null | wc -l || true"
            ).strip()
            if int(leases2) > 0:
                observed_lease = True
                break
        time.sleep(0.05)
    assert observed_lease, "Tier 0 export did not hold a temporary GC-root lease"

    source.succeed("nix-store --gc")
    assert source.succeed(f"test -e {fixture_a} && echo alive || echo gone").strip() == "alive"

    deadline = time.time() + 90
    while time.time() < deadline:
        if target.succeed("test -f /root/fetch-a.rc && echo yes || echo no").strip() == "yes":
            break
        time.sleep(0.25)
    else:
        raise AssertionError(
            "background Tier 0 fetch timed out: "
            + target.succeed("cat /root/fetch-a.err 2>/dev/null || true")
        )
    assert target.succeed("cat /root/fetch-a.rc").strip() == "0", (
        target.succeed("cat /root/fetch-a.err 2>/dev/null || true")
        + target.succeed("cat /root/fetch-a.json 2>/dev/null || true")
    )
    report_a = parse_json(target.succeed("cat /root/fetch-a.json"))
    assert report_a["ok"], report_a
    data_a = report_a["data"]
    assert fixture_a in data_a["imported_paths"], data_a
    assert data_a["chunks_fetched"] > 0, data_a
    assert data_a["staging_bytes_reclaimed"] > 0, data_a
    assert len(data_a["sources"]) == 1, data_a
    assert data_a["sources"][0]["tier"] == "tier0", data_a
    assert data_a["sources"][0]["node_id"] == source_id, data_a
    target.succeed(f"test -e {fixture_a}/data.txt")
    first_line = target.succeed(f"head -n 1 {fixture_a}/data.txt").strip()
    assert first_line == "nod-cache-peer-payload-A-0123456789abcdef0123456789", first_line
    assert data_a["gc_root"], data_a
    target.succeed(f"test -L {data_a['gc_root']}")

    # Lease released, staging returns to zero, and no duplicate chunks appeared.
    assert source.succeed(
        "find /var/lib/nod/shared/cache/tier0-gc-root-leases -mindepth 1 2>/dev/null | wc -l || true"
    ).strip() == "0"
    assert source.succeed(
        "find /var/lib/nod/shared/cache/stage -type f | wc -l"
    ).strip() == "0"
    assert target.succeed(
        "find /var/lib/nod/shared/cache/stage -type f | wc -l"
    ).strip() == "0"
    assert target.succeed(
        "find /var/lib/nod/shared/cache/chunks -type f | wc -l"
    ).strip() == "0"
    assert source.succeed(
        "find /var/lib/nod/shared/cache/chunks -type f | sort"
    ) == source_chunks_before

    # The lease is gone: a later GC on source can collect A while the target's
    # persistent import root keeps its copy alive across target GC.
    source.succeed("nix-store --gc")
    source.succeed(f"test ! -e {fixture_a}")
    target.succeed("nix-store --gc")
    target.succeed(f"test -e {fixture_a}/data.txt")

    # Repeating the fetch skips the local store without contacting the peer.
    replay = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-source.toml --flake {flake} --path {fixture_a}",
        timeout=120,
    )
    assert replay["ok"], replay
    assert replay["data"]["already_present"] is True, replay
    assert replay["data"]["chunks_fetched"] == 0, replay
    assert replay["data"]["local_store_skips"] >= 1, replay

    # The peer serves a valid Tier 2 manifest but corrupt cached chunk objects;
    # target rejects the failed source and falls back to the explicit upstream
    # HTTP cache (the source node's stock binary-cache frontend).
    fetched_c = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-corrupt.toml --flake {flake} --path {fixture_c}",
        timeout=180,
    )
    assert fetched_c["ok"], fetched_c
    report_c = fetched_c["data"]
    assert fixture_c in report_c["imported_paths"], report_c
    assert len(report_c["sources"]) == 1, report_c
    assert report_c["sources"][0]["tier"] == "upstream", report_c
    assert report_c["sources"][0]["node_id"] is None, report_c
    assert target.succeed(f"cat {fixture_c}/data.txt").strip() == "corrupt-fixture-C"

    # A trusted peer without a namespace grant is default-denied.
    status, out = target.execute(
        f"{nod} --json cache fetch --node-config /root/denied-node.toml --flake {flake} --path {fixture_b}",
        timeout=dt.timedelta(seconds=120),
    )
    assert status != 0, out
    lowered = out.lower()
    assert (
        "unauthorized" in lowered
        or '"kind":"auth"' in lowered
        or "not authorized" in lowered
        or "auth." in lowered
    ), out
    target.succeed(f"test ! -e {fixture_b}")

    # Target peer/fetch metrics and CLI report include the fallback and local
    # store skip counters; staging stays at zero.
    peers_report = run_json(
        target,
        f"{nod} --json cache peers --node-config /root/target-both.toml --flake {flake}",
        timeout=120,
    )
    assert peers_report["ok"], peers_report
    peers_data = peers_report["data"]
    assert {entry["name"] for entry in peers_data["peers"]} == {"source", "peer"}, peers_data
    for entry in peers_data["peers"]:
        assert entry["tiers"] == ["tier0"], entry
        assert entry["namespaces"] == ["default"], entry
        assert entry["available"] is True, entry
    assert peers_data["tier0"]["enabled"] is False, peers_data
    assert peers_data["staging"]["used_bytes"] == 0, peers_data
    metrics = peers_data["metrics"]["peer"]
    assert metrics["fetches"] >= 2, metrics
    assert metrics["local_store_skips"] >= 1, metrics
    assert metrics["source_tier0_chunks"] >= 1, metrics
    assert metrics["peer_failures"] >= 1, metrics
    assert metrics["peer_fallbacks"] >= 1, metrics
    assert metrics["upstream_http_requests"] >= 1, metrics
    assert metrics["source_upstream_chunks"] >= 1, metrics

    # Stock HTTP still serves while peer serving is active.
    source.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{source_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    narinfo = source.succeed(
        f"curl -sS http://{source_ip}:18080/{fixture_d.rsplit('/', 1)[1][:32]}.narinfo"
    )
    assert "StorePath:" in narinfo and fixture_d in narinfo, narinfo

    # Stop the daemons and inspect the peer/source served counters through the
    # persisted index.
    source.succeed("systemctl stop nod-cp-source")
    peer.succeed("systemctl stop nod-cp-peer")
    source_peers = run_json(
        source,
        f"{nod} --json cache peers --node-config /root/source-node.toml --flake {flake}",
        timeout=120,
    )
    peer_peers = run_json(
        peer,
        f"{nod} --json cache peers --node-config /root/peer-node.toml --flake {flake}",
        timeout=120,
    )
    assert source_peers["ok"] and peer_peers["ok"], (source_peers, peer_peers)
    source_metrics = source_peers["data"]["metrics"]["peer"]
    peer_metrics = peer_peers["data"]["metrics"]["peer"]
    assert source_peers["data"]["tier0"]["enabled"] is True, source_peers
    assert peer_peers["data"]["tier0"]["enabled"] is True, peer_peers
    assert source_metrics["tier0_served_chunks"] >= 1, source_metrics
    assert peer_metrics["peer_chunk_requests"] >= 1, peer_metrics
    assert source_peers["data"]["staging"]["used_bytes"] == 0, source_peers
    assert peer_peers["data"]["staging"]["used_bytes"] == 0, peer_peers
    assert source_peers["data"]["peers"][0]["namespaces"] == ["default"], source_peers
  '';
}
