# Real two-VM core store-path transfer over direct-only Iroh.
#
# Real: two NixOS VMs with separate /nix/store roots, the nod binary, a real
# NixOS store path signed with a generated Nix key, the source nod daemon
# serving the published closure through `store-path-v1` (direct-only, no
# relays; cache and artifacts disabled), and the target `nod store pull`
# verifying/importing path-by-path and creating a GC root.
# Offline/deterministic: no public relays, no substituters, local VM network.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-artifacts-flake";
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
  name = "nod-vm-artifacts";

  nodes.source = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ minimalFlake ];
    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.coreutils
      pkgs.openssl
      pkgs.iproute2
      pkgs.util-linux
      pkgs.bash
      pkgs.gawk
      pkgs.git
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  nodes.target = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ minimalFlake ];
    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.coreutils
      pkgs.openssl
      pkgs.iproute2
      pkgs.util-linux
      pkgs.bash
      pkgs.gawk
      pkgs.git
    ];
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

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

    start_all()
    source.wait_for_unit("network.target")
    target.wait_for_unit("network.target")
    source.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    target.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )

    source_ip = source.succeed(
        "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
    ).strip()
    target_ip = target.succeed(
        "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
    ).strip()
    assert source_ip and target_ip, (source_ip, target_ip)

    source.succeed("head -c 32 /dev/urandom > /root/source-node.key && chmod 600 /root/source-node.key")
    target.succeed("head -c 32 /dev/urandom > /root/target-node.key && chmod 600 /root/target-node.key")
    source_id = node_id_for_key(source, "/root/source-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")

    # Build an input-addressed fixture inside the source VM's writable store
    # overlay so it exists only there (the host store is the shared read-only
    # lower layer of every test VM).
    nonce = source.succeed("od -An -tx1 -N8 /dev/urandom | tr -d ' \\n'").strip()
    source.succeed(
        """cat > /root/fixture.nix <<'EOF'
    derivation {
      name = "nod-vm-artifact-fixture";
      system = "x86_64-linux";
      builder = "${pkgs.bash}/bin/bash";
      PATH = "${pkgs.coreutils}/bin";
      NONCE = "__NONCE__";
      args = [ "-c" "mkdir -p $out; echo nod-vm-artifact-fixture-content > $out/data.txt" ];
    }
    EOF""".replace("__NONCE__", nonce)
    )
    artifact = source.succeed("nix-build --no-out-link /root/fixture.nix").strip()
    assert artifact.startswith("/nix/store/"), artifact

    # Sign the source-only store path with a generated Nix key.
    source.succeed("nix key generate-secret --key-name nod-vm-test-1 > /root/nix-signing.key")
    public_key = source.succeed("nix key convert-secret-to-public < /root/nix-signing.key").strip()
    source.succeed(f"nix store sign --key-file /root/nix-signing.key {artifact}")
    source.succeed(f"test -e {artifact}/data.txt")
    status, _ = target.execute(f"test -e {artifact}")
    assert status != 0, "target must not have the source artifact before the pull"

    source_config = f"""
    [identity]
    key_path = "/root/source-node.key"

    [state]
    root = "/var/lib/nod-source"

    [capabilities]
    enabled = ["exec.status", "transport.iroh", "store.serve"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{source_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [store.serve]
    enabled = true
    serve_paths = []

    [store.trust]
    trusted_nodes = ["{target_id}"]
    require_nix_signatures = true

    [store.staging]
    min_free_bytes = 0

    [peers.target]
    node_id = "{target_id}"
    store_serve = true
    """
    target_config = f"""
    [identity]
    key_path = "/root/target-node.key"

    [state]
    root = "/var/lib/nod-target"

    [capabilities]
    enabled = ["exec.status", "transport.iroh", "store.pull"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 0

    [store.trust]
    trusted_nodes = ["{source_id}"]
    trusted_nix_keys = ["{public_key}"]
    require_nix_signatures = true

    [store.staging]
    min_free_bytes = 0
    """
    source.succeed(f"cat > /root/source-node.toml <<'EOF'\n{source_config}\nEOF")
    target.succeed(f"cat > /root/target-node.toml <<'EOF'\n{target_config}\nEOF")

    # Publish the closure root in shared state before the daemon starts; the
    # daemon reloads published.json and serves it over store-path-v1.
    served = run_json(
        source,
        f"{nod} store serve --node-config /root/source-node.toml --flake {flake} --root {artifact} --json",
        timeout=180,
    )
    assert served["ok"], served
    served_closure = served["data"]["roots"][0]
    assert served_closure["root"] == artifact, served_closure
    closure_digest = served_closure["closure_digest"]
    assert len(closure_digest) == 64, closure_digest

    source.succeed(
        f"systemd-run --unit=nod-source --collect --setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root {nod} daemon --flake {flake} --node-config /root/source-node.toml --socket /run/nod-source.sock --state-dir /var/lib/nod-source"
    )
    source.wait_until_succeeds("test -S /run/nod-source.sock", timeout=60)
    snapshot = wait_for_daemon(source, "/run/nod-source.sock", "source daemon running")
    assert snapshot["node_descriptor"]["node_id"] == source_id
    capabilities = [
        entry["id"] for entry in snapshot["node_descriptor"]["capabilities"]
    ]
    assert "store.serve" in capabilities, capabilities
    transports = snapshot["node_descriptor"]["transports"]
    iroh = [entry for entry in transports if entry["transport"] == "iroh"]
    assert len(iroh) == 1 and iroh[0]["ready"], transports
    ticket = iroh[0]["address"]
    assert ticket.startswith("nod-iroh:v1:"), ticket

    pull_cmd = (
        f"{nod} store pull --node-config /root/target-node.toml --flake {flake} "
        f"--root {artifact} --source '{source_id}={ticket}' --closure-digest {closure_digest} "
        f"--idempotency-key vm-pull-1 --json"
    )
    pulled = run_json(target, pull_cmd, timeout=300)
    assert pulled["ok"], pulled
    report = pulled["data"]
    assert report["root"] == artifact, report
    assert report["closure_digest"] == closure_digest, report
    assert report["source_node_id"] == source_id, report
    assert report["paths_total"] >= 1, report
    assert report["paths_imported"] >= 1, report
    assert report["paths_already_present"] == 0, report
    assert report["gc_root"], report
    assert report["chunks_downloaded"] >= 1, report
    assert report["idempotent_replay"] is False, report

    target.succeed(f"test -e {artifact}/data.txt")
    assert source.execute("test ! -e /var/lib/nod-source/shared/artifacts")[0] == 0
    assert source.execute("test ! -e /var/lib/nod-source/shared/cache")[0] == 0
    assert target.execute("test ! -e /var/lib/nod-target/shared/artifacts")[0] == 0
    assert target.execute("test ! -e /var/lib/nod-target/shared/cache")[0] == 0
    content = target.succeed(f"cat {artifact}/data.txt").strip()
    assert content == "nod-vm-artifact-fixture-content", content
    target.succeed(f"nix-store --query --requisites {artifact} >/dev/null")
    gc_root = report["gc_root"]
    target.succeed(f"test -L {gc_root}")

    # Repeating the same idempotent pull returns the recorded report without
    # transferring chunks again.
    replayed = run_json(target, pull_cmd, timeout=120)
    assert replayed["ok"], replayed
    replay_report = replayed["data"]
    assert replay_report["idempotent_replay"] is True, replay_report
    assert replay_report["chunks_downloaded"] == report["chunks_downloaded"], replay_report
  '';
}
