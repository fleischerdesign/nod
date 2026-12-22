# Real fleet verification for P2.
#
# Real: two NixOS VMs with systemd, sshd, the nod NixOS module, the UDS control
# protocol, the SSH bridge, nix build, nix copy, the SSH deployer, rollback,
# the target deployment lock, and the health probe.
# Simulated: each flake host's system.build.toplevel is a tiny fake closure whose
# bin/switch-to-configuration records an activation marker instead of rebuilding
# NixOS; the flake host metadata is a plain attrset so the fixture stays fast
# and needs no network or nixpkgs input inside the VM.
{ pkgs, nod, nodModule }:
let
  system = pkgs.stdenv.hostPlatform.system;
  nodBin = "${nod}/bin/nod";
  flockBin = "${pkgs.util-linux}/bin/flock";
  sleepBin = "${pkgs.coreutils}/bin/sleep";
  trueBin = "${pkgs.coreutils}/bin/true";
  bashBin = "${pkgs.bash}/bin/bash";
  coreutilsPath = "${pkgs.coreutils}";

  switchScript = ''
    #!/bin/sh
    set -euo pipefail
    mkdir -p /run/nod-test
    closure="$(basename "$(dirname "$(dirname "$0")")")"
    printf '%s %s\n' "$closure" "$1" >> /run/nod-test/activations.log
    printf '%s %s\n' "$closure" "$1" > /run/nod-test/last-activation
  '';

  fakeClosureScript = ''
    set -euo pipefail
    mkdir -p "$out/bin"
    cat > "$out/bin/switch-to-configuration" <<'SH'
    ${switchScript}
    SH
    chmod +x "$out/bin/switch-to-configuration"
  '';

  mkFakeClosure = version: builtins.derivation {
    name = "nod-test-closure-${version}";
    inherit system;
    builder = bashBin;
    PATH = "${pkgs.coreutils}/bin";
    args = [ "-e" "-c" fakeClosureScript ];
  };

  closureV1 = mkFakeClosure "v1";
  closureV2 = mkFakeClosure "v2";

  hostConfig = hostName: targetHost: sshUser: closureVersion: ''
    nixosConfigurations.${hostName} = {
      config = {
        nod = {
          enable = true;
          targetHost = "${targetHost}";
          user = "${sshUser}";
          role = "server";
          tags = [ "vm-test" ];
          dependsOn = [];
          description = "";
          ssh = { user = "${sshUser}"; port = 22; };
          build = {};
          rollout = { dependsOn = []; };
          healthChecks = { systemd = {}; };
          hooks = {};
          daemon = {
            enable = true;
            socket = "/run/nod/daemon.sock";
            targets = [ "${hostName}" ];
          };
        };
        system.build.toplevel = builtins.derivation {
          name = "nod-test-closure-${closureVersion}";
          system = "${system}";
          builder = "${bashBin}";
          PATH = "${coreutilsPath}/bin";
          args = [ "-e" "-c" ${builtins.toJSON fakeClosureScript} ];
        };
      };
    };
  '';

  fleetFlake = pkgs.writeTextFile {
    name = "nod-vm-fleet-flake";
    destination = "/flake.nix";
    text = ''
      {
        inputs = {};
        outputs = { self }: {
          ${hostConfig "target" "target" "root" "v1"}
          ${hostConfig "target-reader" "target" "reader" "v1"}
          ${hostConfig "target-denied" "target" "denied" "v1"}
        };
      }
    '';
  };
in
{
  name = "nod-vm-fleet";

  nodes.control = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;

    environment.systemPackages = [
      nod
      pkgs.openssh
      pkgs.nix
      pkgs.git
      pkgs.util-linux
      pkgs.coreutils
      pkgs.bash
      pkgs.gawk
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];
  };

  nodes.target = { lib, pkgs, ... }: {
    imports = [ nodModule ];

    system.stateVersion = "24.11";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.additionalPaths = [ closureV1 closureV2 ];

    services.openssh = {
      enable = true;
      settings = {
        PasswordAuthentication = false;
        KbdInteractiveAuthentication = false;
        PermitRootLogin = "prohibit-password";
      };
    };
    security.sudo.enable = true;

    environment.systemPackages = [
      nod
      pkgs.openssh
      pkgs.nix
      pkgs.git
      pkgs.util-linux
      pkgs.coreutils
      pkgs.bash
      pkgs.gawk
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;
    nix.settings.substituters = lib.mkForce [ ];

    users.groups.reader = { };
    users.groups.denied = { };
    users.users.reader = {
      isNormalUser = true;
      group = "reader";
      extraGroups = [ "nod" ];
    };
    users.users.denied = {
      isNormalUser = true;
      group = "denied";
      extraGroups = [ "nod" ];
    };

    environment.etc."nod/policy.toml".text = ''
      version = 1
      default = "deny"

      [[rules]]
      id = "daemon-service"
      actors = ["user:nod"]
      capabilities = ["sync_apply", "provider_apply"]
      effect = "allow"

      [[rules]]
      id = "reader-trigger"
      actors = ["user:reader"]
      capabilities = ["daemon_trigger"]
      scope = { hosts = ["web-*"] }
      effect = "allow"

      [[rules]]
      id = "denied-trigger"
      actors = ["user:denied"]
      capabilities = ["daemon_trigger"]
      effect = "deny"
    '';

    nod = {
      enable = true;
      targetHost = "target";
      role = "server";
      tags = [ "vm-test" ];
      daemon = {
        enable = true;
        package = nod;
        flakePath = "${fleetFlake}";
        policyFile = "/etc/nod/policy.toml";
        stateDir = "/var/lib/nod";
        socket = "/run/nod/daemon.sock";
        interval = 60;
        gateInterval = 0;
        targets = [ "target" ];
        timeoutStopSec = 30;
      };
    };
  };

  testScript = ''
    import datetime as dt
    import json
    import time

    nod = "${nodBin}"
    flock = "${flockBin}"
    sleep_bin = "${sleepBin}"
    true_bin = "${trueBin}"
    fleet_flake = "${fleetFlake}"
    closure_v1 = "${closureV1}"
    closure_v2 = "${closureV2}"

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

    def wait_for_json(machine, cmd, predicate, label, timeout=120):
        deadline = time.time() + timeout
        last = None
        wait_timeout = dt.timedelta(seconds=timeout)
        while time.time() < deadline:
            status, out = machine.execute(cmd, timeout=wait_timeout)
            if status == 0:
                try:
                    value = parse_json(out)
                    if predicate(value):
                        return value
                except Exception as error:
                    last = f"{error}: {out!r}"
            else:
                last = f"status {status}: {out!r}"
            time.sleep(0.25)
        raise AssertionError(f"timed out waiting for {label}; last={last}")

    def wait_for_state_health(machine, host, verdict, reason=None, timeout=60):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            status, out = machine.execute("cat /var/lib/nod/state.json")
            if status == 0:
                try:
                    state = json.loads(out)
                    health = state.get("hosts", {}).get(host, {}).get("health")
                    if health and health.get("verdict") == verdict:
                        if reason is None or health.get("reason") == reason:
                            return state
                        last = health
                except Exception as error:
                    last = f"{error}: {out!r}"
            else:
                last = f"status {status}: {out!r}"
            time.sleep(0.25)
        raise AssertionError(
            f"timed out waiting for {host} health {verdict}/{reason}; last={last}"
        )

    start_all()

    control.wait_for_unit("network.target")
    target.wait_for_unit("sshd.service")
    target.wait_for_unit("nod-daemon.service")
    target.wait_until_succeeds("test -S /run/nod/daemon.sock")
    socket_owner = target.succeed("stat -c '%U:%G' /run/nod/daemon.sock").strip()
    assert socket_owner == "nod:nod", f"socket owner is {socket_owner}, expected nod:nod"
    service_user = target.succeed("systemctl show -p User --value nod-daemon.service").strip()
    assert service_user == "nod", f"daemon service user is {service_user}, expected nod"

    control.succeed("mkdir -p /root/.ssh && chmod 700 /root/.ssh")
    control.succeed(
        'ssh-keygen -t ed25519 -N "" -f /root/.ssh/id_ed25519 -q'
    )
    pubkey = control.succeed("cat /root/.ssh/id_ed25519.pub").strip()
    control.succeed(
        "cat > /root/.ssh/config <<'EOF'\nHost *\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  IdentityFile /root/.ssh/id_ed25519\nEOF\nchmod 600 /root/.ssh/config"
    )

    target.succeed("mkdir -p /root/.ssh && chmod 700 /root/.ssh")
    target.succeed(
        "printf '%s\\n' '" + pubkey + "' > /root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys"
    )
    target.succeed("mkdir -p /home/reader/.ssh && chmod 700 /home/reader/.ssh")
    target.succeed(
        "printf '%s\\n' '" + pubkey + "' > /home/reader/.ssh/authorized_keys && chmod 600 /home/reader/.ssh/authorized_keys && chown -R reader:reader /home/reader/.ssh"
    )
    target.succeed("mkdir -p /home/denied/.ssh && chmod 700 /home/denied/.ssh")
    target.succeed(
        "printf '%s\\n' '" + pubkey + "' > /home/denied/.ssh/authorized_keys && chmod 600 /home/denied/.ssh/authorized_keys && chown -R denied:denied /home/denied/.ssh"
    )

    control.wait_until_succeeds(
        "ssh -o BatchMode=yes -o ConnectTimeout=5 root@target true"
    )
    control.wait_until_succeeds(
        "ssh -o BatchMode=yes -o ConnectTimeout=5 reader@target true"
    )
    control.wait_until_succeeds(
        "ssh -o BatchMode=yes -o ConnectTimeout=5 denied@target true"
    )

    status = wait_for_json(
        control,
        f"{nod} --json daemon status --host target --flake {fleet_flake}",
        lambda value: value.get("ok")
        and value["data"]["snapshot"]["lifecycle"] == "running",
        "remote daemon running over SSH bridge",
    )
    assert status["data"]["snapshot"]["state_dir"] == "/var/lib/nod"

    paused = run_json(
        control,
        f"{nod} --json daemon pause --host target --flake {fleet_flake}",
    )
    assert paused["data"]["paused"] is True
    status = run_json(
        control,
        f"{nod} --json daemon status --host target --flake {fleet_flake}",
    )
    assert status["data"]["snapshot"]["paused"] is True
    resumed = run_json(
        control,
        f"{nod} --json daemon resume --host target --flake {fleet_flake}",
    )
    assert resumed["data"]["paused"] is False
    triggered = run_json(
        control,
        f"{nod} --json daemon trigger --host target --flake {fleet_flake}",
    )
    assert triggered["data"]["outcome"] in ("started", "queued"), triggered

    reader_status = run_json(
        control,
        f"{nod} --json daemon status --host target-reader --flake {fleet_flake}",
    )
    assert reader_status["ok"] is True
    reader_trigger = run_json(
        control,
        f"{nod} --json daemon trigger --host target-reader --flake {fleet_flake}",
    )
    assert reader_trigger["data"]["outcome"] in ("started", "queued"), reader_trigger

    denied_status = run_json(
        control,
        f"{nod} --json daemon status --host target-denied --flake {fleet_flake}",
    )
    assert denied_status["ok"] is True
    status_code, out = control.execute(
        f"{nod} --json daemon trigger --host target-denied --flake {fleet_flake}"
    )
    assert status_code == 1, f"remote unauthorized trigger exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["kind"] == "auth", value["error"]
    assert value["error"]["code"] == "control.unauthorized", value["error"]

    target.succeed("mkdir -p /nix/var/nix/profiles /run/nod-test")
    target.succeed(f"ln -sfn {closure_v1} /nix/var/nix/profiles/system-10-link")
    target.succeed(f"ln -sfn {closure_v2} /nix/var/nix/profiles/system-11-link")
    target.succeed("ln -sfn system-11-link /nix/var/nix/profiles/system")

    # Warm the fake closure through the same nix build invocation the evaluator
    # uses. The deployment below still runs its own real evaluator/build/copy
    # path; this makes failures in the flake fixture visible before deploy.
    built = False
    for attempt in range(1, 4):
        status, out = control.execute(
            f"nix build --json --no-link {fleet_flake}#nixosConfigurations.target.config.system.build.toplevel 2>&1"
        )
        if status == 0:
            built = True
            break
        time.sleep(0.5)
    if not built:
        print(out)
        print(control.execute("journalctl -u nix-daemon --no-pager -n 200 2>&1")[1])
        raise AssertionError("direct nix build failed after 3 attempts")
    switched = run_json(
        control,
        f"{nod} --json switch target --flake {fleet_flake} --strategy all --concurrency 1",
        timeout=dt.timedelta(seconds=300),
    )
    assert switched["ok"] is True
    assert switched["data"]["outcomes"][0]["host"] == "target"
    assert switched["data"]["outcomes"][0]["ok"] is True, switched["data"]["outcomes"][0]
    activations = target.succeed("cat /run/nod-test/activations.log")
    assert "nod-test-closure-v1" in activations, activations
    assert " switch" in activations, activations
    profile = target.succeed("readlink -f /nix/var/nix/profiles/system").strip()
    assert "nod-test-closure-v1" in profile, profile

    rolled_back = run_json(
        control,
        f"{nod} --json rollback target --flake {fleet_flake}",
        timeout=dt.timedelta(seconds=300),
    )
    assert rolled_back["ok"] is True
    assert rolled_back["data"]["rolled_back"] is True
    activations = target.succeed("cat /run/nod-test/activations.log")
    assert "nod-test-closure-v2" in activations, activations
    profile = target.succeed("readlink -f /nix/var/nix/profiles/system").strip()
    assert "nod-test-closure-v2" in profile, profile

    target.systemctl("stop nod-daemon.service")
    target.wait_until_fails("systemctl is-active --quiet nod-daemon.service")
    target.succeed("mkdir -p /run/nod")
    target.succeed(
        f"systemd-run --unit=hold-nod-lock --collect --property=Type=simple {flock} /run/nod/deploy.lock {sleep_bin} 300"
    )
    target.wait_until_succeeds(
        f"test -e /run/nod/deploy.lock && ! {flock} -n /run/nod/deploy.lock {true_bin}"
    )

    status_code, out = control.execute(
        f"{nod} --json switch target --flake {fleet_flake} --strategy all --concurrency 1",
        timeout=dt.timedelta(seconds=300),
    )
    assert status_code == 4, f"busy deploy exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["kind"] == "busy", value["error"]
    assert value["error"]["code"] == "host.busy", value["error"]
    assert value["error"]["retryable"] is True, value["error"]

    target.succeed(
        "mkdir -p /var/lib/nod && cat > /var/lib/nod/state.json <<'EOF'\n"
        '{"version":2,"repo":"origin/main","branch":"main","last_attempt_rev":"rev1","last_applied_rev":"rev1","last_verified_rev":null,"verified_at":null,"last_verification_at":null,"consecutive_failures":0,"backoff_until":null,"backoff_rev":null,"in_progress":null,"saved_at":null,"hosts":{}}\n'
        "EOF"
    )
    target.systemctl("start nod-daemon.service")
    target.wait_for_unit("nod-daemon.service")
    state = wait_for_state_health(
        target, "target", "unverified", "deployment in progress"
    )
    health = state["hosts"]["target"]["health"]
    assert health["verdict"] == "unverified", health
    assert health["reason"] == "deployment in progress", health

    target.systemctl("stop hold-nod-lock.service")
    target.wait_until_succeeds(f"{flock} -n /run/nod/deploy.lock {true_bin}")
    target.systemctl("stop nod-daemon.service")
  '';
}
