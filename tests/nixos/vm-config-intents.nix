# CFG-3 greenfield intent compiler VM check (`vm-config-intents`).
#
# One offline node: no registry, no nod package and no nod daemon. The
# hand-written base holds the store-path values (offline OCI archive, busybox
# and app script); intents set enable, ports, environment, volumes and health.
# Build-time proof compares the intent-built toplevel with a hand-written
# equivalent.
{ pkgs, lib, nod, nodModule }:
let
  oci = import ./lib/oci-fixture.nix { inherit pkgs; };
  busybox = pkgs.busybox;
  fixtureLoader = ../fixtures/config-intents/nod/loader.nix;
  templateHost = ../../templates/device-container/hosts/device.nix;

  appScript = pkgs.writeText "nod-config-intents-app.sh" ''
    BB=${busybox}/bin/busybox
    GREETING="''${NOD_GREETING:-missing}"
    $BB mkdir -p /data/www
    if [ -f /data/counter ]; then
      n=$($BB cat /data/counter)
    else
      n=0
    fi
    n=$((n + 1))
    $BB printf '%s\n' "$n" > /data/counter
    $BB printf 'greeting=%s\ncounter=%s\n' "$GREETING" "$n" > /data/www/index.html
    exec $BB httpd -f -p 8080 -h /data/www
  '';

  baseModule = { lib, ... }: {
    nod.deviceProfile.image.archive = oci.archive;
    nod.deviceProfile.containers.app = {
      entrypoint = "${busybox}/bin/sh";
      command = [ "/app/run.sh" ];
    };
    virtualisation.oci-containers.containers.app.volumes = [
      "/nix/store:/nix/store:ro"
      "${appScript}:/app/run.sh:ro"
    ];
  };

  handEquivalentModule = { lib, ... }: {
    nod.deviceProfile = {
      enable = true;
      image = {
        name = "registry:5000/fixture/app";
        tag = "archive";
      };
      environment = { NOD_GREETING = "from-intent"; };
      containers.app = {
        ports = [ { container = 8080; } ];
        volumes.data = { path = "/data"; };
        health = {
          tcpPort = 8080;
          http = {
            path = "/";
            port = 8080;
          };
        };
      };
    };
  };

  systemModules = [
    nodModule
    templateHost
    baseModule
  ];

  intentSystem = lib.nixosSystem {
    system = "x86_64-linux";
    modules = systemModules ++ [
      (import fixtureLoader { system = "device"; })
    ];
  };
  handSystem = lib.nixosSystem {
    system = "x86_64-linux";
    modules = systemModules ++ [ handEquivalentModule ];
  };

  drvPathEqual =
    intentSystem.config.system.build.toplevel.drvPath
    == handSystem.config.system.build.toplevel.drvPath;
  healthConfig = intentSystem.config.nod.healthChecks;
  healthAssertions =
    healthConfig.systemd.requiredUnits == [ "podman-app.service" ]
    && healthConfig.tcpPorts == [ 8080 ]
    && builtins.length healthConfig.httpProbes == 1
    && (builtins.head healthConfig.httpProbes).url == "http://127.0.0.1:8080/"
    && builtins.elem "podman-app.service" healthConfig.systemd.requiredUnits;
in
assert drvPathEqual;
assert healthAssertions;
{
  name = "nod-vm-config-intents";
  globalTimeout = 180;

  nodes.device = { lib, pkgs, ... }: {
    imports = [
      nodModule
      templateHost
      baseModule
      (import fixtureLoader { system = "device"; })
    ];
    system.stateVersion = "24.11";
    networking.hostName = "device";
    documentation.enable = false;
    documentation.nixos.enable = false;
    virtualisation.memorySize = 1536;
    virtualisation.diskSize = 4096;
    virtualisation.cores = 2;
    networking.firewall.enable = true;
    environment.systemPackages = [
      pkgs.curl
      pkgs.jq
      pkgs.coreutils
      pkgs.gnugrep
      pkgs.findutils
      pkgs.util-linux
      pkgs.nix
      pkgs.procps
      pkgs.iproute2
    ];
    virtualisation.additionalPaths = [
      appScript
      busybox
      oci.archive
    ];
  };

  testScript = ''
    import time

    def body():
      return device.succeed("curl -fsS http://127.0.0.1:8080/")

    device.wait_for_unit("podman-app.service", timeout=120)
    device.wait_for_open_port(8080, timeout=120)
    device.succeed("systemctl is-active --quiet podman-app.service")
    body = body()
    assert "greeting=from-intent" in body, body
    assert "counter=1" in body, body
    device.succeed("ss -ltn | grep -q ':8080 '")
    device.succeed("test -f /var/lib/nod-profile/app/data/counter")

    # Restart the container: the declared volume persists the counter.
    device.succeed("podman kill app")
    deadline = time.time() + 60
    content = ""
    while time.time() < deadline:
      content = device.succeed("curl --connect-timeout 2 --max-time 2 -fsS http://127.0.0.1:8080/ || true")
      if "counter=2" in content:
        break
      time.sleep(1)
    assert "greeting=from-intent" in content, content
    assert "counter=2" in content, content

    # Health unit from the intent health mapping is the required container unit.
    device.succeed("systemctl is-active --quiet podman-app.service")
    assert "${builtins.head intentSystem.config.nod.healthChecks.systemd.requiredUnits}" == "podman-app.service"

    # The nod package and daemon are not part of the device closure.
    closure = device.succeed("nix-store -qR /run/current-system")
    assert "${nod}" not in closure, "nod package leaked into device closure"
    device.fail("test -e /run/current-system/sw/bin/nod")
    device.fail("systemctl cat nod-daemon.service")
    print("vm-config-intents: all phases passed")
  '';
}
