# Base/runtime update path and boot assessment verification (DEC-4, ADR-099).
#
# Two VMs: `coordinator` runs the local GitOps coordinator and core
# store-path server; `device` boots a UEFI systemd-boot disk with boot counting
# (tries=2) and `canTouchEfiVariables = false` (firmware fallback boot path),
# and runs nod-daemon as a NixOS service. Releases are prebuilt NixOS closures
# wrapped by a copy derivation (no network, no NixOS evaluation inside the
# VMs):
#   v2: changed kernel params + base + wrapped nod package
#   v3: initrd panic (`echo c > /proc/sysrq-trigger`)
#   v4: broken nod binary (nod-daemon exits 1)
#   v5: boot-relevant change with rebootAfterBootChange = true
#
# P1 first boot is blessed and the boot counter removed with
#    canTouchEfiVariables = false and firmware fallback boot; P2 signed v2
#    release healthy, boot_change_pending, manual reboot, node key/permit/
#    rollback state unchanged; P3 v3 panic twice and
#    fallback to v2 with quarantine/boot_fallback event/audit/status and
#    re-delivery refused; P4 broken nod live switch recovered by
#    nod-boot-recover while tries remain and exhausted-with-fallback, then
#    profile moved back; P5 opt-in automatic reboot after boot-relevant
#    change and boot_verified outcome.
{ pkgs, nod, nodModule }:
let
  lib = pkgs.lib;

  deviceNodeId = "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737";
  coordNodeId = "a09aa5f47a6759802ff955f8dc2d2a14a5c99d23be97f864127ff9383455a4f0";

  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-base-update-minimal-flake";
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

  deviceKeyFile = pkgs.runCommand "nod-vm-base-update-device-key" {
    nativeBuildInputs = [ pkgs.python3 ];
  } ''
    python3 -c 'import sys; sys.stdout.buffer.write(bytes([0x11]) * 32)' > "$out"
    chmod 600 "$out"
  '';

  coordKeyFile = pkgs.runCommand "nod-vm-base-update-coord-key" {
    nativeBuildInputs = [ pkgs.python3 ];
  } ''
    python3 -c 'import sys; sys.stdout.buffer.write(bytes([0x22]) * 32)' > "$out"
    chmod 600 "$out"
  '';

  deviceNodeToml = pkgs.writeText "nod-vm-base-update-device-node.toml" ''
    [identity]
    key_path = "/var/lib/nod-test/node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["${coordNodeId}"]

    [state]
    root = "/var/lib/nod-test"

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
    bind_addr = "192.168.1.2"
    ipv4 = true
    ipv6 = false
    port = 4101

    [store.trust]
    trusted_nodes = ["${coordNodeId}"]
    require_nix_signatures = false

    [store.staging]
    min_free_bytes = 0

    [authority]
    kind = "local_gitops"

    [gitops.pull]
    enabled = true
    actions = ["switch"]
    local_rollback = true
  '';

  devicePolicyToml = pkgs.writeText "nod-vm-base-update-device-policy.toml" ''
    version = 1
    default = "deny"

    [[rules]]
    id = "root-local"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"

    [[rules]]
    id = "coordinator-pull"
    actors = ["node:${coordNodeId}"]
    capabilities = [
      "store.pull",
      "store_pull",
      "exec.activate",
      "exec.rollback",
      "exec.health",
      "exec.probe",
      "exec.status",
      "fleet_status",
      "fleet_plan",
      "deploy_apply",
      "rollback_apply",
    ]
    effect = "allow"
  '';

  nodWrappedV2 = pkgs.runCommand "nod-vm-wrapped-nod-v2" { } ''
    mkdir -p $out/bin
    cat > $out/bin/nod <<EOF
    #!/bin/sh
    exec ${nod}/bin/nod "\$@"
    EOF
    chmod +x $out/bin/nod
  '';

  nodWrappedV5 = pkgs.runCommand "nod-vm-wrapped-nod-v5" { } ''
    mkdir -p $out/bin
    cat > $out/bin/nod <<EOF
    #!/bin/sh
    exec ${nod}/bin/nod "\$@"
    EOF
    chmod +x $out/bin/nod
  '';

  nodBrokenV4 = pkgs.runCommand "nod-vm-broken-nod-v4" { } ''
    mkdir -p $out/bin
    cat > $out/bin/nod <<'EOF'
    #!/bin/sh
    exit 1
    EOF
    chmod +x $out/bin/nod
  '';

  mkDeviceModule = {
    variant,
    nodPkg,
    extraKernelParams ? [ ],
    rebootAfterBootChange ? false,
    initrdPanic ? false,
    payload ? false,
  }: { lib, pkgs, config, ... }: {
    system.stateVersion = "24.11";
    nix.enable = true;
    nix.settings = {
      experimental-features = [ "nix-command" "flakes" ];
      sandbox = false;
      substituters = lib.mkForce [ ];
    };
    boot.loader.grub.enable = false;
    boot.loader.systemd-boot.enable = true;
    boot.loader.systemd-boot.editor = false;
    boot.loader.timeout = 0;
    boot.loader.efi.canTouchEfiVariables = false;
    boot.initrd.systemd.enable = true;
    # Prebuilt closures boot without the test framework's node network
    # module; keep the device VLAN NIC named eth1 by its QEMU MAC.
    boot.initrd.services.udev.rules = lib.mkIf payload ''
      SUBSYSTEM=="net", ACTION=="add", ATTR{address}=="52:54:00:12:01:02", NAME="eth1"
    '';
    boot.kernelParams = extraKernelParams;
    boot.initrd.systemd.services = lib.mkIf initrdPanic {
      nod-initrd-panic = {
        description = "Nod boot test injected initrd panic";
        wantedBy = [ "initrd-switch-root.target" ];
        before = [ "initrd-switch-root.service" ];
        unitConfig.DefaultDependencies = false;
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${pkgs.coreutils}/bin/echo c";
          StandardOutput = "file:/proc/sysrq-trigger";
        };
      };
    };
    nod.bootAssessment = {
      enable = true;
      tries = 2;
      requiredUnits = [ "nod-daemon.service" ];
      settleSecs = 5;
      timeoutSecs = 30;
      panicRebootSecs = 5;
      rebootOnFailure = true;
      rebootAfterBootChange = rebootAfterBootChange;
    };
    environment.etc."nod-version".text = variant;
    environment.etc."nod-boot/node.toml".source = deviceNodeToml;
    environment.etc."nod-boot/node.toml".mode = "0644";
    environment.etc."nod-boot/policy.toml".source = devicePolicyToml;
    environment.etc."nod-boot/policy.toml".mode = "0644";
    networking = {
      hostName = "device";
      firewall.enable = false;
      # Prebuilt closures boot without the test framework's node network
      # module; keep the device VLAN NIC named eth1 by its QEMU MAC and give
      # it the same static address.
      interfaces.eth1 = lib.mkIf payload {
        ipv4.addresses = [
          {
            address = "192.168.1.2";
            prefixLength = 24;
          }
        ];
      };
    };
    documentation.enable = false;
    documentation.nixos.enable = false;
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
      pkgs.curl
      pkgs.jq
      pkgs.efibootmgr
    ];
    systemd.services.nod-daemon = {
      description = "Nod boot assessment device daemon";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      unitConfig = {
        OnFailure = [ "nod-boot-recover.service" ];
        StartLimitIntervalSec = "60s";
        StartLimitBurst = 5;
      };
      path = [
        pkgs.bash
        pkgs.coreutils
        pkgs.gawk
        pkgs.git
        pkgs.nix
        pkgs.util-linux
        config.systemd.package
      ];
      environment = {
        HOME = "/root";
      };
      serviceConfig = {
        Type = "simple";
        ExecStartPre = pkgs.writeShellScript "nod-vm-base-update-prestart-${variant}" ''
          ${pkgs.coreutils}/bin/install -d -m 750 /var/lib/nod-test
          if [ ! -f /var/lib/nod-test/node.key ]; then
            ${pkgs.coreutils}/bin/install -m 600 ${deviceKeyFile} /var/lib/nod-test/node.key
          fi
          echo "NOD_BOOT_MARKER ${variant}" > /dev/ttyS0
        '';
        ExecStart = "${nodPkg}/bin/nod daemon --node-config /etc/nod-boot/node.toml --policy /etc/nod-boot/policy.toml --socket /run/nod-target.sock --state-dir /var/lib/nod-test";
        Restart = "on-failure";
        RestartSec = "9s";
        KillSignal = "SIGTERM";
        TimeoutStopSec = 30;
      };
    };
  } // lib.optionalAttrs payload {
    # Match the device VM's booted filesystem/boot-loader mode: the closure
    # boots from the disk image's own store and must not expect a 9p host
    # nix-store channel or try to mount /nix/.ro-store during activation.
    virtualisation = {
      useBootLoader = true;
      useEFIBoot = true;
      mountHostNixStore = false;
    };
  };

  mkDevicePayload = args: (import (pkgs.path + "/nixos/lib/eval-config.nix") {
    system = null;
    pkgs = pkgs;
    modules = [
      nodModule
      (pkgs.path + "/nixos/modules/virtualisation/qemu-vm.nix")
      (pkgs.path + "/nixos/modules/testing/test-instrumentation.nix")
      (mkDeviceModule (args // { payload = true; }))
    ];
  }).config.system.build.toplevel;

  prebuiltV2 = mkDevicePayload {
    variant = "v2";
    nodPkg = nodWrappedV2;
    extraKernelParams = [ "nod_v2=1" ];
  };
  prebuiltV3 = mkDevicePayload {
    variant = "v3";
    nodPkg = nodWrappedV2;
    extraKernelParams = [ "nod_v2=1" ];
    initrdPanic = true;
  };
  prebuiltV4 = mkDevicePayload {
    variant = "v4";
    nodPkg = nodBrokenV4;
    extraKernelParams = [ "nod_v2=1" ];
  };
  prebuiltV5 = mkDevicePayload {
    variant = "v5";
    nodPkg = nodWrappedV5;
    extraKernelParams = [ "nod_v2=1" "nod_auto_reboot=1" ];
    rebootAfterBootChange = true;
  };
in
{
  name = "nod-vm-base-update";
  globalTimeout = 1500;

  nodes.coordinator = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    nix.enable = true;
    documentation.enable = false;
    documentation.nixos.enable = false;
    networking.hostName = "coordinator";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.diskSize = 8192;
    virtualisation.cores = 2;
    virtualisation.additionalPaths = [
      prebuiltV2
      prebuiltV3
      prebuiltV4
      prebuiltV5
      minimalFlake
      coordKeyFile
    ];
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
      pkgs.curl
      pkgs.jq
    ];
    nix.settings = {
      experimental-features = [ "nix-command" "flakes" ];
      sandbox = false;
      substituters = lib.mkForce [ ];
    };
  };

  nodes.device = { lib, pkgs, ... }: {
    imports = [
      nodModule
      (mkDeviceModule {
        variant = "v1";
        nodPkg = nod;
      })
    ];
    virtualisation.memorySize = 2048;
    virtualisation.diskSize = 10240;
    virtualisation.cores = 2;
    virtualisation.useBootLoader = true;
    virtualisation.useEFIBoot = true;
    virtualisation.efi.OVMF = pkgs.OVMF;
    virtualisation.additionalPaths = [
      prebuiltV2
      prebuiltV3
      prebuiltV4
      prebuiltV5
      minimalFlake
    ];
  };

  testScript = ''
    import datetime as dt
    import json
    import os
    import queue
    import time

    nod = "${nod}/bin/nod"
    minimal_flake = "${minimalFlake}"
    bash_bin = "${pkgs.bash}/bin/bash"
    coreutils_bin = "${pkgs.coreutils}/bin"
    gnused_bin = "${pkgs.gnused}/bin"
    coord_key_file = "${coordKeyFile}"
    coord_id = "${coordNodeId}"
    device_id = "${deviceNodeId}"
    template_v2 = "${prebuiltV2}"
    template_v3 = "${prebuiltV3}"
    template_v4 = "${prebuiltV4}"
    template_v5 = "${prebuiltV5}"

    coord_ip = "192.168.1.1"
    device_ip = "192.168.1.2"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, f"expected JSON output, got: {out!r}"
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

    def write_file(machine, path, content):
        parent = path.rsplit("/", 1)[0]
        machine.succeed(f"install -d -m 755 {parent}")
        machine.succeed("cat > " + path + " <<'EOF'\n" + content + "\nEOF")

    def drain_console(machine):
        while True:
            try:
                machine.last_lines.get_nowait()
            except queue.Empty:
                break

    def wait_marker(machine, marker, timeout=300):
        machine.wait_for_console_text(
            f"NOD_BOOT_MARKER {marker}", timeout=dt.timedelta(seconds=timeout)
        )

    def wait_for(predicate, label, timeout=300, interval=1.0):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                last = predicate()
                if last:
                    return last
            except Exception as error:
                last = str(error)
            time.sleep(interval)
        raise AssertionError(f"timed out waiting for {label}; last={last!r}")

    def wait_for_socket(machine, socket, timeout=90):
        machine.wait_until_succeeds(
            f"test -S {socket}", timeout=dt.timedelta(seconds=timeout)
        )

    def wait_for_daemon(machine, socket, label, timeout=120):
        def check():
            status, out = machine.execute(
                f"{nod} --json daemon status --socket {socket} --flake {minimal_flake}",
                timeout=dt.timedelta(seconds=30),
            )
            if status == 0:
                value = parse_json(out)
                if (
                    value.get("ok")
                    and value["data"]["snapshot"]["lifecycle"] == "running"
                ):
                    return value["data"]["snapshot"]
            return None

        return wait_for(check, label, timeout=timeout, interval=0.5)

    def iroh_ticket(snapshot):
        transports = snapshot["node_descriptor"]["transports"]
        iroh = [entry for entry in transports if entry["transport"] == "iroh"]
        assert len(iroh) == 1 and iroh[0]["ready"], transports
        ticket = iroh[0]["address"]
        assert ticket.startswith("nod-iroh:v1:"), ticket
        return ticket

    def start_daemon(machine, unit, config_path, socket, state_dir, policy_path, flake):
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon --flake {flake} --node-config {config_path} "
            f"--policy {policy_path} --socket {socket} --state-dir {state_dir}"
        )
        wait_for_socket(machine, socket)
        return wait_for_daemon(machine, socket, f"{unit} daemon running")

    def pull_status():
        _, value = run_json(
            device,
            f"{nod} --json sync --flake {minimal_flake} "
            "--node-config /etc/nod-boot/node.toml pull-status",
            timeout=60,
        )
        return value["data"]

    def latest_result():
        return pull_status().get("latest_result")

    def wait_latest(predicate, label, timeout=360):
        def check():
            result = latest_result()
            if result and predicate(result):
                return result
            return None

        return wait_for(check, label, timeout=timeout)

    def trigger_coordinator():
        coordinator.execute(
            f"{nod} --json daemon trigger --socket /run/nod-coord.sock --flake /srv/nod"
        )

    def flake_text(variant, template):
        return (
            "{\n"
            "  inputs = {};\n"
            "  outputs = { self }: let\n"
            "    mkDevice = derivation {\n"
            f'      name = "nod-device-{variant}";\n'
            '      system = "x86_64-linux";\n'
            f'      builder = "{bash_bin}";\n'
            f'      args = [ "-c" "export PATH={coreutils_bin}:{gnused_bin}; mkdir -p $out; cp -a $TEMPLATE/. $out/; chmod -R u+w $out; for f in $out/activate $out/dry-activate $out/prepare-root $out/boot.json $out/bin/switch-to-configuration; do if [ -f $f ]; then sed -i s@$TEMPLATE@$out@g $f; fi; done; chmod +x $out/bin/switch-to-configuration" ];\n'
            f'      TEMPLATE = "{template}";\n'
            "    };\n"
            "  in {\n"
            "    nixosConfigurations.device = {\n"
            "      config = {\n"
            "        nod = {\n"
            "          enable = true;\n"
            f'          peerEndpoint = "{device_ticket}";\n'
            f'          nodeId = "{device_id}";\n'
            '          availability = "intermittent";\n'
            '          tags = [ "device" ];\n'
            '          expectedCapabilities = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" ];\n'
            "          build = { };\n"
            "          rollout = { };\n"
            "          healthChecks = { systemd = { }; };\n"
            "          hooks = { };\n"
            "          daemon = { enable = false; };\n"
            "          node = {\n"
            '            capabilities.enabled = [ "desired.gitops" "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.probe" "exec.status" "transport.iroh" ];\n'
            f'            store.trust.trustedNodes = [ "{coord_id}" ];\n'
            "            store.trust.requireNixSignatures = false;\n"
            '            gitops.pull = { enabled = true; actions = [ "switch" ]; };\n'
            '            authority = { kind = "local_gitops"; };\n'
            "          };\n"
            "        };\n"
            "        system.build.toplevel = mkDevice;\n"
            "      };\n"
            "    };\n"
            "    nixosConfigurations.coordinator = {\n"
            "      config = {\n"
            "        nod = {\n"
            "          enable = true;\n"
            f'          peerEndpoint = "{coord_ip}";\n'
            f'          nodeId = "{coord_id}";\n'
            '          tags = [ "controller" ];\n'
            '          expectedCapabilities = [ "store.serve" "store.pull" ];\n'
            "          build = { };\n"
            "          rollout = { };\n"
            "          healthChecks = { systemd = { }; };\n"
            "          hooks = { };\n"
            "          daemon = { enable = true; };\n"
            "          node = {\n"
            '            capabilities.enabled = [ "desired.gitops" "transport.iroh" "store.serve" "store.pull" ];\n'
            '            gitops = { targets = [ "device" ]; flake_path = "/srv/nod"; };\n'
            "          };\n"
            "        };\n"
            "      };\n"
            "    };\n"
            "  };\n"
            "}\n"
        )

    def commit_flake(variant, template, message, extra=None):
        write_file(coordinator, "/srv/nod/flake.nix", flake_text(variant, template))
        if extra is not None:
            write_file(coordinator, "/srv/nod/" + extra[0], extra[1])
        coordinator.succeed(
            "cd /srv/nod && git add -A && "
            f"git -c user.email=nod@vm -c user.name=nod commit -m {json.dumps(message)} && "
            "git push origin main"
        )
        return coordinator.succeed("git -C /srv/nod rev-parse HEAD").strip()

    def device_audit_text():
        status, out = device.execute(
            "cat /var/lib/nod-test/private/audit.jsonl 2>/dev/null || true"
        )
        return out

    def boot_assessment_state():
        return json.loads(
            device.succeed("cat /var/lib/nod-test/private/boot-assessment.json")
        )

    def local_rollback_state():
        return json.loads(
            device.succeed("cat /var/lib/nod-test/private/pull-local-rollback.json")
        )

    def current_closure():
        return device.succeed("readlink -f /run/current-system").strip()

    def booted_closure():
        return device.succeed("readlink -f /run/booted-system").strip()

    def profile_closure():
        return device.succeed("readlink -f /nix/var/nix/profiles/system").strip()

    def loader_entries():
        out = device.succeed("ls /boot/loader/entries/nixos-*.conf 2>/dev/null || true")
        return [line.strip() for line in out.splitlines() if line.strip()]

    def entry_for_closure(closure):
        pattern = f"init={closure}/init"
        for entry in loader_entries():
            status, content = device.execute(f"cat {entry}")
            if status == 0 and pattern in content:
                return entry
        return None

    def wait_blessed(closure, label, timeout=180):
        def check():
            entry = entry_for_closure(closure)
            if entry is None:
                return None
            name = os.path.basename(entry)
            if not name.startswith("nixos-") or not name.endswith(".conf"):
                return None
            hash_part = name[len("nixos-") : -len(".conf")]
            if "+" in hash_part or "-" in hash_part:
                return None
            return entry

        return wait_for(check, label, timeout=timeout)

    def reconnect(timeout=240):
        device.connected = False
        device.wait_for_unit("multi-user.target", timeout=dt.timedelta(seconds=timeout))
        wait_for_socket(device, "/run/nod-target.sock")
        device.wait_until_succeeds(
            "systemctl is-active nod-daemon.service", timeout=dt.timedelta(seconds=120)
        )

    # Start both VMs explicitly so the device allows reboots.
    coordinator.start()
    device.start(allow_reboot=True)
    coordinator.wait_for_unit("network.target")
    device.wait_for_unit("network.target")
    coordinator.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet",
        timeout=dt.timedelta(seconds=30),
    )
    device.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet",
        timeout=dt.timedelta(seconds=30),
    )
    coordinator.wait_until_succeeds(
        f"ip -4 -o addr show dev eth1 | grep -q '{coord_ip}/'",
        timeout=dt.timedelta(seconds=30),
    )
    device.wait_until_succeeds(
        f"ip -4 -o addr show dev eth1 | grep -q '{device_ip}/'",
        timeout=dt.timedelta(seconds=30),
    )

    # P1: first boot of v1. Boot counting is active with
    # canTouchEfiVariables = false and the firmware fallback boot path; the
    # check passes and systemd-bless-boot removes the counter.
    print("P1: first boot, boot counting and bless with canTouchEfiVariables=false")
    wait_marker(device, "v1", timeout=240)
    device.wait_for_unit("multi-user.target", timeout=dt.timedelta(minutes=5))
    device.wait_for_unit("nod-daemon.service", timeout=dt.timedelta(seconds=120))
    device.wait_for_unit("nod-boot-check.service", timeout=dt.timedelta(seconds=120))
    device.wait_for_unit("systemd-bless-boot.service", timeout=dt.timedelta(seconds=180))
    device.succeed(
        "test -e /sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"
    )
    device.succeed("test -f /boot/EFI/BOOT/BOOTX64.EFI")
    device.fail("efibootmgr | grep -i 'Linux Boot Manager'")
    assert device.succeed("systemctl is-active nod-daemon.service").strip() == "active"
    assert device.succeed("systemctl is-active nod-boot-check.service").strip() == "active"
    contract = json.loads(device.succeed("cat /etc/nod/boot-assessment.json"))
    assert contract == {
        "schema": "nod-boot-assessment/v1",
        "enabled": True,
        "tries": 2,
        "requiredUnits": ["nod-daemon.service"],
        "settleSecs": 5,
        "rebootAfterBootChange": False,
    }, contract
    v1_closure = current_closure()
    assert booted_closure() == v1_closure
    v1_entry = wait_blessed(v1_closure, "P1 blessed v1 entry", timeout=90)
    assert v1_entry and "+" not in os.path.basename(v1_entry), v1_entry
    assert loader_entries(), "no loader entries"
    print("P1 passed:", v1_entry)

    # Fetch the device endpoint ticket and prepare the coordinator daemon.
    device_snapshot = wait_for_daemon(
        device, "/run/nod-target.sock", "device daemon running"
    )
    device_ticket = iroh_ticket(device_snapshot)
    assert device_snapshot["node_descriptor"]["node_id"] == device_id

    coordinator.succeed(f"install -m 600 {coord_key_file} /root/coord-node.key")
    coordinator.succeed("mkdir -p /root/fleet /srv/nod /root/remote.git /var/lib/nod-coord")
    write_file(coordinator, "/root/coord-policy.toml", """
    version = 1
    default = "deny"

    [[rules]]
    id = "root-local"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"
    """)
    coordinator_config = f"""
    [identity]
    key_path = "/root/coord-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"

    [state]
    root = "/var/lib/nod-coord"

    [capabilities]
    enabled = ["desired.gitops", "transport.iroh", "store.serve", "store.pull", "exec.status"]

    [transport.iroh]
    enabled = true
    relay_mode = "direct_only"
    bind_addr = "{coord_ip}"
    ipv4 = true
    ipv6 = false
    port = 4102

    [store.trust]
    trusted_nodes = ["{device_id}"]
    require_nix_signatures = false
    [store.serve]
    enabled = true
    [store.staging]
    min_free_bytes = 0

    [peers.device]
    node_id = "{device_id}"
    store_serve = true

    [gitops]
    remote = "origin"
    branch = "main"
    flake_path = "/srv/nod"
    interval_secs = 15
    gate_interval_secs = 0
    targets = ["device"]
    strategy = "all"
    concurrency = 1
    auto_rollback = false

    [gitops.build]
    pool = []
    allow_self_build = false
    allow_local_fallback = true
    max_parallel = 1
    """
    write_file(coordinator, "/root/coord-node.toml", coordinator_config)
    coordinator.succeed("git init --bare /root/remote.git")
    coordinator.succeed("git -C /root/remote.git symbolic-ref HEAD refs/heads/main")
    coordinator.succeed("cd /srv/nod && git init -b main")
    coordinator.succeed("cd /srv/nod && git remote add origin file:///root/remote.git")

    # P2: v2 release (changed kernel params + base + wrapped nod package),
    # healthy activation, boot_change_pending, manual reboot, state kept.
    print("P2: v2 release, boot_change_pending, manual reboot")
    # Ensure the device daemon sees the coordinator permit.
    commit_flake("v2", template_v2, "v2 base update")
    coordinator_daemon = start_daemon(
        coordinator,
        "nod-coord",
        "/root/coord-node.toml",
        "/run/nod-coord.sock",
        "/var/lib/nod-coord",
        "/root/coord-policy.toml",
        "/srv/nod",
    )
    assert coordinator_daemon["workers"]["gitops"] is True, coordinator_daemon
    trigger_coordinator()
    p2 = wait_latest(
        lambda result: result["status"] == "succeeded"
        and result["stage"] == "completed"
        and result.get("health", {}).get("verdict") == "healthy",
        "P2 healthy v2 release",
        timeout=360,
    )
    v2_closure = p2["expected_closure"]
    assert v2_closure != v1_closure
    assert current_closure() == v2_closure, (current_closure(), v2_closure)
    p2_status = pull_status()
    assert p2_status["boot_assessment"]["boot_change_pending"] is True, p2_status
    assert p2_status["boot_assessment"]["state"] == "unknown", p2_status
    v2_entry = entry_for_closure(v2_closure)
    assert v2_entry is not None, loader_entries()
    assert "+" in os.path.basename(v2_entry), v2_entry
    before_reboot = device.succeed(
        "sha256sum /var/lib/nod-test/node.key "
        "/var/lib/nod-test/private/pull-permits.json "
        "/var/lib/nod-test/private/pull-local-rollback.json"
    )

    drain_console(device)
    device.reboot()
    wait_marker(device, "v2", timeout=240)
    reconnect()
    assert current_closure() == v2_closure, (current_closure(), v2_closure)
    assert booted_closure() == v2_closure, (booted_closure(), v2_closure)
    assert profile_closure() == v2_closure, (profile_closure(), v2_closure)
    v2_entry_blessed = wait_blessed(v2_closure, "P2 blessed v2 entry", timeout=120)
    assert v2_entry_blessed, loader_entries()
    after_reboot = device.succeed(
        "sha256sum /var/lib/nod-test/node.key "
        "/var/lib/nod-test/private/pull-permits.json "
        "/var/lib/nod-test/private/pull-local-rollback.json"
    )
    assert before_reboot == after_reboot, (before_reboot, after_reboot)
    p2_after = pull_status()
    assert p2_after["boot_assessment"]["boot_change_pending"] is False, p2_after
    assert p2_after["boot_assessment"]["state"] == "consistent", p2_after
    assert device.succeed("systemctl is-active nod-daemon.service").strip() == "active"
    print("P2 passed")

    # P3: v3 release (initrd panic). Reboot: v3 panics twice, systemd-boot
    # falls back to blessed v2; reconciler quarantines v3, records boot_fallback
    # and moves the profile back. Re-delivery is refused by quarantine.
    print("P3: v3 initrd panic, automatic fallback to v2 and quarantine")
    p2_sequence = p2["sequence"]
    commit_flake("v3", template_v3, "v3 initrd panic", ("README", "v3\n"))
    trigger_coordinator()
    p3 = wait_latest(
        lambda result: result["sequence"] > p2_sequence
        and result["status"] == "succeeded"
        and result["stage"] == "completed"
        and result.get("health", {}).get("verdict") == "healthy",
        "P3 healthy live v3 activation",
        timeout=360,
    )
    v3_closure = p3["expected_closure"]
    assert v3_closure != v2_closure
    assert current_closure() == v3_closure
    assert pull_status()["boot_assessment"]["boot_change_pending"] is True

    drain_console(device)
    device.reboot()
    wait_marker(device, "v2", timeout=360)
    reconnect()
    wait_for(
        lambda: profile_closure() == v2_closure
        and booted_closure() == v2_closure
        and current_closure() == v2_closure,
        "P3 profile moved back to v2",
        timeout=240,
    )
    p3_status = wait_for(
        lambda: (
            lambda status: status
            if status["boot_assessment"].get("last_outcome")
            and status["boot_assessment"]["last_outcome"]["outcome"] == "boot_fallback"
            and status["boot_assessment"]["last_outcome"]["target_closure"]
            == v3_closure
            else None
        )(pull_status()),
        "P3 boot_fallback status",
        timeout=180,
    )
    assert p3_status["boot_assessment"]["boot_change_pending"] is False, p3_status
    state = boot_assessment_state()
    assert any(
        outcome["outcome"] == "boot_fallback"
        and outcome["target_closure"] == v3_closure
        and outcome["booted_closure"] == v2_closure
        for outcome in state["outcomes"]
    ), state
    rollback = local_rollback_state()
    assert v3_closure in rollback["quarantine"], rollback
    records = run_json(
        device,
        f"{nod} --json daemon events --socket /run/nod-target.sock --flake {minimal_flake} --tail 500",
        timeout=60,
    )[1]["data"]["records"]
    assert any(
        record["event"]["type"] == "boot_fallback"
        and record["event"]["data"].get("target") == v3_closure
        and record["event"]["data"].get("booted") == v2_closure
        for record in records
    ), [record["event"] for record in records if record["event"]["type"].startswith("boot")]
    audit_text = device_audit_text()
    assert '"operation":"rollback"' in audit_text or '"rollback"' in audit_text, audit_text[-1000:]
    assert "reason=boot_fallback" in audit_text, audit_text[-1000:]

    # Re-deliver the same v3 closure: refused by quarantine without activation.
    commit_flake(
        "v3", template_v3, "re-deliver v3", ("README2", "same closure\n")
    )
    trigger_coordinator()
    p3_quarantine = wait_latest(
        lambda result: result["sequence"] > p3["sequence"]
        and result["status"] == "failed"
        and "gitops.pull_closure_quarantined" in (result.get("detail") or ""),
        "P3 quarantined refusal",
        timeout=300,
    )
    assert p3_quarantine["expected_closure"] == v3_closure, p3_quarantine
    assert p3_quarantine["stage"] == "activation", p3_quarantine
    assert current_closure() == v2_closure
    print("P3 passed")

    # P4: v4 broken nod binary live switch. nod-boot-recover reboots while
    # tries remain, then while exhausted with a fallback available; the device
    # falls back to v2, the reconciler moves the profile back and state
    # survives.
    print("P4: v4 broken nod live switch, recovery and fallback")
    p3_sequence = p3_quarantine["sequence"]
    drain_console(device)
    device.connected = False
    commit_flake("v4", template_v4, "v4 broken nod", ("README3", "v4\n"))
    trigger_coordinator()
    wait_marker(device, "v4", timeout=300)
    wait_marker(device, "v2", timeout=480)
    reconnect()
    p4 = wait_latest(
        lambda result: result["sequence"] > p3_sequence
        and result["status"] == "failed"
        and "gitops.pull_closure_quarantined" in (result.get("detail") or ""),
        "P4 broken permit quarantined",
        timeout=240,
    )
    v4_closure = p4["expected_closure"]
    assert v4_closure != v2_closure and v4_closure != v3_closure
    p4_fallback = wait_for(
        lambda: (
            lambda status: status
            if status["boot_assessment"].get("last_outcome")
            and status["boot_assessment"]["last_outcome"]["outcome"] == "boot_fallback"
            and status["boot_assessment"]["last_outcome"]["target_closure"]
            == v4_closure
            else None
        )(pull_status()),
        "P4 boot_fallback status",
        timeout=240,
    )
    assert p4_fallback["boot_assessment"]["last_outcome"]["target_closure"] == v4_closure
    assert current_closure() == v2_closure
    assert booted_closure() == v2_closure
    assert profile_closure() == v2_closure
    rollback = local_rollback_state()
    assert v4_closure in rollback["quarantine"] and v3_closure in rollback["quarantine"]
    state = boot_assessment_state()
    assert sum(
        1 for outcome in state["outcomes"] if outcome["outcome"] == "boot_fallback"
    ) >= 2, state
    console = device.get_console_log()
    assert "nod-boot: result=recover-reboot tries_left=1" in console, console[-4000:]
    assert (
        "nod-boot: result=recover-reboot tries_left=0 fallback=available" in console
    ), console[-4000:]
    assert device.succeed("systemctl is-active nod-daemon.service").strip() == "active"
    print("P4 passed")

    # P5: v5 boot-relevant change with rebootAfterBootChange = true: healthy
    # switch records awaiting_reboot, reboots through the deployer, and the
    # next boot records boot_verified.
    print("P5: v5 opt-in automatic reboot and boot_verified")
    p4_sequence = p4["sequence"]
    drain_console(device)
    device.connected = False
    commit_flake("v5", template_v5, "v5 automatic reboot", ("README4", "v5\n"))
    trigger_coordinator()
    wait_marker(device, "v5", timeout=300)
    wait_marker(device, "v5", timeout=360)
    reconnect()
    p5 = wait_latest(
        lambda result: result["sequence"] > p4_sequence
        and result["status"] == "succeeded"
        and result["stage"] == "completed"
        and result.get("health", {}).get("verdict") == "healthy",
        "P5 v5 permit succeeded",
        timeout=300,
    )
    v5_closure = p5["expected_closure"]
    assert v5_closure != v2_closure
    assert current_closure() == v5_closure, (current_closure(), v5_closure)
    assert booted_closure() == v5_closure
    assert profile_closure() == v5_closure
    wait_for(
        lambda: (
            lambda state: state
            if state.get("awaiting_reboot") is None
            and any(
                outcome["outcome"] == "boot_verified"
                and outcome.get("target_closure") == v5_closure
                for outcome in state["outcomes"]
            )
            else None
        )(boot_assessment_state()),
        "P5 boot_verified state",
        timeout=180,
    )
    p5_status = pull_status()
    assert p5_status["boot_assessment"]["last_outcome"]["outcome"] == "boot_verified"
    assert p5_status["boot_assessment"]["boot_change_pending"] is False
    wait_blessed(v5_closure, "P5 blessed v5 entry", timeout=120)
    assert device.succeed("systemctl is-active nod-daemon.service").strip() == "active"
    print("P5 passed")

    coordinator.execute("systemctl stop nod-coord 2>/dev/null || true")
    print("vm-base-update: all phases passed")
  '';
}
