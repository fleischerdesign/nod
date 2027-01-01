# Customer-held deployment authority VM verification (ADR-091).
#
# Two VMs: `control` is the coordinator/CLI node holding the compromised
# coordinator key and the committed test-only customer/builder fixture keys;
# `target` runs a customer-held pull executor whose `/run/current-system` is
# never modified by these fake closures (activations are logged by the fake
# `switch-to-configuration`). The check proves unsigned/adversarial coordinator
# traffic is refused, an authorized release activates, a degraded release rolls
# back locally while the coordinator is unreachable, release ordering/replay/
# conflict rules hold, and private key bytes never reach daemon state.
{ pkgs, nod }:
let
  nodBin = "${nod}/bin/nod";
  harnessBin = "${nod}/libexec/nod/nod-test-harness";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsPath = "${pkgs.coreutils}/bin";

  customerPub = builtins.readFile ../fixtures/authority/test-only-customer.pub;
  backupPub = builtins.readFile ../fixtures/authority/test-only-backup.pub;
  builderPub = builtins.readFile ../fixtures/authority/test-only-builder.pub;

  authorityFixtures = pkgs.runCommand "nod-authority-test-only-fixtures" { } ''
    mkdir -p $out
    cp ${../fixtures/authority/test-only-customer.key.json} $out/test-only-customer.key.json
    cp ${../fixtures/authority/test-only-customer.pub} $out/test-only-customer.pub
    cp ${../fixtures/authority/test-only-backup.key.json} $out/test-only-backup.key.json
    cp ${../fixtures/authority/test-only-backup.pub} $out/test-only-backup.pub
    cp ${../fixtures/authority/test-only-builder.key.json} $out/test-only-builder.key.json
    cp ${../fixtures/authority/test-only-builder.pub} $out/test-only-builder.pub
    cp ${../fixtures/authority/test-only-adversary.key.json} $out/test-only-adversary.key.json
    cp ${../fixtures/authority/test-only-adversary.pub} $out/test-only-adversary.pub
    chmod 600 $out/*.key.json
    chmod 644 $out/*.pub
  '';

  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-authority-minimal-flake";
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

  closureBuilder = ''
    set -euo pipefail
    mkdir -p "$out/bin" "$out/etc/nod"
    ln -s "$ORIGINAL_SW" "$out/sw"
    cat > "$out/etc/nod/release-kind" <<< "''${RELEASE_KIND:-good}"
    cat > "$out/etc/nod/health.json" <<'JSON'
    {"schema":"nod-health/v1","healthChecks":{"enable":true,"timeoutSecs":30,"settleSecs":0,"systemd":{"checkRunning":false,"checkFailedUnits":false,"checkRestartLoops":false,"checkChangedUnits":false,"requiredUnits":[]},"customProbes":[{"name":"degraded-marker","command":"test ! -e /run/nod-test/degraded","timeoutSecs":10}]},"origins":{}}
    JSON
    cat > "$out/bin/switch-to-configuration" <<'SH'
    #!/bin/sh
    set -euo pipefail
    resolved="$(readlink -f "$0")"
    closure="''${resolved%/bin/switch-to-configuration}"
    mkdir -p /run/nod-test
    printf '%s %s\n' "$closure" "$1" >> /run/nod-test/activations.log
    kind="$(cat "$closure/etc/nod/release-kind" 2>/dev/null || echo good)"
    if [ "$kind" = "bad" ]; then
      sleep 3
      touch /run/nod-test/degraded
    else
      rm -f /run/nod-test/degraded
    fi
    if [ "$1" = "switch" ]; then
      ln -sfn "$closure" /run/current-system
    fi
    SH
    chmod +x "$out/bin/switch-to-configuration"
  '';

  mkNode = hostName: { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.hostName = hostName;
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ minimalFlake authorityFixtures ];

    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.git
      pkgs.util-linux
      pkgs.systemd
      pkgs.coreutils
      pkgs.bash
      pkgs.gawk
      pkgs.gnugrep
      pkgs.gnused
      pkgs.iproute2
      pkgs.openssl
      pkgs.findutils
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };
in
{
  name = "nod-vm-authority";

  nodes.control = mkNode "control";
  nodes.target = mkNode "target";

  testScript = ''
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    harness = "${harnessBin}"
    flake = "${minimalFlake}"
    fixtures = "${authorityFixtures}"
    bash_bin = "${bashBin}"
    coreutils_path = "${coreutilsPath}"
    customer_pub = """${customerPub}""".strip()
    backup_pub = """${backupPub}""".strip()
    builder_pub = """${builderPub}""".strip()
    closure_builder = r"""
    ${closureBuilder}
    """
    closure_builder = closure_builder.replace(
        "mkdir -p /run/nod-test", f"{coreutils_path}/mkdir -p /run/nod-test"
    )

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, f"expected JSON output, got {out!r}"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=240, expect_ok=True):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        value = parse_json(out) if out.strip() else None
        if expect_ok:
            assert status == 0, f"{cmd} failed ({status}): {out}"
            assert value is not None and value.get("ok") is True, value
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

    def start_target_daemon():
        target.execute("systemctl stop nod-target 2>/dev/null || true")
        target.succeed(
            "systemd-run --unit=nod-target --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --node-config /root/target-node.toml "
            "--policy /root/target-allow-policy.toml "
            "--socket /run/nod-target.sock --state-dir /var/lib/nod-target"
        )
        target.wait_until_succeeds("test -S /run/nod-target.sock", timeout=90)
        return wait_for_daemon(target, "/run/nod-target.sock", "nod-target daemon running")

    def pull_status():
        _, value = run_json(
            target,
            f"{nod} --json sync --flake {flake} --node-config /root/target-node.toml pull-status",
            timeout=60,
        )
        return value["data"]

    def authority_status():
        status, out = target.execute(
            f"NOD_STATE_DIR=/var/lib/nod-target {nod} --json authority status "
            f"--flake {flake} --node-config /root/target-node.toml",
            timeout=dt.timedelta(seconds=60),
        )
        assert status == 0, out
        value = parse_json(out)
        assert value.get("ok") is True, value
        return value["data"]

    def activation_rows():
        status, out = target.execute("cat /run/nod-test/activations.log 2>/dev/null || true")
        assert status == 0, out
        rows = []
        for line in out.strip().splitlines():
            parts = line.split()
            if len(parts) == 2:
                rows.append(parts)
        return rows

    def rollout_state(state_dir="/var/lib/nod-control"):
        return json.loads(
            control.succeed(f"cat {state_dir}/shared/gitops-rollout.json")
        )

    def write_flake(kind):
        content = f"""{{
      description = "nod vm authority";
      inputs = {{}};
      outputs = {{ self }}: let
        mkTarget = target: derivation {{
          name = "nod-authority-target-{kind}";
          system = "x86_64-linux";
          builder = "{bash_bin}";
          PATH = "{coreutils_path}";
          ORIGINAL_SW = "{original_sw}";
          TARGET = target;
          RELEASE_KIND = "{kind}";
          args = [ "-e" "-c" (builtins.readFile ./closure.sh) ];
        }};
      in {{
        nixosConfigurations = {{
          target = {{
            config = {{
              nod = {{
                enable = true;
                peerEndpoint = "{target_ticket}";
                nodeId = "{target_id}";
                tags = [ "target" ];
                expectedCapabilities = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" ];
                build = {{ }};
                rollout = {{ }};
                healthChecks = {{ systemd = {{ }}; }};
                hooks = {{ }};
                daemon = {{ enable = false; }};
                node = {{
                  trust = {{ tenant = "vm"; trustDomain = "default"; }};
                  capabilities.enabled = [ "desired.gitops" "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" "transport.iroh" ];
                  store.trust.trustedNodes = [ "{control_id}" ];
                  store.trust.requireNixSignatures = false;
                  gitops.pull = {{ enabled = true; actions = [ "switch" ]; }};
                  authority = {{ kind = "customer_held"; coordinatorNodeId = "{control_id}"; authorizationKeys = [ "{customer_pub}" "{backup_pub}" ]; }};
                }};
              }};
              system.build.toplevel = mkTarget "target";
            }};
          }};
        }};
      }};
    }}
    """
        write_file(control, "/root/fleet/flake.nix", content)
        status, out = control.execute(
            "nix build --no-link --print-out-paths --extra-experimental-features 'nix-command flakes' "
            "'path:/root/fleet#nixosConfigurations.target.config.system.build.toplevel'",
            timeout=dt.timedelta(seconds=300),
        )
        assert status == 0, out
        closure_path = out.strip().splitlines()[-1].strip()
        assert closure_path.startswith("/nix/store/"), closure_path
        _, digest_report = run_json(
            control, f"{harness} closure-digest --root {closure_path}", timeout=120
        )
        return closure_path, digest_report["closure_digest"]

    def statement_doc(target_host, closure_path, digest, statement_id):
        now_s = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        return {
            "schema_version": 1,
            "statement_id": statement_id,
            "builder": {"node_id": builder_pub, "label": "test-only builder"},
            "issued_at": now_s,
            "tenant": "vm",
            "trust_domain": "default",
            "revision": statement_id,
            "summary": f"updates {target_host}",
            "prepared_by": "vm-authority",
            "actions": ["switch"],
            "targets": [{
                "target_host": target_host,
                "closure": closure_path,
                "closure_digest": digest,
            }],
            "checks": [{"name": "build", "status": "passed", "detail": "fixture closure"}],
            "undo": {"available": True, "description": "device-local rollback"},
            "signatures": [],
        }

    def sign_authorization(version, closure_path, digest, release, out_path,
                           target_host="target", signer="test-only-customer"):
        draft = f"/root/draft-v{version}-{release}-{target_host}.json"
        statement = f"/root/statement-v{version}-{release}-{target_host}.json"
        write_file(control, draft, json.dumps(statement_doc(target_host, closure_path, digest, f"stmt-{version}-{release}")))
        control.succeed(
            f"{nod} authority statement-sign --draft {draft} "
            "--key /root/keys/test-only-builder.key.json --out " + statement
        )
        _, signed = run_json(
            control,
            f"{nod} --json authority sign --statement {statement} "
            f"--key /root/keys/{signer}.key.json --builder-key {builder_pub} "
            f"--release {release} --valid-days 30 --out {out_path} --yes",
            timeout=60,
        )
        return signed["data"]

    def probe_permit(ticket, args):
        _, report = run_json(
            control,
            f"{harness} authority-probe --kind permit --target-ticket {ticket} "
            f"--target-node-id {target_id} --key-file /root/control-node.key "
            f"--bind {control_ip} --tenant vm --trust-domain default {args}",
            timeout=120,
        )
        return report

    def probe_kind(ticket, kind):
        _, report = run_json(
            control,
            f"{harness} authority-probe --kind {kind} --target-ticket {ticket} "
            f"--target-node-id {target_id} --key-file /root/control-node.key "
            f"--bind {control_ip} --tenant vm --trust-domain default",
            timeout=120,
        )
        return report

    def probe_capability(ticket, capability):
        _, report = run_json(
            control,
            f"{harness} capability-probe --target-ticket {ticket} "
            f"--target-node-id {target_id} --key-file /root/control-node.key "
            f"--bind {control_ip} --tenant vm --trust-domain default "
            f"--capability {capability}",
            timeout=120,
        )
        return report

    start_all()
    for machine in [control, target]:
        machine.wait_for_unit("network.target")
        machine.wait_until_succeeds(
            "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
        )

    control_ip = global_ip(control)
    target_ip = global_ip(target)
    assert control_ip and target_ip
    original_system = target.succeed("readlink -f /run/current-system").strip()
    original_sw = target.succeed("readlink -f /run/current-system/sw").strip()
    assert original_system.startswith("/nix/store/"), original_system
    assert original_sw.startswith("/nix/store/"), original_sw

    for machine, name in [(control, "control"), (target, "target")]:
        machine.succeed(
            f"head -c 32 /dev/urandom > /root/{name}-node.key && chmod 600 /root/{name}-node.key"
        )
    control_id = node_id_for_key(control, "/root/control-node.key")
    target_id = node_id_for_key(target, "/root/target-node.key")

    control.succeed("mkdir -p /root/keys /root/authorizations /root/auth-empty /root/adversary-auth")
    control.succeed(f"cp -r {fixtures}/. /root/keys/ && chmod 600 /root/keys/*.key.json")

    control_config = f"""
    [identity]
    key_path = "/root/control-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-control"

    [capabilities]
    enabled = ["desired.gitops", "transport.iroh", "store.serve", "store.pull", "exec.status"]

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

    [gitops]
    all = true
    release_authorizations_dir = "/root/authorizations"

    [gitops.build]
    pool = []
    allow_self_build = false
    allow_local_fallback = true
    max_parallel = 1
    """
    control_empty_config = control_config.replace(
        'release_authorizations_dir = "/root/authorizations"',
        'release_authorizations_dir = "/root/auth-empty"',
    ).replace(
        'root = "/var/lib/nod-control"',
        'root = "/var/lib/nod-control-empty"',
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
    enabled = [
      "desired.gitops",
      "transport.iroh",
      "store.pull",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "exec.probe",
      "exec.status",
    ]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{target_ip}"
    ipv4 = true
    ipv6 = false
    port = 4101

    [store.trust]
    trusted_nodes = ["{control_id}"]
    require_nix_signatures = false
    [store.staging]
    min_free_bytes = 0

    [authority]
    kind = "customer_held"
    coordinator_node_id = "{control_id}"
    authorization_keys = ["{customer_pub}", "{backup_pub}"]

    [gitops.pull]
    enabled = true
    actions = ["switch"]
    """
    write_file(control, "/root/control-node.toml", control_config)
    write_file(control, "/root/control-node-empty.toml", control_empty_config)
    write_file(target, "/root/target-node.toml", target_config)

    allow_policy = f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "coordinator-pull"
    actors = ["user:root", "node:{control_id}"]
    capabilities = [
      "store.pull",
      "store_pull",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "exec.status",
      "exec.probe",
      "fleet_status",
      "fleet_plan",
      "deploy_apply",
      "rollback_apply",
    ]
    effect = "allow"
    """
    write_file(target, "/root/target-allow-policy.toml", allow_policy)

    target.succeed("mkdir -p /root/fleet /nix/var/nix/profiles /run/nod-test")
    target.succeed(f"cp {flake}/flake.nix /root/fleet/flake.nix")
    target.succeed("rm -rf /var/lib/nod-target")
    control.succeed("mkdir -p /root/fleet /var/lib/nod-control /var/lib/nod-control-empty /run/nod-test")
    write_file(control, "/root/fleet/closure.sh", closure_builder)

    target_snapshot = start_target_daemon()
    target_ticket = iroh_ticket(target_snapshot)
    assert target_snapshot["node_descriptor"]["node_id"] == target_id

    switch_cmd = (
        "NOD_NODE_CONFIG=/root/control-node.toml NOD_STATE_DIR=/var/lib/nod-control "
        f"{nod} --json switch target --flake /root/fleet --action switch "
        "--strategy all --concurrency 1 --auto-rollback"
    )
    switch_empty_cmd = (
        "NOD_NODE_CONFIG=/root/control-node-empty.toml NOD_STATE_DIR=/var/lib/nod-control-empty "
        f"{nod} --json switch target --flake /root/fleet --action switch "
        "--strategy all --concurrency 1 --auto-rollback"
    )

    # Build release 1 closure and its signed authorization.
    v1_closure, v1_digest = write_flake("good-v1")
    sign_authorization(1, v1_closure, v1_digest, 1, "/root/authorizations/auth-v1.json")

    # 1. Unsigned rollout fails before sending any permit or activating.
    status, unsigned = run_json(control, switch_empty_cmd, timeout=300, expect_ok=False)
    assert status != 0, unsigned
    outcomes = ((unsigned.get("error") or {}).get("details") or {}).get("outcomes") or []
    assert any(
        outcome.get("host") == "target"
        and not outcome.get("ok")
        and "authorization" in (outcome.get("failure") or "").lower()
        for outcome in outcomes
    ), unsigned
    assert activation_rows() == []
    assert not any(
        p.get("permit_id") for p in pull_status().get("pending", [])
    )

    # 2. Compromised coordinator key: every non-authorized path is refused,
    #    `/run/current-system` stays unchanged.
    system_before = target.succeed("readlink -f /run/current-system").strip()

    report = probe_permit(target_ticket, "--permit-id adv-unsigned --sequence 1 --epoch 1")
    assert report["accepted"] is False and report["code"] == "authorization.missing", report

    auth_v1 = "/root/authorizations/auth-v1.json"
    report = probe_permit(
        target_ticket,
        f"--authorization {auth_v1} --permit-id adv-digest --sequence 1 --epoch 1 "
        f"--action switch --closure {v1_closure} --digest {'b' * 64}",
    )
    assert report["accepted"] is False and report["code"] == "authorization.digest_mismatch", report

    report = probe_permit(
        target_ticket,
        f"--authorization {auth_v1} --permit-id adv-target --sequence 1 --epoch 1 "
        f"--action switch --closure {v1_closure} --digest {v1_digest} --permit-target other-host",
    )
    assert report["accepted"] is False and report["code"] == "gitops.permit_target_mismatch", report

    report = probe_permit(
        target_ticket,
        f"--authorization {auth_v1} --permit-id adv-rollback --sequence 1 --epoch 1 --action rollback",
    )
    assert report["accepted"] is False and report["code"] == "authorization.rollback_refused", report

    # Wrong authorization target and unauthorized signer variants.
    sign_authorization(
        1, v1_closure, v1_digest, 1, "/root/adversary-auth/auth-wrong-target.json",
        target_host="other-host",
    )
    report = probe_permit(
        target_ticket,
        "--authorization /root/adversary-auth/auth-wrong-target.json --permit-id adv-auth-target "
        f"--sequence 1 --epoch 1 --action switch --closure {v1_closure} --digest {v1_digest}",
    )
    assert report["accepted"] is False and report["code"] == "authorization.target_mismatch", report

    sign_authorization(
        1, v1_closure, v1_digest, 1, "/root/adversary-auth/auth-adversary.json",
        signer="test-only-adversary",
    )
    report = probe_permit(
        target_ticket,
        "--authorization /root/adversary-auth/auth-adversary.json --permit-id adv-signer "
        f"--sequence 1 --epoch 1 --action switch --closure {v1_closure} --digest {v1_digest}",
    )
    assert report["accepted"] is False and report["code"] == "authorization.signer_unauthorized", report

    # Closed capabilities are refused before policy.
    for capability in [
        "exec.activate",
        "exec.rollback",
        "exec.command",
        "provider.run",
        "git.sync",
        "source.import",
        "store.pull",
        "store.serve",
        "exec.store",
        "exec.logs",
        "cache.status",
        "build.request",
    ]:
        cap = probe_capability(target_ticket, capability)
        assert cap["allowed"] is False, (capability, cap)
        allowed_failures = {"authorization.remote_path_closed", "capability.unavailable"}
        assert cap["error_code"] in allowed_failures, (capability, cap)
        if capability in ("exec.activate", "exec.rollback", "store.pull"):
            assert cap["error_code"] == "authorization.remote_path_closed", (capability, cap)

    # Read-only capability is allowed subject to policy.
    cap = probe_capability(target_ticket, "exec.status")
    assert cap["allowed"] is True, cap

    build = probe_kind(target_ticket, "build-lease")
    assert build.get("code") == "authorization.remote_path_closed", build
    for kind in ["policy-update", "trust-update", "revocation"]:
        report = probe_kind(target_ticket, kind)
        assert report.get("code") == "authorization.signer_unauthorized", (kind, report)
    unknown = probe_kind(target_ticket, "unknown-message")
    assert unknown.get("reply") in ("closed", "unexpected"), unknown

    system_after = target.succeed("readlink -f /run/current-system").strip()
    assert system_before == system_after
    assert activation_rows() == []
    assert pull_status()["executed_count"] == 0

    # 3. Authorized release 1 activates.
    _, switched = run_json(control, switch_cmd, timeout=300)
    assert switched["ok"] is True, switched
    rows = activation_rows()
    assert len(rows) == 1 and rows[0][0] == v1_closure and rows[0][1] == "switch", rows
    status1 = authority_status()
    assert status1["enabled"] is True and status1["highest_release"] == 1, status1
    assert status1["highest_release_binding"]["closure"] == v1_closure, status1

    # 4. Release 2 degrades: the control link is down (coordinator
    #    unreachable) while the target rolls back locally to release 1.
    v2_closure, v2_digest = write_flake("bad")
    sign_authorization(2, v2_closure, v2_digest, 2, "/root/authorizations/auth-v2.json")
    control.succeed(
        "nohup env NOD_NODE_CONFIG=/root/control-node.toml "
        "NOD_STATE_DIR=/var/lib/nod-control "
        f"{nod} --json switch target --flake /root/fleet --action switch "
        "--strategy all --concurrency 1 --auto-rollback "
        "> /run/nod-test/control-switch-v2.out 2>&1 < /dev/null & "
        "echo $! > /run/nod-test/control-switch-v2.pid"
    )
    deadline = time.time() + 120
    v2_seen = False
    while time.time() < deadline:
        rows = activation_rows()
        if any(row[0] == v2_closure for row in rows):
            v2_seen = True
            break
        time.sleep(0.2)
    assert v2_seen, activation_rows()
    control.succeed("ip link set dev eth1 down")
    deadline = time.time() + 120
    rolled_back = False
    while time.time() < deadline:
        rows = activation_rows()
        # v2 followed by a later v1 activation is the local rollback.
        v2_index = next((i for i, row in enumerate(rows) if row[0] == v2_closure), None)
        if v2_index is not None and any(row[0] == v1_closure for row in rows[v2_index + 1:]):
            latest = pull_status().get("latest_result") or {}
            if (latest.get("local_rollback") or {}).get("status") == "succeeded":
                rolled_back = True
                break
        time.sleep(0.5)
    assert rolled_back, (activation_rows(), pull_status())

    rows = activation_rows()
    v2_index = next(i for i, row in enumerate(rows) if row[0] == v2_closure)
    assert any(row[0] == v1_closure for row in rows[v2_index + 1:]), rows
    latest = pull_status()["latest_result"]
    assert latest["status"] == "failed" and latest["stage"] == "health", latest
    assert latest["local_rollback"]["status"] == "succeeded", latest
    assert target.execute("test ! -e /run/nod-test/degraded")[0] == 0
    assert authority_status()["highest_release"] == 2

    control.succeed("ip link set dev eth1 up")
    control.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    # Let the coordinator observe the failed target and its local rollback.
    deadline = time.time() + 120
    while time.time() < deadline:
        if control.execute("kill -0 $(cat /run/nod-test/control-switch-v2.pid) 2>/dev/null")[0] != 0:
            break
        time.sleep(0.5)
    else:
        control.succeed("kill $(cat /run/nod-test/control-switch-v2.pid) 2>/dev/null || true")
        raise AssertionError("coordinator switch did not finish after target local rollback")
    assert rollout_state()["phase"] in ("failed", "aborted"), rollout_state()

    # 5. Replay release 1 -> downgrade; equal release 2 different binding ->
    #    conflict; release 3 pointing at the old closure is accepted.
    report = probe_permit(
        target_ticket,
        f"--authorization {auth_v1} --permit-id replay-release1 --sequence 200 --epoch 20 "
        f"--action switch --closure {v1_closure} --digest {v1_digest}",
    )
    assert report["accepted"] is False and report["code"] == "authorization.release_downgrade", report

    sign_authorization(
        2, v1_closure, v1_digest, 2, "/root/adversary-auth/auth-release2-conflict.json"
    )
    report = probe_permit(
        target_ticket,
        "--authorization /root/adversary-auth/auth-release2-conflict.json "
        f"--permit-id equal-conflict --sequence 201 --epoch 20 "
        f"--action switch --closure {v1_closure} --digest {v1_digest}",
    )
    assert report["accepted"] is False and report["code"] == "authorization.release_conflict", report

    sign_authorization(3, v1_closure, v1_digest, 3, "/root/authorizations/auth-release3.json")
    report = probe_permit(
        target_ticket,
        "--authorization /root/authorizations/auth-release3.json "
        f"--permit-id release3-old-closure --sequence 202 --epoch 20 "
        f"--action switch --closure {v1_closure} --digest {v1_digest}",
    )
    assert report["accepted"] is True and report["queued"] is True, report
    status3 = authority_status()
    assert status3["highest_release"] == 3, status3
    assert status3["highest_release_binding"]["closure"] == v1_closure, status3

    # Duplicate permit id is still rejected.
    report = probe_permit(
        target_ticket,
        "--authorization /root/authorizations/auth-release3.json "
        f"--permit-id release3-old-closure --sequence 203 --epoch 20 "
        f"--action switch --closure {v1_closure} --digest {v1_digest}",
    )
    assert report["accepted"] is False and report["code"] == "gitops.permit_duplicate", report

    # 6. No private key bytes in target daemon state or status output.
    customer_key = json.loads(control.succeed("cat /root/keys/test-only-customer.key.json"))
    secret = customer_key["secret_key"]
    status, out = target.execute(
        f"grep -r -F {secret} /var/lib/nod-target 2>/dev/null || true",
        timeout=dt.timedelta(seconds=60),
    )
    assert out.strip() == "", out
    assert "secret_key" not in json.dumps(status3), status3
    target.succeed(f"! grep -r -F {secret} /var/lib/nod-target 2>/dev/null")

    target.succeed(f"ln -sfn {original_system} /run/current-system")
    target.execute("systemctl stop nod-target 2>/dev/null || true")
  '';
}
