# Real four-VM rollout-aware peer cache verification over direct Iroh.
#
# Canary (wave 1) serves real /nix/store paths from Tier 0; a cache node
# prefetches closures into the optional bounded Tier 1b peer cache without
# importing them and serves a wave-2 target; a Tier 2 node retains a previous
# generation and eviction fallback closure; coordinator snapshot presence hints
# drive earlier-wave Tier 0 preference and previous-generation rollback (Tier 0
# first, then Tier 2 after GC); Tier 1b enforces a hard quota, deterministic
# eviction, no pins and zero duplicate storage; stock opt-in HTTP stays
# unaffected; direct-only Iroh (no public relays/discovery).
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsBin = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-cache-rollout-flake";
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
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-cache-rollout";

  nodes.canary = mkNode;
  nodes.cache = mkNode;
  nodes.tier2 = mkNode;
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

    def cache_limits():
        return (
            "\n[cache.chunking]\n"
            "min = 4096\n"
            "avg = 8192\n"
            "max = 16384\n"
            "\n[cache.limits]\n"
            "max_nar_bytes = 104857600\n"
            "max_chunk_bytes = 1048576\n"
            "max_chunks = 100000\n"
            "max_manifest_bytes = 1048576\n"
            "max_narinfo_bytes = 1048576\n"
            "max_closure_paths = 1000\n"
            "\n[cache.quota]\n"
            "max_bytes = 1073741824\n"
            "max_manifests = 1000\n"
            "max_chunks = 100000\n"
            "max_pins = 100\n"
        )

    def peer_block(name, node_id, ticket, capability, extra=""):
        return (
            f"[peers.{name}]\n"
            f'node_id = "{node_id}"\n'
            + (f'endpoint = "{ticket}"\n' if ticket else "")
            + f'expected_capabilities = ["{capability}"]\n'
            'namespaces = ["default"]\n'
            "max_concurrent_requests = 4\n"
            + extra
        )

    def write_snapshot_hints(machine, state_root, hints):
        expiry = (
            dt.datetime.now(dt.timezone.utc) + dt.timedelta(minutes=30)
        ).strftime("%Y-%m-%dT%H:%M:%SZ")
        generated = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        snapshot = {
            "schema_version": 1,
            "coordinator_node_id": canary_id,
            "tenant": "vm",
            "trust_domain": "default",
            "generated_at": generated,
            "nodes": [],
            "queue": [],
            "leases": [],
            "audit": {},
            "cache_availability": [
                {
                    "node_id": hint["node_id"],
                    "namespace": "default",
                    "store_path": hint["store_path"],
                    "manifest_hash": "0" * 64,
                    "tier": hint.get("tier", "tier0"),
                    "expires_at": expiry,
                    "capacity_hint": 1024,
                    "authoritative": False,
                    "rollout_wave": hint.get("rollout_wave"),
                    "previous_generation": hint.get("previous_generation", False),
                }
                for hint in hints
            ],
        }
        shared = f"{state_root}/shared"
        machine.succeed(f"install -d -m 2770 {shared}")
        write_file(machine, f"{shared}/coordinator-state.json", json.dumps(snapshot, indent=2))
        machine.succeed(f"chmod 0660 {shared}/coordinator-state.json")

    def start_daemon(machine, unit, config_path, socket):
        machine.succeed(f"systemctl stop {unit} 2>/dev/null || true")
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --flake {flake} --node-config {config_path} "
            f"--socket {socket} --state-dir /var/lib/nod --all --interval 3600 --gate-interval 0"
        )
        machine.wait_until_succeeds(f"test -S {socket}", timeout=90)
        snapshot = wait_for_daemon(machine, socket, f"{unit} daemon")
        return iroh_ticket(snapshot)

    start_all()
    for machine in (canary, cache, tier2, target):
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    canary_ip = global_ip(canary)
    cache_ip = global_ip(cache)
    tier2_ip = global_ip(tier2)
    target_ip = global_ip(target)
    assert canary_ip and cache_ip and tier2_ip and target_ip

    for machine, name in (
        (canary, "canary"),
        (cache, "cache"),
        (tier2, "tier2"),
        (target, "target"),
    ):
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    cache.succeed(
        "head -c 32 /dev/urandom > /root/rollback-node.key && chmod 600 /root/rollback-node.key"
    )
    canary.succeed(
        "nix key generate-secret --key-name rollout-http-1 > /root/cache-signing.key && chmod 600 /root/cache-signing.key"
    )
    canary_id = node_id_for_key(canary, "/root/canary-node.key")
    cache_id = node_id_for_key(cache, "/root/cache-node.key")
    tier2_id = node_id_for_key(tier2, "/root/tier2-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")
    rollback_id = node_id_for_key(cache, "/root/rollback-node.key")

    # Deterministic fixtures with identical store paths where needed across VMs.
    fixture_a = build_fixture(
        canary, "fixture-a", "rollout-fixture-a", "mkdir -p $out; echo 'rollout-A-0123456789abcdef' > $out/data.txt"
    )
    fixture_c = build_fixture(
        canary, "fixture-c", "rollout-fixture-c", "mkdir -p $out; echo 'tier1b-C-0123456789abcdef' > $out/data.txt"
    )
    fixture_e_canary = build_fixture(
        canary, "fixture-e", "rollout-fixture-e", "mkdir -p $out; yes 'rollout-E-payload-0123456789abcdef' | head -n 9 > $out/data.txt"
    )
    fixture_b = build_fixture(
        canary, "fixture-b", "rollout-fixture-b", "mkdir -p $out; yes 'rollout-B-large-0123456789abcdef' | head -n 20 > $out/data.txt"
    )
    fixture_p_canary = build_fixture(
        canary, "fixture-p", "rollout-fixture-p", "mkdir -p $out; echo 'previous-generation-P-0123456789abcdef' > $out/data.txt"
    )
    fixture_f = build_fixture(
        canary, "fixture-f", "rollout-fixture-f", "mkdir -p $out; yes 'oversize-F-0123456789abcdef' | head -n 120 > $out/data.txt"
    )
    fixture_d = build_fixture(
        canary, "fixture-d", "rollout-fixture-d", "mkdir -p $out; echo 'stock-http-D' > $out/data.txt"
    )
    fixture_e_tier2 = build_fixture(
        tier2, "fixture-e", "rollout-fixture-e", "mkdir -p $out; yes 'rollout-E-payload-0123456789abcdef' | head -n 9 > $out/data.txt"
    )
    fixture_p_tier2 = build_fixture(
        tier2, "fixture-p", "rollout-fixture-p", "mkdir -p $out; echo 'previous-generation-P-0123456789abcdef' > $out/data.txt"
    )
    assert fixture_e_canary == fixture_e_tier2, (fixture_e_canary, fixture_e_tier2)
    assert fixture_p_canary == fixture_p_tier2, (fixture_p_canary, fixture_p_tier2)
    for fixture in (fixture_a, fixture_c, fixture_e_canary, fixture_b, fixture_f, fixture_d):
        root_keep(canary, fixture.rsplit("-", 1)[-1], fixture)
        target.succeed(f"test ! -e {fixture}")

    # Tier 2 node: push retained fallback closures (previous generation + E).
    tier2_pushers = (
        peer_block("target", target_id, None, "cache.fetch")
        + peer_block("cache", cache_id, None, "cache.fetch")
        + peer_block("rollback", rollback_id, None, "cache.fetch")
    )
    tier2_config = f"""
    [identity]
    key_path = "/root/tier2-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = ["transport.iroh", "cache.serve", "cache.status", "cache.peers", "cache.fetch"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{tier2_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {tier2_pushers}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"
    """ + cache_limits() + cache_trust_enabled()
    write_file(tier2, "/root/tier2-node.toml", tier2_config)
    for label, fixture in (("p", fixture_p_tier2), ("e", fixture_e_tier2)):
        status, pushed = run_json(
            tier2,
            f"{nod} --json cache push --node-config /root/tier2-node.toml --flake {flake} --path {fixture} --closure",
            timeout=180,
        )
        assert status == 0 and pushed["ok"], pushed

    # Canary (wave 1): Tier 0 local-store serving + opt-in stock HTTP frontend.
    canary_peers = (
        peer_block("cache", cache_id, None, "cache.fetch")
        + peer_block("target", target_id, None, "cache.fetch")
        + peer_block("rollback", rollback_id, None, "cache.fetch")
    )
    canary_config = f"""
    [identity]
    key_path = "/root/canary-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = ["transport.iroh", "store.serve", "cache.status", "cache.push", "cache.verify", "cache.peers", "cache.fetch"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{canary_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {canary_peers}
    [store.serve]
    enabled = true
    namespaces = ["default"]
    max_concurrent_exports = 2
    manifest_cache_entries = 64

    [cache]
    enabled = true
    namespace = "default"
    signing_key_paths = ["/root/cache-signing.key"]
    default_compression = "zstd"
    """ + cache_limits() + cache_trust_enabled() + f"""
    [cache.http]
    enabled = true
    listen = "{canary_ip}:18080"
    read_policy = "public"
    allow_agent_tokens = false
    max_body_bytes = 104857600
    rate_limit_per_sec = 0
    max_concurrent_requests = 16
    staging_ttl_secs = 60
    priority = 40
    """
    canary_push_config = canary_config.replace(
        "[cache.http]\nenabled = true", "[cache.http]\nenabled = false"
    )
    write_file(canary, "/root/canary-node.toml", canary_config)
    write_file(canary, "/root/canary-push.toml", canary_push_config)
    status, pushed = run_json(
        canary,
        f"{nod} --json cache push --node-config /root/canary-push.toml --flake {flake} --path {fixture_d} --closure",
        timeout=180,
    )
    assert status == 0 and pushed["ok"], pushed
    canary_ticket = start_daemon(canary, "nod-roll-canary", "/root/canary-node.toml", "/run/nod-canary.sock")
    canary.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{canary_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    narinfo = canary.succeed(
        f"curl -sS http://{canary_ip}:18080/{fixture_d.rsplit('/', 1)[1][:32]}.narinfo"
    )
    assert fixture_d in narinfo, narinfo

    tier2_ticket = start_daemon(tier2, "nod-roll-tier2", "/root/tier2-node.toml", "/run/nod-tier2.sock")

    # Tier 1b cache node: prefetch C into the bounded peer cache without import.
    cache_peers = (
        peer_block("canary", canary_id, canary_ticket, "store.serve")
        + peer_block("target", target_id, None, "cache.fetch")
    )
    cache_config = f"""
    [identity]
    key_path = "/root/cache-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod"

    [capabilities]
    enabled = ["transport.iroh", "cache.peers", "cache.status", "cache.peer", "cache.prefetch", "cache.fetch", "cache.push"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{cache_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {cache_peers}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.peer]
    enabled = true
    max_bytes = 2200
    namespaces = ["default"]
    ttl_secs = 3600
    max_concurrent_requests = 4
    max_requests_per_sec = 0
    max_bytes_per_sec = 0
    max_manifests = 32
    eviction_policy = "lru"

    [cache.prefetch]
    enabled = true
    namespaces = ["default"]
    allow_store = false
    allow_tier1b = true
    max_paths = 8

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 8
    quarantine_secs = 10
    """ + cache_limits() + cache_trust_enabled()
    write_file(cache, "/root/cache-node.toml", cache_config)
    status, prefetched_c = run_json(
        cache,
        f"{nod} --json cache prefetch --node-config /root/cache-node.toml --flake {flake} --path {fixture_c} --target tier1b",
        timeout=180,
    )
    assert status == 0 and prefetched_c["ok"], prefetched_c
    report_c = prefetched_c["data"]
    assert report_c["target"] == "tier1b" and report_c["chunks_admitted"] > 0, report_c
    assert report_c["imported_paths"] == [], report_c
    cache.succeed(f"test ! -e {fixture_c}")
    cache.succeed(f"test ! -e {fixture_e_canary}")
    cache.succeed(f"test ! -e {fixture_b}")
    peer_cache_files = int(cache.succeed("find /var/lib/nod/shared/cache/peer-cache -type f | wc -l").strip())
    assert peer_cache_files > 0, "Tier 1b cache files were not created"
    status, cache_peers_before = run_json(
        cache,
        f"{nod} --json cache peers --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    tier1b_before = cache_peers_before["data"]["tier1b"]
    assert tier1b_before["enabled"] is True and tier1b_before["manifests"] >= 1, tier1b_before
    assert tier1b_before["used_bytes"] <= tier1b_before["effective_max_bytes"] <= 2200, tier1b_before
    assert "pins" not in tier1b_before, tier1b_before
    assert cache_peers_before["data"]["metrics"]["peer"]["prefetch_runs"] >= 1
    cache_ticket_1 = start_daemon(cache, "nod-roll-cache-1", "/root/cache-node.toml", "/run/nod-cache.sock")

    # Target node: coordinator snapshot presence hint drives earlier-wave Tier 0.
    write_snapshot_hints(
        target,
        "/var/lib/nod-target",
        [{"node_id": canary_id, "store_path": fixture_a, "rollout_wave": 1}],
    )
    target_canary_peer = peer_block("canary", canary_id, canary_ticket, "store.serve")
    target_wave_config = f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {target_canary_peer}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.seeding]
    wave_preference = true
    rollout_wave = 2
    rollback = false
    max_chunks_per_peer = 64
    max_parallel_chunks_per_peer = 4
    publish_availability = true

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 8
    quarantine_secs = 10
    """ + cache_limits() + cache_trust_enabled()
    write_file(target, "/root/target-wave.toml", target_wave_config)
    status, fetched_a = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-wave.toml --flake {flake} --path {fixture_a}",
        timeout=180,
    )
    assert status == 0 and fetched_a["ok"], fetched_a
    data_a = fetched_a["data"]
    assert fixture_a in data_a["imported_paths"], data_a
    assert data_a["sources"][0]["tier"] == "tier0", data_a
    assert data_a["sources"][0]["node_id"] == canary_id, data_a
    status, wave_peers = run_json(
        target,
        f"{nod} --json cache peers --node-config /root/target-wave.toml --flake {flake}",
        timeout=120,
    )
    assert wave_peers["data"]["metrics"]["peer"]["wave_seeding_hits"] > 0, wave_peers
    assert wave_peers["data"]["seeding"]["rollout_wave"] == 2, wave_peers
    assert wave_peers["data"]["seeding"]["wave_seeding_hit_ratio_bps"] == 10000, wave_peers
    assert len(wave_peers["data"]["availability"]) >= 1, wave_peers
    # Target staging returns to zero and no Tier 2 chunk duplication occurred.
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/chunks -type f 2>/dev/null | wc -l").strip()) == 0

    # Target fetches C from the Tier 1b peer without any import on the cache node.
    target_tier1b_config = target_wave_config.replace(
        peer_block("canary", canary_id, canary_ticket, "store.serve"),
        peer_block("cache", cache_id, cache_ticket_1, "cache.peer"),
    ).replace("rollout_wave = 2", "rollout_wave = 3").replace(
        "wave_preference = true", "wave_preference = false"
    )
    write_file(target, "/root/target-tier1b.toml", target_tier1b_config)
    status, fetched_c = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-tier1b.toml --flake {flake} --path {fixture_c}",
        timeout=180,
    )
    assert status == 0 and fetched_c["ok"], fetched_c
    data_c = fetched_c["data"]
    assert fixture_c in data_c["imported_paths"], data_c
    assert data_c["sources"][0]["tier"] == "tier1b", data_c
    assert data_c["sources"][0]["node_id"] == cache_id, data_c
    assert data_c["sources"][0]["chunks"] > 0, data_c
    cache.succeed(f"test ! -e {fixture_c}")
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/chunks -type f 2>/dev/null | wc -l").strip()) == 0
    cache.succeed("systemctl stop nod-roll-cache-1")
    status, cache_peers_after = run_json(
        cache,
        f"{nod} --json cache peers --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    tier1b_served = cache_peers_after["data"]["tier1b"]
    assert tier1b_served["hits"] >= 1, tier1b_served
    assert cache_peers_after["data"]["metrics"]["peer"]["tier1b_served_chunks"] >= data_c["sources"][0]["chunks"], cache_peers_after
    assert int(cache.succeed("find /var/lib/nod/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0

    # Tier 1b quota: prefetch E then larger B (evicts E), oversize F fail-closed.
    for label, fixture in (("e", fixture_e_canary), ("b", fixture_b)):
        status, prefetched = run_json(
            cache,
            f"{nod} --json cache prefetch --node-config /root/cache-node.toml --flake {flake} --path {fixture} --target tier1b",
            timeout=180,
        )
        assert status == 0 and prefetched["ok"], prefetched
    status, failed_f = run_json(
        cache,
        f"{nod} --json cache prefetch --node-config /root/cache-node.toml --flake {flake} --path {fixture_f} --target tier1b",
        timeout=180,
        expect_ok=False,
    )
    assert status != 0, failed_f
    assert "quota" in json.dumps(failed_f).lower(), failed_f
    status, cache_peers_evict = run_json(
        cache,
        f"{nod} --json cache peers --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    tier1b_evict = cache_peers_evict["data"]["tier1b"]
    assert tier1b_evict["evictions"] >= 1, tier1b_evict
    assert tier1b_evict["quota_rejects"] >= 1, tier1b_evict
    assert tier1b_evict["used_bytes"] <= tier1b_evict["effective_max_bytes"] <= 2200, tier1b_evict
    assert "pins" not in tier1b_evict, tier1b_evict
    assert cache_peers_evict["data"]["metrics"]["peer"]["prefetch_failures"] >= 1
    cache.succeed(f"test ! -e {fixture_e_canary}")
    cache.succeed(f"test ! -e {fixture_b}")
    cache_ticket_2 = start_daemon(cache, "nod-roll-cache-2", "/root/cache-node.toml", "/run/nod-cache.sock")

    # Evicted E is served by Tier 2 fallback (new target path, not imported yet).
    target_evict_peers = (
        peer_block("cache", cache_id, cache_ticket_2, "cache.peer")
        + peer_block("tier2", tier2_id, tier2_ticket, "cache.serve")
    )
    target_evict_config = f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {target_evict_peers}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.seeding]
    wave_preference = false
    rollback = false
    publish_availability = true

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 8
    quarantine_secs = 10
    """ + cache_limits() + cache_trust_enabled()
    write_file(target, "/root/target-evict.toml", target_evict_config)
    status, fetched_e = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-evict.toml --flake {flake} --path {fixture_e_canary}",
        timeout=180,
    )
    assert status == 0 and fetched_e["ok"], fetched_e
    data_e = fetched_e["data"]
    assert fixture_e_canary in data_e["imported_paths"], data_e
    assert any(
        source["tier"] == "tier2" and source["node_id"] == tier2_id
        for source in data_e["sources"]
    ), data_e

    # Previous-generation rollback: Tier 0 hint first, then Tier 2 after GC.
    write_snapshot_hints(
        target,
        "/var/lib/nod-target",
        [{"node_id": canary_id, "store_path": fixture_p_canary, "previous_generation": True}],
    )
    rollback_peers_block = (
        peer_block("canary", canary_id, canary_ticket, "store.serve")
        + peer_block("tier2", tier2_id, tier2_ticket, "cache.serve")
    )
    target_rollback_config = f"""
    [identity]
    key_path = "/root/target-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {rollback_peers_block}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.seeding]
    wave_preference = false
    rollback = true
    publish_availability = true

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 8
    quarantine_secs = 10
    """ + cache_limits() + cache_trust_enabled()
    write_file(target, "/root/target-rollback.toml", target_rollback_config)
    status, fetched_p = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-rollback.toml --flake {flake} --path {fixture_p_canary}",
        timeout=180,
    )
    assert status == 0 and fetched_p["ok"], fetched_p
    data_p = fetched_p["data"]
    assert fixture_p_canary in data_p["imported_paths"], data_p
    assert data_p["sources"][0]["tier"] == "tier0", data_p
    assert data_p["sources"][0]["node_id"] == canary_id, data_p
    status, rollback_peers = run_json(
        target,
        f"{nod} --json cache peers --node-config /root/target-rollback.toml --flake {flake}",
        timeout=120,
    )
    assert rollback_peers["data"]["seeding"]["rollback"] is True, rollback_peers
    assert rollback_peers["data"]["metrics"]["peer"]["wave_seeding_hits"] > 0, rollback_peers

    # GC removes previous generation P from the canary; rollback then falls back
    # to Tier 2 from a fresh client state on the cache VM.
    canary.wait_until_succeeds(
        "test $(find /var/lib/nod/shared/cache/tier0-gc-root-leases -mindepth 1 2>/dev/null | wc -l) -eq 0",
        timeout=60,
    )
    canary.succeed("nix-store --gc")
    canary.succeed(f"test ! -e {fixture_p_canary}")
    write_snapshot_hints(
        cache,
        "/var/lib/nod-rollback",
        [{"node_id": canary_id, "store_path": fixture_p_canary, "previous_generation": True}],
    )
    rollback_client_config = f"""
    [identity]
    key_path = "/root/rollback-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-rollback"

    [capabilities]
    enabled = ["transport.iroh", "cache.fetch", "cache.peers", "cache.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{cache_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {rollback_peers_block}
    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.seeding]
    wave_preference = false
    rollback = true
    publish_availability = true

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 8
    quarantine_secs = 10
    """ + cache_limits() + cache_trust_enabled()
    write_file(cache, "/root/rollback-client.toml", rollback_client_config)
    cache.succeed(f"test ! -e {fixture_p_canary}")
    status, fetched_p_fallback = run_json(
        cache,
        f"{nod} --json cache fetch --node-config /root/rollback-client.toml --flake {flake} --path {fixture_p_canary}",
        timeout=180,
    )
    assert status == 0 and fetched_p_fallback["ok"], fetched_p_fallback
    data_pf = fetched_p_fallback["data"]
    assert fixture_p_canary in data_pf["imported_paths"], data_pf
    assert any(
        source["tier"] == "tier2" and source["node_id"] == tier2_id
        for source in data_pf["sources"]
    ), data_pf
    assert int(cache.succeed("find /var/lib/nod-rollback/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(cache.succeed("find /var/lib/nod-rollback/shared/cache/chunks -type f 2>/dev/null | wc -l").strip()) == 0

    # Stock HTTP frontend stays unaffected while peer tiers serve.
    canary.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{canary_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    narinfo_end = canary.succeed(
        f"curl -sS http://{canary_ip}:18080/{fixture_d.rsplit('/', 1)[1][:32]}.narinfo"
    )
    assert fixture_d in narinfo_end, narinfo_end

    # Bounded cleanup: staging and peer-cache temp areas are empty.
    for machine in (canary, cache, tier2, target):
        machine.succeed("systemctl stop nod-roll-canary 2>/dev/null || true")
        machine.succeed("systemctl stop nod-roll-tier2 2>/dev/null || true")
        machine.succeed("systemctl stop nod-roll-cache-1 2>/dev/null || true")
        machine.succeed("systemctl stop nod-roll-cache-2 2>/dev/null || true")
    for machine in (canary, cache, tier2):
        assert int(machine.succeed("find /var/lib/nod/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(cache.succeed("find /var/lib/nod/shared/cache/peer-cache/tmp -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
  '';
}
