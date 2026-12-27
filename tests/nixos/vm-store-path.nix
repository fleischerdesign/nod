# Real four-VM core store-path distribution verification over direct-only Iroh.
#
# Nodes: source/controller (serves signed closures), builder (serves a closure
# and is corrupted for failover), peer (earlier-wave replica source) and target
# (pulls, imports, GCs and re-serves). Cache is disabled and artifacts are
# disabled except for the explicit tiny-artifact-limit scale proof proving
# store closures never use artifact blobs. Offline/deterministic: no public
# relays, no SSH, no substituters; local VM network only.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsPath = "${pkgs.coreutils}/bin";
  pythonBin = "${pkgs.python3}/bin/python3";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-store-path-flake";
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
      pkgs.python3
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
    # The corrupt-source scenario mutates a built fixture store path after
    # publication; keep the VM overlay store writable instead of the NixOS
    # default read-only bind (test-only; nod never mutates store paths).
    boot.nixStoreMountOpts = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-store-path";

  nodes.source = mkNode "source";
  nodes.builder = mkNode "builder";
  nodes.peer = mkNode "peer";
  nodes.target = mkNode "target";

  testScript = ''
    import datetime as dt
    import hashlib
    import json
    import time

    nod = "${nodBin}"
    flake = "${minimalFlake}"
    bash_bin = "${bashBin}"
    coreutils_path = "${coreutilsPath}"
    python_bin = "${pythonBin}"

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

    def start_daemon(machine, unit, config_path, socket, state_dir):
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
        machine.execute(f"systemctl reset-failed {unit} 2>/dev/null || true")
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --node-config {config_path} --flake {flake} "
            f"--socket {socket} --state-dir {state_dir}"
        )
        machine.wait_until_succeeds(f"test -S {socket}", timeout=90)
        return wait_for_daemon(machine, socket, f"{unit} daemon running")

    def daemon_snapshot(machine, socket):
        _, value = run_json(
            machine,
            f"{nod} --json daemon status --socket {socket} --flake {flake}",
            timeout=60,
        )
        return value["data"]["snapshot"]

    def store_metrics(snapshot):
        return snapshot.get("metrics", {}).get("store_distribution", {})

    def metric_totals(snapshot):
        metrics = store_metrics(snapshot)
        return (
            int(metrics.get("served_requests", 0)),
            int(metrics.get("served_bytes", 0)),
        )

    def sign_paths(machine, key_file, paths):
        quoted = " ".join(paths)
        machine.succeed(
            f"for p in {quoted}; do nix store sign --key-file {key_file} \"$p\" >/dev/null; done"
        )

    fixture_template = """let
      base = derivation {
        name = "nod-vm-sp-base";
        system = "x86_64-linux";
        builder = "__BASH__";
        PATH = "__COREUTILS__";
        args = [ "-c" "mkdir -p $out; printf 'base-vm-data\\n' > $out/base.txt" ];
      };
      mk = tag: payload: derivation {
        name = "nod-vm-sp-''${tag}";
        system = "x86_64-linux";
        builder = "__BASH__";
        PATH = "__COREUTILS__";
        BASE = "''${base}";
        PAYLOAD = payload;
        args = [ "-c" "mkdir -p $out; ln -s $BASE $out/base; cat $BASE/base.txt > $out/from-base.txt; printf '%s\\n' $PAYLOAD > $out/data.txt" ];
      };
      large = derivation {
        name = "nod-vm-sp-large";
        system = "x86_64-linux";
        builder = "__BASH__";
        PATH = "__COREUTILS__";
        BASE = "''${base}";
        args = [ "-c" "mkdir -p $out; ln -s $BASE $out/base; cat $BASE/base.txt > $out/from-base.txt; head -c 200000 /dev/zero | tr '\\0' 'A' > $out/large.bin" ];
      };
    in {
      inherit base;
      v1 = mk "v1" "one";
      v2 = mk "v2" "two";
      v3 = mk "v3" "three";
      v4 = mk "v4" "four";
      v5 = mk "v5" "five";
      v6 = mk "v6" "six";
      v7 = mk "v7" "seven";
      v8 = mk "v8" "eight";
      v9 = mk "v9" "nine";
      v10 = mk "v10" "ten";
      vLarge = large;
    }
    """
    fixture_nix = fixture_template.replace("__BASH__", bash_bin).replace(
        "__COREUTILS__", coreutils_path
    )

    def build(machine, attr):
        return machine.succeed(f"nix-build --no-out-link /root/fixture.nix -A {attr}").strip()

    def pull_command(config_path, root, sources, idempotency_key=None):
        source_args = " ".join(
            f"--source '{node_id}={ticket}'" for node_id, ticket in sources
        )
        key_arg = (
            f" --idempotency-key '{idempotency_key}'" if idempotency_key else ""
        )
        return (
            f"{nod} --json store pull --node-config {config_path} --flake {flake} "
            f"--root {root} {source_args}{key_arg}"
        )

    def full_config(
        name,
        key_path,
        ip,
        node_ids,
        serve_paths,
        trusted_nix_keys=None,
        revoked_nix_keys=None,
        artifacts=None,
        grant_ids=None,
        serve_enabled=True,
        require_nix_signatures=None,
    ):
        key_entries = ", ".join(f'"{item}"' for item in (trusted_nix_keys or []))
        revoked_entries = ", ".join(f'"{item}"' for item in (revoked_nix_keys or []))
        trusted_toml = ", ".join(f'"{item}"' for item in node_ids)
        serve_toml = ", ".join(f'"{item}"' for item in serve_paths)
        anchors = ", ".join(f'"{item}"' for item in node_ids)
        peers = ""
        for index, peer_id in enumerate(grant_ids or []):
            peers += (
                f'\n[peers.grant-{index}]\nnode_id = "{peer_id}"\nstore_serve = true\n'
            )
        artifacts_block = ""
        if artifacts is not None:
            artifacts_block = (
                f"\n[artifacts]\nenabled = {str(artifacts.get('enabled', False)).lower()}\n"
                f"max_blob_bytes = {artifacts.get('max_blob_bytes', 1024)}\n"
            )
        require_signatures = (
            bool(trusted_nix_keys)
            if require_nix_signatures is None
            else require_nix_signatures
        )
        return f"""
    [identity]
    key_path = "{key_path}"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = [{anchors}]

    [state]
    root = "/var/lib/nod-{name}"

    [capabilities]
    enabled = ["transport.iroh", "store.serve", "store.pull"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    {artifacts_block}

    [store.trust]
    trusted_nodes = [{trusted_toml}]
    trusted_nix_keys = [{key_entries}]
    revoked_nix_keys = [{revoked_entries}]
    require_nix_signatures = {str(require_signatures).lower()}

    [store.serve]
    enabled = {str(serve_enabled).lower()}
    serve_paths = [{serve_toml}]
    {peers}

    [store.staging]
    min_free_bytes = 0
    """

    start_all()
    machines = [source, builder, peer, target]
    for machine in machines:
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )

    source_ip = global_ip(source)
    builder_ip = global_ip(builder)
    peer_ip = global_ip(peer)
    target_ip = global_ip(target)
    assert all([source_ip, builder_ip, peer_ip, target_ip])

    for machine, name in [
        (source, "source"),
        (builder, "builder"),
        (peer, "peer"),
        (target, "target"),
    ]:
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
        write_file(machine, "/root/fixture.nix", fixture_nix)

    source_id = node_id_for_key(source, "/root/source-node.key")
    builder_id = node_id_for_key(builder, "/root/builder-node.key")
    peer_id = node_id_for_key(peer, "/root/peer-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")
    all_ids = [source_id, builder_id, peer_id, target_id]

    # Real Nix signing keys: A on source, B on peer, C on builder.
    source.succeed("nix key generate-secret --key-name source-key > /root/nix-key-source")
    peer.succeed("nix key generate-secret --key-name peer-key > /root/nix-key-peer")
    builder.succeed("nix key generate-secret --key-name builder-key > /root/nix-key-builder")
    key_source = source.succeed("nix key convert-secret-to-public < /root/nix-key-source").strip()
    key_peer = peer.succeed("nix key convert-secret-to-public < /root/nix-key-peer").strip()
    key_builder = builder.succeed(
        "nix key convert-secret-to-public < /root/nix-key-builder"
    ).strip()
    target_keys = [key_source, key_peer, key_builder]

    # Build deterministic fixtures identically on source and peer; builder
    # builds the corrupt-failover fixture; target builds the path-conflict and
    # target-restart fixtures.
    source_paths = {}
    peer_paths = {}
    for attr in ["base", "v1", "v2", "v4", "v5", "v6", "v7", "v8", "v9", "v10", "vLarge"]:
        source_paths[attr] = build(source, attr)
    for attr in ["base", "v1", "v2", "v4", "v5", "v9", "vLarge"]:
        peer_paths[attr] = build(peer, attr)
    for attr in ["base", "v9"]:
        assert build(builder, attr) == source_paths[attr]
    for attr in ["base", "v1", "v2", "v4", "v5", "v9", "vLarge"]:
        assert source_paths[attr] == peer_paths[attr], (attr, source_paths[attr], peer_paths[attr])
    base = source_paths["base"]
    v1, v2, v4, v5, v6, v7, v8, v9, v10, vLarge = (
        source_paths[key]
        for key in ["v1", "v2", "v4", "v5", "v6", "v7", "v8", "v9", "v10", "vLarge"]
    )
    # Sign each node's custom paths with its own Nix key.
    sign_paths(
        source,
        "/root/nix-key-source",
        [base, v1, v2, v4, v5, v6, v7, v8, v9, v10, vLarge],
    )
    sign_paths(peer, "/root/nix-key-peer", [base, v1, v2, v4, v5, v9, vLarge])
    sign_paths(builder, "/root/nix-key-builder", [base, v9])

    # Source/peer/builder configs: store serving enabled with static published
    # roots; explicit peer grants for every other node. Cache and artifacts are
    # absent (defaults disabled).
    # v5 is deliberately not published on source: published roots are
    # GC-anchored, so an unpublished path is the one a source GC may collect.
    source_serve = [v1, v2, v4, v6, v7, v8, v9, v10, vLarge]
    peer_serve = [v1, v2, v4, v5, v9, vLarge]
    builder_serve = [v9]
    source_cfg_text = full_config(
        "source",
        "/root/source-node.key",
        source_ip,
        all_ids,
        source_serve,
        grant_ids=[builder_id, peer_id, target_id],
    )
    peer_cfg_text = full_config(
        "peer",
        "/root/peer-node.key",
        peer_ip,
        all_ids,
        peer_serve,
        grant_ids=[source_id, builder_id, target_id],
    )
    builder_cfg_text = full_config(
        "builder",
        "/root/builder-node.key",
        builder_ip,
        all_ids,
        builder_serve,
        grant_ids=[source_id, peer_id, target_id],
    )
    write_file(source, "/root/source.toml", source_cfg_text)
    write_file(peer, "/root/peer.toml", peer_cfg_text)
    write_file(builder, "/root/builder.toml", builder_cfg_text)

    source_snapshot = start_daemon(
        source,
        "nod-source",
        "/root/source.toml",
        "/run/nod-source.sock",
        "/var/lib/nod-source",
    )
    source_ticket = iroh_ticket(source_snapshot)
    peer_snapshot = start_daemon(
        peer,
        "nod-peer",
        "/root/peer.toml",
        "/run/nod-peer.sock",
        "/var/lib/nod-peer",
    )
    peer_ticket = iroh_ticket(peer_snapshot)
    builder_snapshot = start_daemon(
        builder,
        "nod-builder",
        "/root/builder.toml",
        "/run/nod-builder.sock",
        "/var/lib/nod-builder",
    )
    builder_ticket = iroh_ticket(builder_snapshot)

    # Target CLI configuration variants: base trusted key set, deny/revoked
    # key tests, and the tiny-artifact-limit scale config.
    target_cfg = full_config(
        "target",
        "/root/target-node.key",
        target_ip,
        all_ids,
        [v1, v2, v4, v5, v6, v7, v8, v9, vLarge],
        trusted_nix_keys=target_keys,
        grant_ids=[source_id, builder_id, peer_id],
        serve_enabled=False,
    )
    target_deny_cfg = full_config(
        "target-deny",
        "/root/target-node.key",
        target_ip,
        all_ids,
        [],
        trusted_nix_keys=[],
        require_nix_signatures=True,
        serve_enabled=False,
    )
    target_revoked_cfg = full_config(
        "target-revoked",
        "/root/target-node.key",
        target_ip,
        all_ids,
        [],
        trusted_nix_keys=[key_source],
        revoked_nix_keys=["source-key"],
        require_nix_signatures=True,
        serve_enabled=False,
    )
    target_scale_cfg = full_config(
        "target-scale",
        "/root/target-node.key",
        target_ip,
        all_ids,
        [],
        trusted_nix_keys=target_keys,
        artifacts={"enabled": True, "max_blob_bytes": 1024},
        serve_enabled=False,
    )
    write_file(target, "/root/target.toml", target_cfg)
    write_file(target, "/root/target-deny.toml", target_deny_cfg)
    write_file(target, "/root/target-revoked.toml", target_revoked_cfg)
    write_file(target, "/root/target-scale.toml", target_scale_cfg)

    # 1. Cold pull over store-path-v1: source daemon serves two paths; target
    #    imports path-by-path, creates persistent GC root and leaves no cache/
    #    artifact state. Metrics prove only missing path NARs were exported.
    before_requests, before_bytes = metric_totals(
        daemon_snapshot(source, "/run/nod-source.sock")
    )
    _, cold = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v1,
            [(source_id, source_ticket)],
            "store-cold-v1",
        ),
        timeout=180,
    )
    cold_report = cold["data"]
    assert cold_report["root"] == v1
    assert cold_report["paths_total"] == 2, cold_report
    assert cold_report["paths_missing"] == 2, cold_report
    assert cold_report["paths_imported"] == 2, cold_report
    assert cold_report["paths_already_present"] == 0, cold_report
    assert cold_report["bytes_downloaded"] == cold_report["bytes_missing"]
    after_snapshot = daemon_snapshot(source, "/run/nod-source.sock")
    after_requests, after_bytes = metric_totals(after_snapshot)
    assert after_requests - before_requests == cold_report["paths_missing"], (
        after_requests,
        before_requests,
        cold_report,
    )
    assert after_bytes - before_bytes == cold_report["bytes_downloaded"], (
        after_bytes,
        before_bytes,
        cold_report,
    )
    target.succeed(f"test -e {base} && test -e {v1}/data.txt")
    assert target.execute("test ! -e /var/lib/nod-target/shared/artifacts")[0] == 0
    assert target.execute("test ! -e /var/lib/nod-target/shared/cache")[0] == 0
    assert source.execute("test ! -e /var/lib/nod-source/shared/artifacts")[0] == 0
    root_dir = "/var/lib/nod-target/shared/store/roots"
    assert target.succeed(f"find {root_dir} -name '*.root' | wc -l").strip() != "0"
    target.succeed("test -z \"$(find /var/lib/nod-target/shared/store/tmp -type f 2>/dev/null)\"")

    # 2. Delta pull: v2 shares base; only v2's manifest/chunks are exported.
    before_requests, before_bytes = metric_totals(
        daemon_snapshot(source, "/run/nod-source.sock")
    )
    _, delta = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v2,
            [(source_id, source_ticket)],
            "store-delta-v2",
        ),
        timeout=180,
    )
    delta_report = delta["data"]
    assert delta_report["paths_total"] == 2
    assert delta_report["paths_already_present"] == 1
    assert delta_report["paths_missing"] == 1
    assert delta_report["paths_imported"] == 1
    after_snapshot = daemon_snapshot(source, "/run/nod-source.sock")
    after_requests, after_bytes = metric_totals(after_snapshot)
    assert after_requests - before_requests == 1, (after_requests, before_requests, delta_report)
    assert after_bytes - before_bytes == delta_report["bytes_downloaded"], delta_report
    target.succeed(f"test -e {v2}/data.txt")

    # 3. Trust and revocation denial: unsigned/revoked trust policies reject
    #    before import; allow policy imports the same signed path.
    status, denied = run_json(
        target,
        pull_command(
            "/root/target-deny.toml",
            v6,
            [(source_id, source_ticket)],
        ),
        timeout=180,
        expect_ok=False,
    )
    assert status != 0, denied
    assert "store.trust" in json.dumps(denied), denied
    assert target.execute(f"test ! -e {v6}")[0] == 0
    status, revoked = run_json(
        target,
        pull_command(
            "/root/target-revoked.toml",
            v6,
            [(source_id, source_ticket)],
        ),
        timeout=180,
        expect_ok=False,
    )
    assert status != 0, revoked
    assert "store.trust" in json.dumps(revoked), revoked
    assert target.execute(f"test ! -e {v6}")[0] == 0
    _, allowed = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v6,
            [(source_id, source_ticket)],
            "store-trust-allow-v6",
        ),
        timeout=180,
    )
    assert allowed["data"]["paths_total"] == 2, allowed["data"]
    assert allowed["data"]["paths_already_present"] == 1, allowed["data"]
    assert allowed["data"]["paths_imported"] == 1, allowed["data"]
    target.succeed(f"test -e {v6}/data.txt")

    # 4. Source offline then restart/resume: typed offline failure, no partial
    #    activation/import, then a fresh daemon ticket serves the closure.
    source.succeed("systemctl stop nod-source")
    status, offline = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v7,
            [(source_id, source_ticket)],
            "store-offline-v7",
        ),
        timeout=120,
        expect_ok=False,
    )
    assert status != 0, offline
    assert "store.unavailable" in json.dumps(offline) or "store.timeout" in json.dumps(offline), offline
    assert target.execute(f"test ! -e {v7}")[0] == 0
    restarted_source = start_daemon(
        source,
        "nod-source",
        "/root/source.toml",
        "/run/nod-source.sock",
        "/var/lib/nod-source",
    )
    source_ticket = iroh_ticket(restarted_source)
    _, resumed = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v7,
            [(source_id, source_ticket)],
        ),
        timeout=180,
    )
    assert resumed["data"]["paths_total"] == 2, resumed["data"]
    assert resumed["data"]["paths_already_present"] == 1, resumed["data"]
    assert resumed["data"]["paths_imported"] == 1, resumed["data"]
    target.succeed(f"test -e {v7}/data.txt")

    # 5. Real GC on source: v5 is not published/anchored on source and is
    #    collected; target falls back to the trusted earlier-wave peer serving
    #    the same closure digest. Published and manually rooted fixtures stay.
    for keep in [base, v2, v4, v6, v7, v8, v9, v10, vLarge]:
        source.succeed(f"nix-store --add-root /root/keep-{hashlib.sha256(keep.encode()).hexdigest()[:8]} -r {keep} >/dev/null")
    source.succeed("nix-store --gc >/dev/null")
    # v1 is a static published root on source and must stay anchored; v5 is
    # unpublished on source and is collected.
    assert source.execute(f"test -e {v1}")[0] == 0, "source GC must preserve published v1"
    assert source.execute(f"test ! -e {v5}")[0] == 0, "source GC should collect unpublished v5"
    _, fallback = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v5,
            [(source_id, source_ticket), (peer_id, peer_ticket)],
            "store-gc-fallback-v5",
        ),
        timeout=180,
    )
    fallback_report = fallback["data"]
    assert fallback_report["source_node_id"] == peer_id, fallback_report
    assert fallback_report["paths_missing"] == 1, fallback_report
    assert fallback_report["paths_imported"] == 1, fallback_report
    target.succeed(f"test -e {v5}/data.txt")

    # 6. Corrupt source failover: builder's v9 store path is mutated after
    #    publication (real Nix export hash mismatch); target quarantines it and
    #    falls back to peer.
    builder.succeed(f"chmod u+w {v9} {v9}/data.txt && printf 'corrupted\\n' > {v9}/data.txt")
    _, corrupt_fallback = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v9,
            [(builder_id, builder_ticket), (peer_id, peer_ticket)],
            "store-corrupt-fallback-v9",
        ),
        timeout=180,
    )
    corrupt_report = corrupt_fallback["data"]
    assert corrupt_report["source_node_id"] == peer_id, corrupt_report
    assert corrupt_report["paths_missing"] == 1, corrupt_report
    assert corrupt_report["paths_imported"] == 1, corrupt_report
    assert target.succeed(f"cat {v9}/data.txt").strip() == "nine", "peer content restored"
    assert source.execute("test ! -e /var/lib/nod-source/shared/cache")[0] == 0

    # 7. Target restart: target builds and serves v3 via its daemon; restart
    #    reloads the published root and builder pulls it delta-free over Iroh.
    v3 = build(target, "v3")
    target_daemon_cfg = full_config(
        "target-daemon",
        "/root/target-node.key",
        target_ip,
        all_ids,
        [v3],
        grant_ids=[builder_id, source_id, peer_id],
    )
    write_file(target, "/root/target-daemon.toml", target_daemon_cfg)
    target_snapshot = start_daemon(
        target,
        "nod-target",
        "/root/target-daemon.toml",
        "/run/nod-target.sock",
        "/var/lib/nod-target-daemon",
    )
    target_ticket = iroh_ticket(target_snapshot)
    assert store_metrics(daemon_snapshot(target, "/run/nod-target.sock")).get("publications", 0) >= 1
    target.succeed("systemctl stop nod-target")
    target_snapshot = start_daemon(
        target,
        "nod-target",
        "/root/target-daemon.toml",
        "/run/nod-target.sock",
        "/var/lib/nod-target-daemon",
    )
    target_ticket = iroh_ticket(target_snapshot)
    assert store_metrics(daemon_snapshot(target, "/run/nod-target.sock")).get("publications", 0) >= 1
    builder_client_cfg = full_config(
        "builder-client",
        "/root/builder-node.key",
        builder_ip,
        all_ids,
        [],
        trusted_nix_keys=[],
        grant_ids=[],
        serve_enabled=False,
    )
    write_file(builder, "/root/builder-client.toml", builder_client_cfg)
    _, target_restart_pull = run_json(
        builder,
        pull_command(
            "/root/builder-client.toml",
            v3,
            [(target_id, target_ticket)],
            "store-target-restart-v3",
        ),
        timeout=180,
    )
    assert target_restart_pull["data"]["source_node_id"] == target_id
    builder.succeed(f"test -e {v3}/data.txt")
    target.succeed("systemctl stop nod-target")

    # 8. Path conflict: target has a local store path whose store-DB NAR
    #    metadata differs from the verified closure entry; pull fails typed
    #    before download and never overwrites the local path.
    for attr in ["base", "v8"]:
        assert build(target, attr) == source_paths[attr]
    db_script = r"""
    import sys
    path = sys.argv[1]
    lines = sys.stdin.read().splitlines()
    for index, line in enumerate(lines):
        if line == path:
            lines[index + 1] = "0" * 64
            lines[index + 2] = "999"
            break
    sys.stdout.write("\n".join(lines) + "\n")
    """
    write_file(target, "/root/modify_db.py", db_script)
    target.succeed(
        f"nix-store --dump-db | {python_bin} /root/modify_db.py {v8} > /root/db.modified"
    )
    target.succeed("nix-store --load-db < /root/db.modified")
    before_requests, before_bytes = metric_totals(
        daemon_snapshot(source, "/run/nod-source.sock")
    )
    status, conflict = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v8,
            [(source_id, source_ticket)],
        ),
        timeout=180,
        expect_ok=False,
    )
    assert status != 0, conflict
    assert "store.path.conflict" in json.dumps(conflict), conflict
    after_requests, after_bytes = metric_totals(daemon_snapshot(source, "/run/nod-source.sock"))
    assert after_requests == before_requests and after_bytes == before_bytes
    assert target.succeed(f"cat {v8}/data.txt").strip() == "eight"

    # 9. Scale proof: a >1 KiB closure transfers path-by-path while artifacts
    #    are configured with a 1 KiB blob limit (enabled=true) and remains
    #    unused; serving metrics equal only the missing path NAR bytes.
    before_scale = daemon_snapshot(source, "/run/nod-source.sock")
    before_requests, before_bytes = metric_totals(before_scale)
    _, scaled = run_json(
        target,
        pull_command(
            "/root/target-scale.toml",
            vLarge,
            [(source_id, source_ticket)],
            "store-scale-large",
        ),
        timeout=240,
    )
    scale_report = scaled["data"]
    assert scale_report["bytes_downloaded"] > 1024, scale_report
    assert scale_report["bytes_downloaded"] == scale_report["bytes_missing"], scale_report
    after_scale = daemon_snapshot(source, "/run/nod-source.sock")
    after_requests, after_bytes = metric_totals(after_scale)
    assert after_requests - before_requests == scale_report["paths_missing"], (
        after_requests,
        before_requests,
        scale_report,
    )
    assert after_bytes - before_bytes == scale_report["bytes_downloaded"], scale_report
    assert target.execute("test ! -e /var/lib/nod-target-scale/shared/artifacts")[0] == 0
    assert target.execute("test ! -e /var/lib/nod-target-scale/shared/cache")[0] == 0
    target.succeed(f"test -e {vLarge}/large.bin")

    # 10. Concurrent pulls of one fresh closure with the same state/lock root:
    #     both processes complete, the path imports once and staging cleans.
    concurrent_cfg = full_config(
        "concurrent",
        "/root/target-node.key",
        target_ip,
        all_ids,
        [],
        trusted_nix_keys=target_keys,
        serve_enabled=False,
    )
    write_file(target, "/root/target-concurrent.toml", concurrent_cfg)
    cmd_a = pull_command("/root/target-concurrent.toml", v4, [(source_id, source_ticket)]) + " > /root/pull-a.json 2>&1"
    cmd_b = pull_command("/root/target-concurrent.toml", v4, [(source_id, source_ticket)]) + " > /root/pull-b.json 2>&1"
    before_requests, _ = metric_totals(daemon_snapshot(source, "/run/nod-source.sock"))
    target.succeed(f"({cmd_a}) & ({cmd_b}) & wait")
    _, pulled_a = run_json(target, "cat /root/pull-a.json")
    _, pulled_b = run_json(target, "cat /root/pull-b.json")
    assert pulled_a["ok"] is True and pulled_b["ok"] is True
    assert pulled_a["data"]["paths_total"] == 2
    assert pulled_b["data"]["paths_total"] == 2
    assert (
        pulled_a["data"]["paths_imported"] + pulled_b["data"]["paths_imported"] == 1
    ), (pulled_a["data"], pulled_b["data"])
    after_requests, _ = metric_totals(daemon_snapshot(source, "/run/nod-source.sock"))
    assert after_requests - before_requests == 1, (after_requests, before_requests)
    target.succeed(f"test -e {v4}/data.txt")
    assert target.succeed("find /var/lib/nod-concurrent/shared/store/tmp -type f 2>/dev/null | wc -l").strip() == "0"

    # 11. Rollback previous closure partly GC'd on target: remove v1 persistent
    #     root, real Nix GC collects v1 while v2 keeps shared base; delta pull
    #     of v1 restores only the missing root.
    v1_root_name = hashlib.sha256(v1.encode()).hexdigest() + ".root"
    target.succeed(f"rm -f /var/lib/nod-target/shared/store/roots/{v1_root_name}")
    target.succeed("nix-store --gc >/dev/null")
    assert target.execute(f"test ! -e {v1}")[0] == 0, "target GC should collect unrooted v1"
    assert target.execute(f"test -e {base}")[0] == 0, "v2 closure keeps shared base"
    before_requests, before_bytes = metric_totals(daemon_snapshot(source, "/run/nod-source.sock"))
    _, rollback = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v1,
            [(source_id, source_ticket)],
            "store-rollback-v1",
        ),
        timeout=180,
    )
    rollback_report = rollback["data"]
    assert rollback_report["paths_already_present"] == 1, rollback_report
    assert rollback_report["paths_missing"] == 1, rollback_report
    assert rollback_report["paths_imported"] == 1, rollback_report
    after_requests, after_bytes = metric_totals(daemon_snapshot(source, "/run/nod-source.sock"))
    assert after_requests - before_requests == 1
    assert after_bytes - before_bytes == rollback_report["bytes_downloaded"]
    target.succeed(f"test -e {v1}/data.txt")

    # 12. Strict config rejection: removed artifact Nix fields and removed
    #     store.serve namespace fields fail config parsing before any work.
    bad_artifact = target_cfg + '\n[artifacts]\nnix_store_root = "/nix/store"\n'
    bad_serve = target_cfg.replace(
        "[store.serve]\nenabled = false",
        "[store.serve]\nenabled = false\nnamespaces = [\"default\"]",
    )
    write_file(target, "/root/bad-artifact.toml", bad_artifact)
    write_file(target, "/root/bad-serve.toml", bad_serve)
    for bad_cfg in ["/root/bad-artifact.toml", "/root/bad-serve.toml"]:
        status, bad = run_json(
            target,
            pull_command(bad_cfg, v1, [(source_id, source_ticket)]),
            timeout=60,
            expect_ok=False,
        )
        assert status != 0, bad
        assert bad.get("ok") is False, bad
        assert "config" in json.dumps(bad).lower() or "unknown" in json.dumps(bad).lower(), bad

    # 13. Target GC during pull: real `nix-store --gc` runs concurrently with
    #     a fresh target pull; temporary import leases/root must keep paths.
    assert target.execute(f"test ! -e {v10}")[0] == 0
    gc_proc = target.succeed(
        "(sleep 0.05; nix-store --gc >/dev/null 2>&1; sleep 0.05; nix-store --gc >/dev/null 2>&1) & echo $!"
    ).strip()
    _, gc_pull = run_json(
        target,
        pull_command(
            "/root/target.toml",
            v10,
            [(source_id, source_ticket)],
            "store-target-gc-v10",
        ),
        timeout=180,
    )
    target.succeed(f"while kill -0 {gc_proc} 2>/dev/null; do sleep 0.05; done")
    assert gc_pull["data"]["root"] == v10
    target.succeed(f"test -e {base} && test -e {v10}/data.txt")

    for machine, unit in [
        (source, "nod-source"),
        (builder, "nod-builder"),
        (peer, "nod-peer"),
        (target, "nod-target"),
    ]:
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
  '';
}
