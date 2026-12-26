# OPTIONAL HEAVY VM CHECK (>8 GiB single path) — deliberately NOT part of
# `nix flake check` / the default gate.
#
# Run explicitly when validating 64-bit sizes/streaming on a machine with at
# least ~64 GiB free disk and several minutes of time:
#   nix build --no-link .#legacyPackages.x86_64-linux.vm-store-path-heavy
#
# Requires sparse-capable VM disk images (virtualisation.diskSize = 64 GiB
# each) and creates a >8 GiB sparse source file + Nix store copy, exports its
# NAR over direct-only Iroh store-path-v1 under a tiny [artifacts] blob limit,
# and verifies the target imported it with a persistent GC root.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-store-path-heavy-flake";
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
    virtualisation.memorySize = 4096;
    virtualisation.diskSize = 65536;
    # The >8 GiB fixture and its staged NARs must not fill a tmpfs overlay;
    # keep the writable store overlay on the 64 GiB VM disk.
    virtualisation.writableStoreUseTmpfs = false;
    virtualisation.additionalPaths = [ minimalFlake ];
    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.coreutils
      pkgs.util-linux
      pkgs.iproute2
      pkgs.openssl
      pkgs.python3
      pkgs.findutils
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-store-path-heavy";
  nodes.source = mkNode "source";
  nodes.target = mkNode "target";
  testScript = ''
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    flake = "${minimalFlake}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=3600, expect_ok=True):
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
        return raw.strip()

    def wait_for_daemon(machine, socket, timeout=180):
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
                except Exception as error:
                    last = f"{error}: {out!r}"
            else:
                last = f"status {status}: {out!r}"
            time.sleep(0.5)
        raise AssertionError(f"daemon did not start: {last}")

    start_all()
    for machine in [source, target]:
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    source_ip = global_ip(source)
    target_ip = global_ip(target)
    for machine, name in [(source, "source"), (target, "target")]:
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    source_id = node_id_for_key(source, "/root/source-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")

    # >8 GiB sparse file; Nix store import and NAR export stream full contents.
    source.succeed("truncate -s 9G /root/large.bin")
    large = source.succeed("nix-store --add /root/large.bin").strip()
    source.succeed("nix key generate-secret --key-name heavy-key > /root/heavy-key")
    public_key = source.succeed("nix key convert-secret-to-public < /root/heavy-key").strip()
    source.succeed(f"nix store sign --key-file /root/heavy-key {large}")
    assert not target.succeed(f"test -e {large} && echo present || true").strip()

    source_config = f"""
    [identity]
    key_path = "/root/source-node.key"
    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{target_id}"]
    [state]
    root = "/var/lib/nod-source"
    [capabilities]
    enabled = ["transport.iroh", "store.serve", "store.pull"]
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{source_ip}"
    ipv4 = true
    ipv6 = false
    port = 0
    [artifacts]
    enabled = false
    max_blob_bytes = 1024
    [store.trust]
    trusted_nodes = ["{target_id}"]
    trusted_nix_keys = []
    require_nix_signatures = false
    [store.serve]
    enabled = true
    serve_paths = ["{large}"]
    [store.limits]
    max_nar_bytes = 0
    # Keep the 9 GiB path to a small number of chunk streams: the source
    # re-exports the NAR per chunk stream, so default 64-chunk requests would
    # mean hundreds of 9 GiB exports.
    max_chunk_request_entries = 4096
    [store.transfer]
    max_parallel_chunks = 1
    request_timeout_secs = 1800
    path_timeout_secs = 7200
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
    trust_anchors = ["{source_id}"]
    [state]
    root = "/var/lib/nod-target"
    [capabilities]
    enabled = ["transport.iroh", "store.pull"]
    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0
    [artifacts]
    enabled = false
    max_blob_bytes = 1024
    [store.trust]
    trusted_nodes = ["{source_id}"]
    trusted_nix_keys = ["{public_key}"]
    require_nix_signatures = true
    [store.limits]
    max_nar_bytes = 0
    # Keep the 9 GiB path to a small number of chunk streams: the source
    # re-exports the NAR per chunk stream, so default 64-chunk requests would
    # mean hundreds of 9 GiB exports.
    max_chunk_request_entries = 4096
    [store.transfer]
    max_parallel_chunks = 1
    request_timeout_secs = 1800
    path_timeout_secs = 7200
    """
    source.succeed(f"cat > /root/source.toml <<'EOF'\n{source_config}\nEOF")
    target.succeed(f"cat > /root/target.toml <<'EOF'\n{target_config}\nEOF")
    source.succeed(
        "systemd-run --unit=nod-source --collect --setenv=PATH=/run/current-system/sw/bin "
        f"--setenv=HOME=/root {nod} daemon --node-config /root/source.toml --flake {flake} "
        "--socket /run/nod-source.sock --state-dir /var/lib/nod-source"
    )
    source.wait_until_succeeds("test -S /run/nod-source.sock", timeout=120)
    snapshot = wait_for_daemon(source, "/run/nod-source.sock")
    iroh = [entry for entry in snapshot["node_descriptor"]["transports"] if entry["transport"] == "iroh"]
    ticket = iroh[0]["address"]
    status, pulled = run_json(
        target,
        f"{nod} --json store pull --node-config /root/target.toml --flake {flake} "
        f"--root {large} --source '{source_id}={ticket}'",
        timeout=3600,
    )
    assert status == 0, pulled
    report = pulled["data"]
    assert report["paths_imported"] == 1, report
    assert report["bytes_missing"] > 8 * 1024 * 1024 * 1024, report
    # The fixture is a sparse all-zero 9 GiB file: FastCDC yields repeated
    # identical chunks, so the target legitimately fetches only unique chunk
    # bytes (bytes_downloaded) while the 64-bit NAR/manifest path is streamed
    # and imported in full.
    assert report["bytes_downloaded"] >= 1, report
    assert report["gc_root"], report
    assert target.succeed(f"stat -c %s {large}").strip() == str(9 * 1024 * 1024 * 1024)
    assert target.succeed(f"readlink -f {report['gc_root']}").strip() == large
    target.succeed(f"nix-store --verify-path {large}")
    source.execute("systemctl stop nod-source 2>/dev/null || true")
  '';
}
