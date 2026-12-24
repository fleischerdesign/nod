# Real Nix HTTP binary-cache conformance over three NixOS VMs.
#
# cache: nod daemon with opt-in HTTP binary-cache listener, server-side Nix
# signing, auth scope, redb index and local sharded chunk store.
# builder: stock Nix client that builds/signs fixtures and pushes them with
# `nix copy --to`.
# target: stock Nix client that substitutes with `nix copy --from` and
# `nix build --substituters`, verifies trusted keys, and proves the path is not
# built locally. Offline/deterministic: local VM network only, no public relays
# or substituters.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsBin = "${pkgs.coreutils}/bin";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-cache-flake";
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
  nodePackages = [
    nod
    pkgs.nix
    pkgs.coreutils
    pkgs.bash
    pkgs.gawk
    pkgs.gnugrep
    pkgs.gnused
    pkgs.curl
    pkgs.util-linux
    pkgs.iproute2
  ];
in
{
  name = "nod-vm-cache";

  nodes.cache = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 1536;
    environment.systemPackages = nodePackages;
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  nodes.builder = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 1536;
    environment.systemPackages = nodePackages;
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  nodes.target = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 1536;
    environment.systemPackages = nodePackages;
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  testScript = ''
    import datetime as dt
    import hashlib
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

    def run_json(machine, cmd, timeout=120):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        assert status == 0, f"{cmd} failed with {status}: {out}"
        return parse_json(out)

    def global_ip(machine):
        return machine.succeed(
            "ip -4 -o addr show dev eth1 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1"
        ).strip()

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

    def wait_http(machine, ip, port, user, password, timeout=90):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            status, out = machine.execute(
                f"curl -s -o /dev/null -w '%{{http_code}}' -u {user}:{password} http://{ip}:{port}/nix-cache-info",
                timeout=dt.timedelta(seconds=10),
            )
            last = (status, out)
            if status == 0 and out.strip() == "200":
                return
            time.sleep(0.5)
        raise AssertionError(f"cache HTTP not ready: {last}")

    def curl(machine, args):
        status, out = machine.execute(
            f"curl -sS {args}", timeout=dt.timedelta(seconds=60)
        )
        return status, out

    def write_fixture(machine, label, nonce, content):
        script = (
            f"test -f /tmp/builder-marker && mkdir -p $out && "
            f"printf '%s\\n' '{content}' > $out/data.txt"
        )
        fixture = f"""derivation {{
      name = "nod-vm-cache-{label}";
      system = "x86_64-linux";
      builder = "{bash_bin}";
      PATH = "{coreutils_bin}";
      NONCE = "{nonce}";
      args = [ "-c" "{script}" ];
    }}
    """
        machine.succeed(
            f"cat > /root/fixture-{label}.nix <<'EOF'\n{fixture}EOF"
        )

    start_all()
    for node in (cache, builder, target):
        node.wait_for_unit("network.target")
        node.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )
    cache_ip = global_ip(cache)
    builder_ip = global_ip(builder)
    target_ip = global_ip(target)
    assert cache_ip and builder_ip and target_ip, (cache_ip, builder_ip, target_ip)
    port = 18080
    base_url = f"http://{cache_ip}:{port}"

    # Keys: nod node identity, server Nix signing key, source Nix signing key.
    cache.succeed("head -c 32 /dev/urandom > /root/cache-node.key && chmod 600 /root/cache-node.key")
    cache.succeed("mkdir -p /var/lib/nod/private && chmod 700 /var/lib/nod/private")
    cache.succeed("nix key generate-secret --key-name cache-vm-1 > /var/lib/nod/private/cache-signing.key && chmod 600 /var/lib/nod/private/cache-signing.key")
    cache_public = cache.succeed(
        "nix key convert-secret-to-public < /var/lib/nod/private/cache-signing.key"
    ).strip()
    cache.succeed("nix key generate-secret --key-name cache-vm-2 > /var/lib/nod/private/cache-signing-2.key && chmod 600 /var/lib/nod/private/cache-signing-2.key")
    cache_public_new = cache.succeed(
        "nix key convert-secret-to-public < /var/lib/nod/private/cache-signing-2.key"
    ).strip()
    builder.succeed("nix key generate-secret --key-name source-vm-1 > /root/source.key && chmod 600 /root/source.key")
    source_public = builder.succeed(
        "nix key convert-secret-to-public < /root/source.key"
    ).strip()
    builder.succeed("touch /tmp/builder-marker")

    # Auth file: hashed basic write credential and bearer read token (0600).
    secret_hash = hashlib.sha256(b"secret").hexdigest()
    reader_hash = hashlib.sha256(b"reader-token").hexdigest()
    auth_doc = {
        "version": 1,
        "credentials": [
            {
                "name": "ci",
                "kind": "basic",
                "secret_hash": f"sha256:{secret_hash}",
                "namespaces": ["default"],
                "permissions": ["read", "write"],
            },
            {
                "name": "reader",
                "kind": "bearer",
                "secret_hash": f"sha256:{reader_hash}",
                "namespaces": ["default"],
                "permissions": ["read"],
            },
        ],
    }
    cache.succeed(
        "cat > /var/lib/nod/private/cache-auth.json <<'EOF'\n"
        + json.dumps(auth_doc, indent=2)
        + "\nEOF\nchmod 600 /var/lib/nod/private/cache-auth.json"
    )

    def cache_config(default_compression, http_enabled=True):
        http_enabled_text = "true" if http_enabled else "false"
        return f"""
    [state]
    root = "/var/lib/nod"

    [identity]
    key_path = "/root/cache-node.key"

    [capabilities]
    enabled = ["exec.status", "cache.serve", "cache.status", "cache.push", "cache.verify", "cache.gc", "cache.pin", "cache.unpin", "cache.keys"]

    [cache]
    enabled = true
    namespace = "default"
    signing_key_paths = ["/var/lib/nod/private/cache-signing.key", "/var/lib/nod/private/cache-signing-2.key"]
    default_compression = "{default_compression}"
    gc_grace_secs = 0

    [cache.signing]
    primary_key = "cache-vm-1"

    [cache.chunking]
    min = 4096
    avg = 8192
    max = 16384

    [cache.trust]
    trusted_nix_keys = ["{source_public}"]
    require_manifest_signature = true
    require_nix_signatures = true
    require_closure_complete = true

    [cache.http]
    enabled = {http_enabled_text}
    listen = "{cache_ip}:{port}"
    read_policy = "authenticated"
    auth_file = "/var/lib/nod/private/cache-auth.json"
    allow_agent_tokens = false
    max_body_bytes = 104857600
    rate_limit_per_sec = 0
    max_concurrent_requests = 16
    priority = 40
    """

    def write_cache_config(default_compression, http_enabled=True):
        text = cache_config(default_compression, http_enabled)
        cache.succeed(
            "cat > /root/cache-node.toml <<'EOF'\n" + text + "\nEOF"
        )

    def start_cache_daemon(unit):
        cache.succeed(
            f"systemd-run --unit={unit} --collect --setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --flake {flake} --node-config /root/cache-node.toml "
            f"--socket /run/{unit}.sock --state-dir /var/lib/nod --all --interval 3600 --gate-interval 0"
        )
        cache.wait_until_succeeds(f"test -S /run/{unit}.sock", timeout=60)
        wait_for_daemon(cache, f"/run/{unit}.sock", f"{unit} daemon running")
        wait_http(cache, cache_ip, port, "ci", "secret")

    write_cache_config("zstd")
    start_cache_daemon("nod-cache-1")

    # Auth, content type and no-admin-surface checks over raw HTTP.
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' {base_url}/nix-cache-info"
    ).strip()
    assert code == "401", code
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -u ci:wrong {base_url}/nix-cache-info"
    ).strip()
    assert code == "401", code
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -H 'Authorization: Bearer reader-token' {base_url}/nix-cache-info"
    ).strip()
    assert code == "200", code
    cache_info = cache.succeed(f"curl -sS -u ci:secret {base_url}/nix-cache-info")
    assert "StoreDir: /nix/store" in cache_info
    assert "Priority: 40" in cache_info
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -u ci:secret {base_url}/admin/status"
    ).strip()
    assert code == "404", code
    # Reader bearer token cannot write.
    cache.succeed("printf 'nope' > /root/rejected.nar")
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -X PUT -H 'Authorization: Bearer reader-token' "
        f"--data-binary @/root/rejected.nar {base_url}/nar/rejected.nar"
    ).strip()
    assert code == "403", code

    # PUT narinfo before NAR is rejected with 409.
    zero = "0" * 52
    fake_narinfo = (
        "StorePath: /nix/store/ffffffffffffffffffffffffffffffff-fake\n"
        "URL: nar/missing.nar\n"
        "Compression: none\n"
        f"FileHash: sha256:{zero}\n"
        "FileSize: 10\n"
        f"NarHash: sha256:{zero}\n"
        "NarSize: 10\n"
        "References:\n"
        "Deriver: unknown-deriver\n"
    )
    cache.succeed(
        "cat > /root/fake.narinfo <<'EOF'\n" + fake_narinfo + "\nEOF"
    )
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -X PUT -u ci:secret --data-binary @/root/fake.narinfo "
        f"{base_url}/ffffffffffffffffffffffffffffffff.narinfo"
    ).strip()
    assert code == "409", code

    # Wrong file hash is rejected, and staging/tmp are cleaned.
    cache.succeed("printf 'not the expected bytes' > /root/wrong.nar")
    wrong_narinfo = (
        "StorePath: /nix/store/ffffffffffffffffffffffffffffffff-fake\n"
        "URL: nar/wrong.nar\n"
        "Compression: none\n"
        f"FileHash: sha256:{zero}\n"
        "FileSize: 999\n"
        f"NarHash: sha256:{zero}\n"
        "NarSize: 999\n"
        "References:\n"
        "Deriver: unknown-deriver\n"
    )
    cache.succeed(
        "cat > /root/wrong.narinfo <<'EOF'\n" + wrong_narinfo + "\nEOF"
    )
    cache.succeed(
        f"curl -sS -o /dev/null -X PUT -u ci:secret --data-binary @/root/wrong.nar {base_url}/nar/wrong.nar"
    )
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -X PUT -u ci:secret --data-binary @/root/wrong.narinfo "
        f"{base_url}/ffffffffffffffffffffffffffffffff.narinfo"
    ).strip()
    assert code in ("400", "409"), code
    assert cache.succeed(
        "find /var/lib/nod/shared/cache/tmp -type f | wc -l"
    ).strip() == "0"
    assert cache.succeed(
        "find /var/lib/nod/shared/cache/staging -type f | wc -l"
    ).strip() == "0"

    # Builder fixtures: copy-from, build-substituters, and none variant.
    for label, content in [
        ("copy", "copy-from-cache"),
        ("build", "substitute-not-build"),
        ("none", "none-compression"),
    ]:
        nonce = builder.succeed("od -An -tx1 -N8 /dev/urandom | tr -d ' \\n'").strip()
        write_fixture(builder, label, nonce, content)
        write_fixture(target, label, nonce, content)

    artifact_copy = builder.succeed("nix-build --no-out-link /root/fixture-copy.nix").strip()
    artifact_build = builder.succeed("nix-build --no-out-link /root/fixture-build.nix").strip()
    artifact_none = builder.succeed("nix-build --no-out-link /root/fixture-none.nix").strip()
    for artifact in (artifact_copy, artifact_build, artifact_none):
        assert artifact.startswith("/nix/store/"), artifact
        builder.succeed(f"nix store sign --key-file /root/source.key {artifact}")

    # Basic auth via netrc for stock Nix PUT/GET.
    builder.succeed(
        f"printf 'machine {cache_ip} login ci password secret\\n' > /root/.netrc && chmod 600 /root/.netrc"
    )
    target.succeed(
        f"printf 'machine {cache_ip} login ci password secret\\n' > /root/.netrc && chmod 600 /root/.netrc"
    )

    push_url = f"{base_url}?compression=zstd"
    builder.succeed(
        f"nix copy --to '{push_url}' --option netrc-file /root/.netrc "
        f"--option trusted-public-keys '{source_public} {cache_public}' {artifact_copy} {artifact_build}"
    )
    # Verify server narinfo is signed by the configured cache key and uses zstd.
    store_hash_copy = artifact_copy.rsplit("/", 1)[1][:32]
    narinfo_zstd = cache.succeed(
        f"curl -sS -u ci:secret {base_url}/{store_hash_copy}.narinfo"
    )
    assert "Compression: zstd" in narinfo_zstd, narinfo_zstd
    assert "Sig: source-vm-1:" in narinfo_zstd, narinfo_zstd
    assert "Sig: cache-vm-1:" in narinfo_zstd, narinfo_zstd
    assert f"StorePath: {artifact_copy}" in narinfo_zstd
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -H 'Authorization: Bearer reader-token' "
        f"{base_url}/{store_hash_copy}.narinfo?compression=none"
    ).strip()
    assert code == "200", code
    none_narinfo = cache.succeed(
        f"curl -sS -H 'Authorization: Bearer reader-token' {base_url}/{store_hash_copy}.narinfo?compression=none"
    )
    assert "Compression: none" in none_narinfo, none_narinfo

    # Target copy --from with trusted cache signature, GC root and nix store gc.
    target.succeed(f"test ! -e {artifact_copy}")
    target.succeed(
        f"nix copy --from '{base_url}' --option netrc-file /root/.netrc "
        f"--option trusted-public-keys '{cache_public}' {artifact_copy}"
    )
    target.succeed(f"test -e {artifact_copy}/data.txt")
    assert target.succeed(f"cat {artifact_copy}/data.txt").strip() == "copy-from-cache"
    target.succeed(f"nix-store --add-root /root/copy-root -r {artifact_copy}")
    target.succeed("nix-store --gc")
    target.succeed(f"test -e {artifact_copy}/data.txt")

    # Target nix build --substituters: builder-marker is absent on target, so
    # local realization would fail; only substitution can succeed.
    target.succeed("test ! -e /tmp/builder-marker")
    target.succeed(f"test ! -e {artifact_build}")
    target.succeed(
        f"nix build --no-link --file /root/fixture-build.nix "
        f"--option substituters '{base_url}' --option trusted-public-keys '{cache_public}' "
        f"--option netrc-file /root/.netrc --option require-sigs true"
    )
    target.succeed(f"test -e {artifact_build}/data.txt")
    assert target.succeed(f"cat {artifact_build}/data.txt").strip() == "substitute-not-build"

    # Restart with default_compression = none, upload third fixture with none.
    cache.succeed("systemctl stop nod-cache-1")
    write_cache_config("none")
    start_cache_daemon("nod-cache-2")
    builder.succeed(
        f"nix copy --to '{base_url}?compression=none' --option netrc-file /root/.netrc "
        f"--option trusted-public-keys '{source_public} {cache_public}' {artifact_none}"
    )
    store_hash_none = artifact_none.rsplit("/", 1)[1][:32]
    narinfo_none = cache.succeed(
        f"curl -sS -u ci:secret {base_url}/{store_hash_none}.narinfo"
    )
    assert "Compression: none" in narinfo_none, narinfo_none
    target.succeed(f"test ! -e {artifact_none}")
    target.succeed(
        f"nix copy --from '{base_url}' --option netrc-file /root/.netrc "
        f"--option trusted-public-keys '{cache_public}' {artifact_none}"
    )
    target.succeed(f"test -e {artifact_none}/data.txt")
    assert target.succeed(f"cat {artifact_none}/data.txt").strip() == "none-compression"
    # The earlier path is still served (lazily regenerated) with none.
    narinfo_old_none = cache.succeed(
        f"curl -sS -u ci:secret {base_url}/{store_hash_copy}.narinfo"
    )
    assert "Compression: none" in narinfo_old_none, narinfo_old_none

    # HEAD/Range/404 behavior on the served variant URL.
    url = [
        line.split(":", 1)[1].strip()
        for line in narinfo_old_none.splitlines()
        if line.startswith("URL:")
    ][0]
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -I -u ci:secret {base_url}/{url}"
    ).strip()
    assert code == "200", code
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -u ci:secret -H 'Range: bytes=0-9' {base_url}/{url}"
    ).strip()
    assert code == "206", code
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -u ci:secret {base_url}/nar/does-not-exist.nar"
    ).strip()
    assert code == "404", code
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -u ci:secret {base_url}/00000000000000000000000000000000.narinfo"
    ).strip()
    assert code == "404", code

    # Permissions: private keys 0600/0700, cache files 0660, shared dirs 2770.
    assert cache.succeed("stat -c '%a' /var/lib/nod/private").strip() == "700"
    assert cache.succeed("stat -c '%a' /root/cache-node.key").strip() == "600"
    assert cache.succeed("stat -c '%a' /var/lib/nod/private/cache-signing.key").strip() == "600"
    assert cache.succeed("stat -c '%a' /var/lib/nod/private/cache-auth.json").strip() == "600"
    assert cache.succeed("stat -c '%a' /var/lib/nod/shared").strip() == "2770"
    assert cache.succeed("stat -c '%a' /var/lib/nod/shared/cache/tmp").strip() == "2770"
    chunk_modes = set(
        cache.succeed(
            "find /var/lib/nod/shared/cache/chunks -type f -printf '%m\\n' | sort -u"
        ).split()
    )
    assert chunk_modes == {"660"}, chunk_modes

    # Stop the daemon and exercise the same store through CLI operations.
    cache.succeed("systemctl stop nod-cache-2")
    write_cache_config("none", http_enabled=False)
    # Native `nod cache push` exports a real Nix store path NAR via nix CLI,
    # verifies trust/closure and commits it into the same cache store.
    source_key_text = builder.succeed("cat /root/source.key")
    cache.succeed(
        "cat > /root/source.key <<'EOF'\n" + source_key_text + "\nEOF\nchmod 600 /root/source.key"
    )
    cli_nonce = cache.succeed("od -An -tx1 -N8 /dev/urandom | tr -d ' \\n'").strip()
    write_fixture(cache, "cli", cli_nonce, "pushed-by-cli")
    cache.succeed("touch /tmp/builder-marker")
    cli_artifact = cache.succeed("nix-build --no-out-link /root/fixture-cli.nix").strip()
    cache.succeed(f"nix store sign --key-file /root/source.key {cli_artifact}")
    pushed = run_json(
        cache,
        f"{nod} --json cache push --node-config /root/cache-node.toml --flake {flake} --path {cli_artifact} --closure",
        timeout=180,
    )
    assert pushed["ok"], pushed
    assert pushed["data"]["pushes"][0]["store_path"] == cli_artifact, pushed
    status = run_json(
        cache,
        f"{nod} --json cache status --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    assert status["ok"], status
    assert status["data"]["manifests"] >= 4, status
    verified = run_json(
        cache,
        f"{nod} --json cache verify --node-config /root/cache-node.toml --flake {flake}",
        timeout=180,
    )
    assert verified["ok"], verified
    assert verified["data"]["ok"] is True, verified
    assert verified["data"]["manifests_checked"] >= 4, verified
    pin = run_json(
        cache,
        f"{nod} --json cache pin --node-config /root/cache-node.toml --flake {flake} --path {artifact_copy} --owner vm-cache-test",
        timeout=120,
    )
    assert pin["ok"] and len(pin["data"]["pins"]) == 1, pin
    gc_pinned = run_json(
        cache,
        f"{nod} --json cache gc --dry-run --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    assert gc_pinned["ok"] and gc_pinned["data"]["executed"] is False, gc_pinned
    assert any(
        entry["store_path"] == artifact_copy and entry["reason"] == "pin"
        for entry in gc_pinned["data"]["plan"]["retained"]
    ), gc_pinned
    unpin = run_json(
        cache,
        f"{nod} --json cache unpin --node-config /root/cache-node.toml --flake {flake} --owner vm-cache-test",
        timeout=120,
    )
    assert unpin["ok"] and unpin["data"]["removed"] >= 1, unpin
    gc_plan = run_json(
        cache,
        f"{nod} --json cache gc --dry-run --node-config /root/cache-node.toml --flake {flake}",
        timeout=120,
    )
    assert gc_plan["ok"], gc_plan
    assert gc_plan["data"]["plan"]["manifests"], gc_plan
    # Audit/events recorded cache operations in the daemon signed audit log.
    audit_log = cache.succeed("cat /var/lib/nod/private/audit.jsonl")
    assert '"cache"' in audit_log or '"operation":"cache"' in audit_log, audit_log[:1000]

    # Key rotation overlap: both old and new keys sign; real Nix verifies new.
    write_cache_config("none")
    rotated = run_json(
        cache,
        f"{nod} --json cache keys rotate --node-config /root/cache-node.toml --flake {flake} --new-key cache-vm-2",
        timeout=120,
    )
    assert rotated["ok"], rotated
    assert rotated["data"]["primary_key"] == "cache-vm-2", rotated
    assert rotated["data"]["active_keys"] == ["cache-vm-2", "cache-vm-1"], rotated
    assert "cache-vm-2:" in " ".join(k["public_key"] for k in rotated["data"]["keys"]), rotated
    assert cache.succeed("stat -c '%a' /var/lib/nod/shared/cache/keys/default.json").strip() == "660"
    start_cache_daemon("nod-cache-3")
    cli_hash = cli_artifact.rsplit("/", 1)[1][:32]
    narinfo_rotated = cache.succeed(
        f"curl -sS -u ci:secret {base_url}/{cli_hash}.narinfo"
    )
    assert "Sig: cache-vm-1:" in narinfo_rotated, narinfo_rotated
    assert "Sig: cache-vm-2:" in narinfo_rotated, narinfo_rotated
    target.succeed(f"test ! -e {cli_artifact}")
    target.succeed(
        f"nix copy --from '{base_url}' --option netrc-file /root/.netrc "
        f"--option trusted-public-keys '{cache_public_new}' {cli_artifact}"
    )
    target.succeed(f"test -e {cli_artifact}/data.txt")
    assert target.succeed(f"cat {cli_artifact}/data.txt").strip() == "pushed-by-cli"

    # Retirement removes the old server signature on rewritten narinfos.
    cache.succeed("systemctl stop nod-cache-3")
    retired = run_json(
        cache,
        f"{nod} --json cache keys retire --node-config /root/cache-node.toml --flake {flake} --key cache-vm-1",
        timeout=120,
    )
    assert retired["ok"], retired
    assert retired["data"]["active_keys"] == ["cache-vm-2"], retired
    assert retired["data"]["retired_keys"] == ["cache-vm-1"], retired
    start_cache_daemon("nod-cache-4")
    narinfo_retired = cache.succeed(
        f"curl -sS -u ci:secret {base_url}/{cli_hash}.narinfo"
    )
    assert "Sig: cache-vm-2:" in narinfo_retired, narinfo_retired
    assert "Sig: cache-vm-1:" not in narinfo_retired, narinfo_retired

    # Revocation rejects serving stored signed paths and new imports fail-closed.
    cache.succeed("systemctl stop nod-cache-4")
    revoked = run_json(
        cache,
        f"{nod} --json cache keys revoke --node-config /root/cache-node.toml --flake {flake} "
        f"--key source-vm-1 --public-key '{source_public}' --reason compromised",
        timeout=120,
    )
    assert revoked["ok"], revoked
    assert revoked["data"]["revoked_keys"][0]["key_name"] == "source-vm-1", revoked
    start_cache_daemon("nod-cache-5")
    code = cache.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -u ci:secret {base_url}/{cli_hash}.narinfo"
    ).strip()
    assert code == "403", code
    cache.succeed("systemctl stop nod-cache-5")
    write_fixture(cache, "revoked", "revoked-source-nonce", "revoked-source-content")
    revoked_artifact = cache.succeed("nix-build --no-out-link /root/fixture-revoked.nix").strip()
    cache.succeed(f"nix store sign --key-file /root/source.key {revoked_artifact}")
    status, out = cache.execute(
        f"{nod} --json cache push --node-config /root/cache-node.toml --flake {flake} --path {revoked_artifact} --closure",
        timeout=dt.timedelta(seconds=180),
    )
    assert status != 0, f"revoked source signature push unexpectedly succeeded: {out}"
    assert cache.succeed(
        "find /var/lib/nod/shared/cache/tmp -type f | wc -l"
    ).strip() == "0"
  '';
}
