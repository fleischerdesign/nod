# Real three-VM policy-gated build-through verification over direct Iroh.
#
# A cache node serves a Tier 2 miss by dispatching `exec.build` over Iroh to an
# explicitly trusted builder (running a real Nix derivation), fetches the
# builder's authorized Tier 0 output, verifies it zero-trust, ingests it into
# Tier 2 and serves a target node's Iroh fetch without importing on the cache
# node. The opt-in stock HTTP frontend stays unaffected and a real stock Nix
# client verifies the server signature. An untrusted/mismatched builder is
# rejected before anything is cached; direct-only Iroh, no relays/SSH.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsBin = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-cache-build-flake";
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
  name = "nod-vm-cache-build";

  nodes.builder = mkNode;
  nodes.cache = mkNode;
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
        return iroh_ticket(snapshot)

    def fixture_nix(name, command, nonce):
        return (
            "derivation {\n"
            f'  name = "{name}";\n'
            '  system = "x86_64-linux";\n'
            f'  builder = "{bash_bin}";\n'
            f'  PATH = "{coreutils_bin}";\n'
            f'  NONCE = "{nonce}";\n'
            f'  args = [ "-c" "{command}" ];\n'
            "}\n"
        )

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

    start_all()
    for machine in (builder, cache, target):
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    builder_ip = global_ip(builder)
    cache_ip = global_ip(cache)
    target_ip = global_ip(target)
    assert builder_ip and cache_ip and target_ip

    for machine, name in ((builder, "builder"), (cache, "cache"), (target, "target")):
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    builder_id = node_id_for_key(builder, "/root/builder-node.key")
    cache_id = node_id_for_key(cache, "/root/cache-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")

    # Cache signing key: generated in private state, 0600.
    cache.succeed("mkdir -p /var/lib/nod/private && chmod 700 /var/lib/nod/private")
    cache.succeed(
        "nix key generate-secret --key-name cache-build-1 > /var/lib/nod/private/cache-signing.key && chmod 600 /var/lib/nod/private/cache-signing.key"
    )
    cache_public = cache.succeed(
        "nix key convert-secret-to-public < /var/lib/nod/private/cache-signing.key"
    ).strip()

    # Two deterministic build-through fixtures: A is built by a trusted builder;
    # D stays unbuilt and is requested against an untrusted/mismatched builder.
    fixture_a_nix = fixture_nix(
        "nod-vm-build-through-a",
        "mkdir -p $out; echo 'built-through-A-0123456789abcdef' > $out/data.txt",
        "a-fixed-nonce-0123456789",
    )
    fixture_d_nix = fixture_nix(
        "nod-vm-build-through-d",
        "mkdir -p $out; echo 'built-through-D-untrusted' > $out/data.txt",
        "d-fixed-nonce-0123456789",
    )
    write_file(builder, "/root/fixture-a.nix", fixture_a_nix)
    write_file(builder, "/root/fixture-d.nix", fixture_d_nix)
    drv_a = builder.succeed("nix-instantiate /root/fixture-a.nix").strip()
    out_a = builder.succeed(f"nix-store --query --outputs {drv_a}").strip()
    drv_d = builder.succeed("nix-instantiate /root/fixture-d.nix").strip()
    out_d = builder.succeed(f"nix-store --query --outputs {drv_d}").strip()
    assert drv_a.endswith(".drv") and out_a.startswith("/nix/store/")
    assert drv_d.endswith(".drv") and out_d.startswith("/nix/store/")
    builder.succeed(f"test ! -e {out_a}")
    builder.succeed(f"test ! -e {out_d}")
    cache.succeed(f"test ! -e {out_a}")
    target.succeed(f"test ! -e {out_a}")

    # Explicit policy on the builder: only the cache node may invoke exec.build.
    write_file(
        builder,
        "/root/builder-policy.toml",
        "version = 1\ndefault = \"deny\"\n"
        "[[rules]]\nid = \"root\"\nactors = [\"user:root\"]\ncapabilities = [\"*\"]\neffect = \"allow\"\n"
        f"[[rules]]\nid = \"cache-build\"\nactors = [\"node:{cache_id}\"]\n"
        "capabilities = [\"exec.build\", \"fleet_plan\"]\neffect = \"allow\"\n",
    )
    builder_enabled = (
        f"[trust]\ntenant = \"vm\"\ntrust_domain = \"default\"\n"
        f"[peers.cache]\nnode_id = \"{cache_id}\"\nnamespaces = [\"default\"]\n"
        "expected_capabilities = [\"cache.fetch\"]\nmax_concurrent_requests = 4\n"
        "\n[cache]\nenabled = true\nnamespace = \"default\"\ndefault_compression = \"zstd\"\n"
        "\n[cache.trust]\nallow_unsigned = true\nrequire_manifest_signature = true\n"
        "require_nix_signatures = false\nrequire_closure_complete = true\n"
        "\n[store.serve]\nenabled = true\nnamespaces = [\"default\"]\n"
        "max_concurrent_exports = 2\nmax_requests_per_sec = 0\nmax_bandwidth_bytes_per_sec = 0\n"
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
    """ + builder_enabled + cache_limits()
    write_file(builder, "/root/builder-node.toml", builder_config)
    builder_ticket = start_daemon(
        builder,
        "nod-build-builder",
        "/root/builder-node.toml",
        "/run/nod-builder.sock",
        "/root/builder-policy.toml",
    )

    # Trusted cache node: policy-gated build-through to the explicit builder.
    cache_config = f"""
    [identity]
    key_path = "/root/cache-node.key"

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
    bind_addr = "{cache_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [peers.target]
    node_id = "{target_id}"
    namespaces = ["default"]
    expected_capabilities = ["cache.fetch"]
    max_concurrent_requests = 4

    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"
    signing_key_paths = ["/var/lib/nod/private/cache-signing.key"]

    [cache.signing]
    primary_key = "cache-build-1"

    [cache.trust]
    trusted_builders = ["{builder_id}"]
    allow_unsigned = true
    require_manifest_signature = true
    require_nix_signatures = false
    require_closure_complete = true

    [cache.build_through]
    enabled = true
    namespaces = ["default"]
    max_concurrent_builds = 1
    max_requests_per_sec = 0
    timeout_secs = 120
    negative_cache_ttl_secs = 30
    negative_cache_max_entries = 32
    recursion_budget = 16
    allowed_derivers = ["{drv_a}"]
    allowed_store_paths = ["{out_a}"]
    min_free_bytes = 0
    sign_outputs = false

    [[cache.build_through.builders]]
    node_id = "{builder_id}"
    endpoint = "{builder_ticket}"
    capabilities = ["exec.build", "store.serve"]
    namespaces = ["default"]
    max_concurrent_builds = 1
    max_requests_per_sec = 0
    timeout_secs = 120

    [cache.http]
    enabled = true
    listen = "{cache_ip}:18080"
    read_policy = "public"
    allow_agent_tokens = false
    max_body_bytes = 104857600
    rate_limit_per_sec = 0
    max_concurrent_requests = 16
    staging_ttl_secs = 60
    priority = 40
    """ + cache_limits()
    write_file(cache, "/root/cache-node.toml", cache_config)
    cache_ticket = start_daemon(
        cache, "nod-build-cache", "/root/cache-node.toml", "/run/nod-cache.sock"
    )

    target_config = f"""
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

    [peers.cache]
    node_id = "{cache_id}"
    endpoint = "{cache_ticket}"
    expected_capabilities = ["cache.serve"]
    namespaces = ["default"]
    max_concurrent_requests = 4

    [cache]
    enabled = true
    namespace = "default"
    default_compression = "zstd"

    [cache.trust]
    allow_unsigned = true
    require_manifest_signature = true
    require_nix_signatures = false
    require_closure_complete = true

    [cache.fetch]
    max_parallel_chunks = 4
    max_parallel_sources = 1
    availability_ttl_secs = 300
    availability_max_entries = 256
    request_timeout_secs = 30
    quarantine_secs = 10
    """ + cache_limits()
    write_file(target, "/root/target-node.toml", target_config)

    # Target cache fetch carries the derivation hint; the cache node's Tier 2
    # miss triggers trusted exec.build, ingests the output into Tier 2, serves
    # the manifest/chunks over Iroh and the target imports it locally.
    status, fetched = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-node.toml --flake {flake} "
        f"--path {out_a} --deriver {drv_a}",
        timeout=240,
    )
    assert status == 0 and fetched["ok"], fetched
    data = fetched["data"]
    assert out_a in data["imported_paths"], data
    assert data["sources"], data
    assert data["sources"][0]["tier"] == "tier2", data
    assert data["sources"][0]["node_id"] == cache_id, data
    assert data["sources"][0]["chunks"] > 0, data
    target.succeed(f"test -e {out_a}/data.txt")
    assert target.succeed(f"cat {out_a}/data.txt").strip() == "built-through-A-0123456789abcdef"
    # Builder realized the derivation; cache node kept the output only in Tier 2.
    builder.succeed(f"test -e {out_a}/data.txt")
    cache.succeed(f"test ! -e {out_a}")
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
    cache_chunks = int(cache.succeed("find /var/lib/nod/shared/cache/chunks -type f | wc -l").strip())
    assert cache_chunks > 0, "built output was not ingested into Tier 2 storage"

    # Stock opt-in HTTP frontend stays unaffected and a real Nix client verifies
    # the server-side cache signature for the built output.
    cache.wait_until_succeeds(
        f"test \"$(curl -s -o /dev/null -w '%{{http_code}}' http://{cache_ip}:18080/nix-cache-info)\" = 200",
        timeout=60,
    )
    narinfo = cache.succeed(
        f"curl -sS http://{cache_ip}:18080/{out_a.rsplit('/', 1)[1][:32]}.narinfo"
    )
    assert f"StorePath: {out_a}" in narinfo, narinfo
    assert "Compression: zstd" in narinfo, narinfo
    assert "Sig: cache-build-1:" in narinfo, narinfo
    cache.succeed(f"test ! -e {out_a}")
    cache.succeed(
        f"nix copy --from 'http://{cache_ip}:18080' --option trusted-public-keys '{cache_public}' {out_a}"
    )
    cache.succeed(f"test -e {out_a}/data.txt")
    assert cache.succeed(f"cat {out_a}/data.txt").strip() == "built-through-A-0123456789abcdef"

    # Stop the cache daemon and inspect persisted build-through metrics via CLI.
    cache.succeed("systemctl stop nod-build-cache")
    status, cache_status = run_json(
        cache,
        f"{nod} --json cache status --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    assert status == 0 and cache_status["ok"], cache_status
    bt = cache_status["data"]["build_through"]
    assert bt["enabled"] is True, bt
    assert bt["metrics"]["builds"] >= 1 and bt["metrics"]["successes"] >= 1, bt
    assert bt["metrics"]["manifests_admitted"] >= 1, bt
    assert bt["metrics"]["chunks_admitted"] >= 1, bt
    assert bt["active_builds"] == 0, bt
    manifests_before = cache_status["data"]["manifests"]

    # Untrusted/mismatched builder identity is refused before caching anything.
    cache_untrusted = (
        cache_config
        .replace(f"allowed_derivers = [\"{drv_a}\"]", f"allowed_derivers = [\"{drv_d}\"]")
        .replace(f"allowed_store_paths = [\"{out_a}\"]", f"allowed_store_paths = [\"{out_d}\"]")
        .replace(
            f"trusted_builders = [\"{builder_id}\"]", f"trusted_builders = [\"{target_id}\"]"
        )
        .replace(f"node_id = \"{builder_id}\"\nendpoint = \"{builder_ticket}\"", f"node_id = \"{target_id}\"\nendpoint = \"{builder_ticket}\"")
    )
    write_file(cache, "/root/cache-untrusted.toml", cache_untrusted)
    cache_ticket_2 = start_daemon(
        cache, "nod-build-cache-untrusted", "/root/cache-untrusted.toml", "/run/nod-cache.sock"
    )
    target_untrusted_config = target_config.replace(cache_ticket, cache_ticket_2)
    write_file(target, "/root/target-untrusted.toml", target_untrusted_config)
    status, failed = run_json(
        target,
        f"{nod} --json cache fetch --node-config /root/target-untrusted.toml --flake {flake} "
        f"--path {out_d} --deriver {drv_d}",
        timeout=180,
        expect_ok=False,
    )
    assert status != 0, failed
    builder.succeed(f"test ! -e {out_d}")
    cache.succeed(f"test ! -e {out_d}")
    cache.succeed("systemctl stop nod-build-cache-untrusted")
    status, untrusted_status = run_json(
        cache,
        f"{nod} --json cache status --node-config /root/cache-untrusted.toml --flake {flake}",
        timeout=120,
    )
    assert status == 0 and untrusted_status["ok"], untrusted_status
    assert untrusted_status["data"]["build_through"]["metrics"]["rejected_untrusted"] >= 1
    assert untrusted_status["data"]["manifests"] == manifests_before

    # Bounded cleanup: staging/temp dirs are empty and daemons are stopped.
    for unit in ("nod-build-builder", "nod-build-cache", "nod-build-cache-untrusted"):
        builder.execute(f"systemctl stop {unit} 2>/dev/null || true")
        cache.execute(f"systemctl stop {unit} 2>/dev/null || true")
    assert int(target.succeed("find /var/lib/nod-target/shared/cache/stage -type f 2>/dev/null | wc -l").strip()) == 0
    assert int(cache.succeed("find /var/lib/nod/shared/cache/tmp -type f 2>/dev/null | wc -l").strip()) == 0
  '';
}
