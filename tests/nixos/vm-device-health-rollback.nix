# Device health, automatic local rollback, quarantine, readable findings and
# offline catch-up verification (M2.4, ADR-098).
#
# Two VMs: `coordinator` runs the relay, an OCI registry with test CA TLS,
# a local git remote and the GitOps pull-permit coordinator; `device` boots
# with firewall enabled, relay-only loopback Iroh and ~1.5 GiB RAM, and is
# declared intermittent. The coordinator flake's target closure is a copy
# derivation around a prebuilt NixOS device payload closure (no NixOS
# evaluation inside the VMs). The real payload systems carry the device
# profile, Podman unit, health contract (`/etc/nod/health.json`) and probes.
{ pkgs, nod, nodModule }:
let
  lib = pkgs.lib;
  oci = import ./lib/oci-fixture.nix { inherit pkgs; };

  busybox = pkgs.busybox;
  registryCerts =
    pkgs.runCommand "nod-vm-health-registry-certs"
      {
        nativeBuildInputs = [
          pkgs.openssl
          pkgs.coreutils
        ];
      }
      ''
        export HOME=$TMPDIR
        mkdir -p $out
        cd $out
        openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.crt \
          -days 3650 -subj "/CN=nod-vm-health-ca" \
          -addext "basicConstraints=critical,CA:TRUE" \
          -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
        openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr \
          -subj "/CN=registry" 2>/dev/null
        printf 'subjectAltName=DNS:registry\nbasicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' > server.ext
        openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
          -out server.crt -days 3650 -extfile server.ext 2>/dev/null
        rm -f ca.key server.csr server.ext ca.srl
      '';

  registryConfig = pkgs.writeText "nod-vm-health-registry-config.yml" ''
    version: 0.1
    log:
      level: warn
    storage:
      filesystem:
        rootdirectory: /var/lib/registry
      delete:
        enabled: true
    http:
      addr: :5000
      tls:
        certificate: /etc/nod-registry/server.crt
        key: /etc/nod-registry/server.key
    auth:
      htpasswd:
        realm: nod-fixture
        path: /run/nod-registry/htpasswd
  '';

  pushScript = pkgs.writeScript "nod-vm-health-push-oci.py" ''
    #!${pkgs.python3}/bin/python3
    import base64
    import ssl
    import sys
    import urllib.parse
    import urllib.request

    repo, tag, password_file, config_path, manifest_path, config_digest, layer_path, layer_digest, manifest_digest = sys.argv[1:10]
    base = "https://registry:5000"
    manifest_type = "application/vnd.oci.image.manifest.v1+json"
    password = open(password_file, "rb").read().decode()
    auth = "Basic " + base64.b64encode(("fixture:" + password).encode()).decode()
    context = ssl.create_default_context(cafile="/etc/nod-registry/ca.crt")
    opener = urllib.request.build_opener(urllib.request.HTTPSHandler(context=context))

    def request(method, url, data=None, headers=None):
        request_headers = {"Authorization": auth}
        if headers:
            request_headers.update(headers)
        req = urllib.request.Request(url, data=data, method=method, headers=request_headers)
        with opener.open(req) as response:
            response.read()
            return response

    def upload_blob(digest, path):
        response = request("POST", base + "/v2/" + repo + "/blobs/uploads/")
        location = urllib.parse.urljoin(base + "/", response.headers["Location"])
        separator = "&" if "?" in location else "?"
        url = location + separator + "digest=" + urllib.parse.quote(digest, safe=":")
        data = open(path, "rb").read()
        request(
            "PUT",
            url,
            data=data,
            headers={
                "Content-Type": "application/octet-stream",
                "Content-Length": str(len(data)),
            },
        )

    def put_manifest(reference, path):
        data = open(path, "rb").read()
        request(
            "PUT",
            base + "/v2/" + repo + "/manifests/" + reference,
            data=data,
            headers={
                "Content-Type": manifest_type,
                "Content-Length": str(len(data)),
            },
        )

    upload_blob(config_digest, config_path)
    upload_blob(layer_digest, layer_path)
    put_manifest(tag, manifest_path)
    put_manifest(manifest_digest, manifest_path)
  '';

  appScript = pkgs.writeText "nod-vm-health-app.sh" ''
    BB=${busybox}/bin/busybox
    VERSION="''${NOD_FIXTURE_VERSION:-unknown}"
    case "$VERSION" in
      crash-loop)
        echo "crash-loop image exiting"
        exit 1
        ;;
      http-500)
        while true; do
          printf 'HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' \
            | $BB nc -l -p 8080 >/dev/null 2>&1 || sleep 0.2
        done
        ;;
      *)
        $BB mkdir -p /data/www || exit 1
        if [ -f /data/counter ]; then
          n=$($BB cat /data/counter)
        else
          n=0
        fi
        n=$((n + 1))
        $BB printf '%s\n' "$n" > /data/counter
        $BB printf 'version=%s\n' "$VERSION" > /data/www/health
        $BB printf 'version=%s\n' "$VERSION" > /data/www/index.html
        exec $BB httpd -f -p 8080 -h /data/www
        ;;
    esac
  '';

  # A real NixOS device payload system: test instrumentation keeps the test
  # driver backdoor alive after switch-to-configuration; network/firewall
  # settings match the device test node so switching does not cut management or
  # the relay path. Health settings are identical across variants so all
  # variants share the same non-root closure dependencies.
  mkDevicePayload =
    { version, digest }:
    (import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = null;
      pkgs = pkgs;
      modules = [
        nodModule
        (pkgs.path + "/nixos/modules/virtualisation/qemu-vm.nix")
        (pkgs.path + "/nixos/modules/testing/test-instrumentation.nix")
        ({ lib, pkgs, ... }: {
          system.stateVersion = "24.11";
          boot.loader.grub.enable = false;
          nix.settings = {
            experimental-features = [ "nix-command" "flakes" ];
            sandbox = false;
            substituters = lib.mkForce [ ];
          };
          networking.hostName = "device";
          networking.interfaces.eth1.ipv4.addresses = [
            {
              address = "192.168.1.2";
              prefixLength = 24;
            }
          ];
          networking.extraHosts = "192.168.1.1 registry\n192.168.1.2 device";
          networking.firewall.enable = true;
          networking.firewall.allowedTCPPorts = [ ];
          networking.firewall.allowedUDPPorts = [ ];
          documentation.enable = false;
          documentation.nixos.enable = false;
          environment.systemPackages = [
            pkgs.curl
            pkgs.iproute2
            pkgs.coreutils
            pkgs.bash
            pkgs.util-linux
          ];
          environment.etc."containers/certs.d/registry:5000/ca.crt".source = "${registryCerts}/ca.crt";
          systemd.services.nod-daemon.wantedBy = lib.mkForce [ ];

          nod.daemon = {
            enable = true;
            package = nod;
          };
          nod.node = {
            identity.keyPath = "/var/lib/nod/private/node.key";
            transport.iroh.enabled = true;
            capabilities.enabled = [
              "store.pull"
              "exec.activate"
              "exec.health"
              "exec.status"
              "desired.gitops"
              "transport.iroh"
            ];
            authority.kind = "local_gitops";
            gitops.pull = {
              enabled = true;
              actions = [ "switch" ];
            };
          };
          nod.deviceProfile = {
            enable = true;
            image = {
              name = oci.repository;
              tag = version;
              digest = digest;
            };
            registryAuth = {
              username = "fixture";
              passwordFile = "/run/secrets/registry-password";
            };
            containers.web = {
              entrypoint = "${busybox}/bin/sh";
              command = [ "/app/run.sh" ];
              ports = [ { container = 8080; } ];
              volumes.data = { path = "/data"; };
              user = {
                uid = 1000;
                gid = 1000;
              };
              network = "bridge";
              restart = "always";
              resources.memoryMiB = 128;
              health = {
                http = {
                  path = "/health";
                };
                startupSecs = 8;
                startTimeoutSecs = 60;
              };
            };
          };
          virtualisation.oci-containers.containers.web.volumes = [
            "/nix/store:/nix/store:ro"
            "${appScript}:/app/run.sh:ro"
          ];
        })
      ];
    }).config.system.build.toplevel;

  prebuiltV1b = mkDevicePayload {
    version = "v1b";
    digest = oci.v1b.manifestDigest;
  };
  prebuiltCrash = mkDevicePayload {
    version = "crash-loop";
    digest = oci.crashLoop.manifestDigest;
  };
  prebuiltHttp500 = mkDevicePayload {
    version = "http-500";
    digest = oci.http500.manifestDigest;
  };
  prebuiltV4 = mkDevicePayload {
    version = "v4";
    digest = oci.v4.manifestDigest;
  };
  prebuiltV5 = mkDevicePayload {
    version = "v5";
    digest = oci.v5.manifestDigest;
  };

  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-device-health-minimal-flake";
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
  name = "nod-vm-device-health-rollback";
  globalTimeout = 2400;

  nodes.coordinator = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
    documentation.enable = false;
    documentation.nixos.enable = false;
    networking.hostName = "registry";
    networking.firewall.enable = false;
    virtualisation.memorySize = 2048;
    virtualisation.diskSize = 8192;
    virtualisation.additionalPaths = [
      prebuiltV1b
      prebuiltCrash
      prebuiltHttp500
      prebuiltV4
      prebuiltV5
      pushScript
      oci.emptyLayer
      oci.v1b.configFile
      oci.v1b.manifestFile
      oci.crashLoop.configFile
      oci.crashLoop.manifestFile
      oci.http500.configFile
      oci.http500.manifestFile
      oci.v4.configFile
      oci.v4.manifestFile
      oci.v5.configFile
      oci.v5.manifestFile
      minimalFlake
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
      pkgs.python3
      pkgs.apacheHttpd
      pkgs.distribution
      pkgs.iroh-relay
    ];
    environment.etc = {
      "nod-registry/ca.crt".source = "${registryCerts}/ca.crt";
      "nod-registry/server.crt".source = "${registryCerts}/server.crt";
      "nod-registry/server.key" = {
        source = "${registryCerts}/server.key";
        mode = "0600";
      };
    };
    nix.settings = {
      experimental-features = [ "nix-command" "flakes" ];
      sandbox = false;
      substituters = lib.mkForce [ ];
    };
    systemd.services.nod-registry = {
      description = "nod device-health fixture OCI registry";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        ExecStart = "${pkgs.distribution}/bin/registry serve ${registryConfig}";
        Restart = "no";
        StateDirectory = "registry";
        StateDirectoryMode = "0755";
      };
    };
  };

  nodes.device = { lib, pkgs, ... }: {
    system.stateVersion = "24.11";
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
    ];
    virtualisation.memorySize = 1536;
    virtualisation.diskSize = 8192;
    virtualisation.cores = 2;
    virtualisation.additionalPaths = [
      prebuiltV1b
      prebuiltCrash
      prebuiltHttp500
      prebuiltV4
      prebuiltV5
      busybox
      appScript
      registryCerts
      minimalFlake
    ];
    networking.firewall = {
      enable = true;
      allowedTCPPorts = [ ];
      allowedUDPPorts = [ ];
    };
    nix.settings = {
      experimental-features = [ "nix-command" "flakes" ];
      sandbox = false;
      substituters = lib.mkForce [ ];
    };
  };

  testScript = ''
    import base64
    import datetime as dt
    import json
    import re
    import secrets
    import time

    nod = "${nod}/bin/nod"
    registry_password = secrets.token_hex(16)
    password_file = "/run/nod-registry/password"
    htpasswd_file = "/run/nod-registry/htpasswd"
    push_script = "${pushScript}"
    layer_blob = "${oci.emptyLayer}"
    layer_digest = "${oci.emptyLayerDigest}"
    repo_path = "fixture/app"
    minimal_flake = "${minimalFlake}"
    ip_bin = "${pkgs.iproute2}/bin/ip"
    ss_bin = "${pkgs.iproute2}/bin/ss"
    curl_bin = "${pkgs.curl}/bin/curl"
    bash_bin = "${pkgs.bash}/bin/bash"
    coreutils_bin = "${pkgs.coreutils}/bin"
    gnused_bin = "${pkgs.gnused}/bin"
    iroh_relay_bin = "${pkgs.iroh-relay}/bin/iroh-relay"
    v1b_template = "${prebuiltV1b}"
    crash_template = "${prebuiltCrash}"
    http500_template = "${prebuiltHttp500}"
    v4_template = "${prebuiltV4}"
    v5_template = "${prebuiltV5}"

    images = {
        "v1b": {
            "configFile": "${oci.v1b.configFile}",
            "manifestFile": "${oci.v1b.manifestFile}",
            "configDigest": "${oci.v1b.configDigest}",
            "manifestDigest": "${oci.v1b.manifestDigest}",
        },
        "crash-loop": {
            "configFile": "${oci.crashLoop.configFile}",
            "manifestFile": "${oci.crashLoop.manifestFile}",
            "configDigest": "${oci.crashLoop.configDigest}",
            "manifestDigest": "${oci.crashLoop.manifestDigest}",
        },
        "http-500": {
            "configFile": "${oci.http500.configFile}",
            "manifestFile": "${oci.http500.manifestFile}",
            "configDigest": "${oci.http500.configDigest}",
            "manifestDigest": "${oci.http500.manifestDigest}",
        },
        "v4": {
            "configFile": "${oci.v4.configFile}",
            "manifestFile": "${oci.v4.manifestFile}",
            "configDigest": "${oci.v4.configDigest}",
            "manifestDigest": "${oci.v4.manifestDigest}",
        },
        "v5": {
            "configFile": "${oci.v5.configFile}",
            "manifestFile": "${oci.v5.manifestFile}",
            "configDigest": "${oci.v5.configDigest}",
            "manifestDigest": "${oci.v5.manifestDigest}",
        },
    }

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(machine, cmd, timeout=120, expect_ok=True):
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
        parent = path.rsplit("/", 1)[0]
        machine.succeed(f"install -d -m 755 {parent}")
        machine.succeed("cat > " + path + " <<'EOF'\n" + content + "\nEOF")

    def write_secret(machine, path, content):
        data = base64.b64encode(content.encode()).decode()
        parent = path.rsplit("/", 1)[0]
        machine.succeed(f"install -d -m 0700 {parent}")
        machine.succeed(f"printf '%s' {data} | base64 -d > {path}")
        machine.succeed(f"chmod 600 {path}")

    def pull_state():
        return json.loads(device.succeed("cat /var/lib/nod-target/private/pull-permits.json"))

    def wait_for_daemon(machine, socket, label, flake=minimal_flake, timeout=120):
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

    def start_daemon(machine, unit, config_path, socket, state_dir, policy_path=None, flake=None):
        machine.execute(f"systemctl stop {unit} 2>/dev/null || true")
        policy_arg = f"--policy {policy_path} " if policy_path else ""
        flake_arg = f"--flake {flake} " if flake else ""
        machine.succeed(
            "systemd-run --unit=" + unit + " --collect "
            "--setenv=PATH=/run/current-system/sw/bin --setenv=HOME=/root "
            f"{nod} daemon {flake_arg}--node-config {config_path} {policy_arg}"
            f"--socket {socket} --state-dir {state_dir}"
        )
        machine.wait_until_succeeds(f"test -S {socket}", timeout=90)
        return wait_for_daemon(machine, socket, unit, flake=flake or minimal_flake)

    def push_image(tag):
        image = images[tag]
        return coordinator.succeed(
            " ".join(
                [
                    push_script,
                    repo_path,
                    tag,
                    password_file,
                    image["configFile"],
                    image["manifestFile"],
                    image["configDigest"],
                    layer_blob,
                    layer_digest,
                    image["manifestDigest"],
                ]
            )
        )

    def pull_status():
        _, value = run_json(
            device,
            f"{nod} --json sync --flake {minimal_flake} --node-config /root/device-node.toml pull-status",
            timeout=60,
        )
        return value["data"]

    def daemon_status():
        _, value = run_json(
            device,
            f"{nod} --json daemon status --socket /run/nod-target.sock --flake {minimal_flake}",
            timeout=60,
        )
        return value["data"]["snapshot"]

    def wait_for(predicate, label, timeout=240, interval=1.0):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                last = predicate()
                if last:
                    return last
            except Exception as error:
                last = f"{error}"
            time.sleep(interval)
        raise AssertionError(f"timed out waiting for {label}; last={last!r}")

    def current_closure():
        return device.succeed("readlink -f /run/current-system").strip()

    def http_version():
        status, out = device.execute(
            f"{curl_bin} --connect-timeout 2 --max-time 2 -fsS http://127.0.0.1:8080/"
        )
        if status != 0:
            return None
        m = re.search(r"version=([A-Za-z0-9._-]+)", out)
        return m.group(1) if m else None

    def wait_http_version(expected, timeout=120):
        def check():
            version = http_version()
            return version == expected
        try:
            wait_for(check, f"HTTP version {expected}", timeout=timeout)
        except AssertionError:
            for cmd in [
                "podman ps -a",
                "podman port web",
                "podman logs --tail 30 web",
                "ss -ltnp",
            ]:
                status, out = device.execute(cmd)
                print(f"HTTP {expected} diagnostics ({cmd}) status={status}:\n{out}")
            raise

    def latest_result():
        return pull_status().get("latest_result")

    def wait_latest(predicate, label, timeout=300):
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
            "    nixosConfigurations.registry = {\n"
            "      config = {\n"
            "        nod = {\n"
            "          enable = true;\n"
            '          peerEndpoint = "127.0.0.1";\n'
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

    def coordinator_state():
        status, out = coordinator.execute("cat /var/lib/nod-coord/shared/state.json 2>/dev/null")
        if status != 0 or not out.strip():
            return {}
        return json.loads(out)

    def rollout_state():
        status, out = coordinator.execute(
            "cat /var/lib/nod-coord/shared/gitops-rollout.json 2>/dev/null"
        )
        if status != 0 or not out.strip():
            return {}
        return json.loads(out)

    def wait_coordinator_revision(revision, label, timeout=240):
        def check():
            state = coordinator_state()
            return (
                state.get("last_attempt_rev") == revision
                or state.get("last_verified_rev") == revision
            )
        return wait_for(check, label, timeout=timeout)

    def events_records():
        _, value = run_json(
            device,
            f"{nod} --json daemon events --socket /run/nod-target.sock --flake {minimal_flake} --tail 500",
            timeout=60,
        )
        return value["data"]["records"]

    def device_audit_text():
        status, out = device.execute("cat /var/lib/nod-target/private/audit.jsonl 2>/dev/null || true")
        return out

    def assert_no_non_loopback_listener():
        out = device.succeed(f"{ss_bin} -ltnH")
        for line in out.splitlines():
            if ":8080" in line or ":8081" in line:
                # Local address is column 4 in ss -ltnH output.
                cols = line.split()
                local = cols[3] if len(cols) > 3 else line
                assert local.startswith("127.0.0.1:") or local.startswith("[::1]:"), line

    def record_counter():
        status, out = device.execute("cat /var/lib/nod-profile/web/data/counter 2>/dev/null || true")
        if status != 0 or not out.strip():
            return None
        return int(out.strip())

    start_all()
    coordinator.wait_for_unit("network.target")
    device.wait_for_unit("network.target")
    coordinator.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    device.wait_until_succeeds(
        "ip -4 -o addr show dev eth1 scope global | grep -q inet", timeout=30
    )
    coordinator_ip = global_ip(coordinator)
    device_ip = global_ip(device)
    assert coordinator_ip == "192.168.1.1", coordinator_ip
    assert device_ip == "192.168.1.2", device_ip
    assert "registry" in device.succeed("cat /etc/hosts")

    coordinator.succeed("mkdir -p /root/fleet /srv/nod /root/remote.git /run/nod-registry")
    device.succeed("mkdir -p /root/fleet /var/lib/nod-target /run/secrets")
    coordinator.succeed(f"cp {minimal_flake}/flake.nix /root/fleet/flake.nix")
    device.succeed(f"cp {minimal_flake}/flake.nix /root/fleet/flake.nix")

    # Self-hosted relay with runtime TLS (no public relays).
    coordinator.succeed(
        "openssl req -x509 -newkey rsa:2048 -nodes -keyout /root/relay-ca.key "
        "-out /root/relay-ca.crt -days 1 -subj '/CN=nod-vm-health-relay-ca' "
        "-addext 'basicConstraints=critical,CA:TRUE' "
        "-addext 'keyUsage=critical,keyCertSign,digitalSignature'"
    )
    coordinator.succeed(
        "openssl req -newkey rsa:2048 -nodes -keyout /root/relay.key "
        "-out /root/relay.csr -subj '/CN=localhost'"
    )
    coordinator.succeed(
        "printf 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:%s\\nextendedKeyUsage=serverAuth\\nkeyUsage=critical,digitalSignature,keyEncipherment\\nbasicConstraints=critical,CA:FALSE\\n' '"
        + coordinator_ip
        + "' > /root/relay.ext"
    )
    coordinator.succeed(
        "openssl x509 -req -in /root/relay.csr -CA /root/relay-ca.crt "
        "-CAkey /root/relay-ca.key -CAcreateserial -out /root/relay.crt "
        "-days 1 -sha256 -extfile /root/relay.ext"
    )
    relay_config = (
        "enable_metrics = false\n"
        'http_bind_addr = "127.0.0.1:18080"\n'
        "[tls]\n"
        'https_bind_addr = "0.0.0.0:3443"\n'
        'cert_mode = "Manual"\n'
        'manual_cert_path = "/root/relay.crt"\n'
        'manual_key_path = "/root/relay.key"\n'
        'hostname = ["localhost"]\n'
    )
    coordinator.succeed("cat > /root/relay.toml <<'EOF'\n" + relay_config + "\nEOF")
    coordinator.succeed(
        "systemd-run --unit=nod-relay --collect --property=Type=simple "
        + iroh_relay_bin
        + " -c /root/relay.toml"
    )
    coordinator.wait_until_succeeds("ss -ltn | grep -q ':3443'", timeout=30)
    relay_cert = coordinator.succeed("cat /root/relay-ca.crt")
    device.succeed("cat > /root/relay-ca.crt <<'EOF'\n" + relay_cert + "\nEOF")
    relay_url = f"https://{coordinator_ip}:3443"

    # OCI registry: password and bcrypt htpasswd are generated at runtime.
    write_secret(coordinator, password_file, registry_password)
    coordinator.succeed(
        f"htpasswd -Bbn fixture \"$(cat {password_file})\" > {htpasswd_file}"
    )
    coordinator.succeed(f"chmod 600 {htpasswd_file}")
    coordinator.succeed("systemctl start nod-registry.service")
    coordinator.wait_for_unit("nod-registry.service", timeout=60)
    coordinator.wait_for_open_port(5000, timeout=60)
    for tag in ["v1b", "crash-loop", "http-500", "v4", "v5"]:
        push_image(tag)
    write_secret(device, "/run/secrets/registry-password", registry_password)

    coordinator.succeed("head -c 32 /dev/urandom > /root/coord-node.key && chmod 600 /root/coord-node.key")
    device.succeed("head -c 32 /dev/urandom > /root/device-node.key && chmod 600 /root/device-node.key")
    coord_id = node_id_for_key(coordinator, "/root/coord-node.key")
    device_id = node_id_for_key(device, "/root/device-node.key")

    coord_policy = """
    version = 1
    default = "deny"

    [[rules]]
    id = "root-local"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"
    """
    target_policy = f"""
    version = 1
    default = "deny"

    [[rules]]
    id = "root-local"
    actors = ["user:root"]
    capabilities = ["*"]
    effect = "allow"

    [[rules]]
    id = "coordinator-pull"
    actors = ["node:{coord_id}"]
    capabilities = [
      "store.pull",
      "store_pull",
      "exec.activate",
      "exec.health",
      "exec.probe",
      "exec.status",
      "fleet_plan",
      "fleet_status",
      "deploy_apply",
      "rollback_apply",
    ]
    effect = "allow"
    """
    write_file(coordinator, "/root/coord-policy.toml", coord_policy)
    write_file(device, "/root/device-policy.toml", target_policy)

    device_config = f"""
    [identity]
    key_path = "/root/device-node.key"

    [trust]
    tenant = "vm"
    trust_domain = "default"
    trust_anchors = ["{coord_id}"]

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
    relay_mode = "configured"
    relay_urls = ["{relay_url}"]
    relay_tls_roots = ["/root/relay-ca.crt"]
    bind_addr = "127.0.0.1"
    ipv4 = true
    ipv6 = false
    port = 4101

    [store.trust]
    trusted_nodes = ["{coord_id}"]
    require_nix_signatures = false
    [store.staging]
    min_free_bytes = 0

    [authority]
    kind = "local_gitops"

    [gitops.pull]
    enabled = true
    actions = ["switch"]
    local_rollback = true
    """
    write_file(device, "/root/device-node.toml", device_config)
    device_snapshot = start_daemon(
        device,
        "nod-target",
        "/root/device-node.toml",
        "/run/nod-target.sock",
        "/var/lib/nod-target",
        "/root/device-policy.toml",
        minimal_flake,
    )
    device_ticket = iroh_ticket(device_snapshot)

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
    relay_mode = "configured"
    relay_urls = ["{relay_url}"]
    relay_tls_roots = ["/root/relay-ca.crt"]
    bind_addr = "127.0.0.1"
    ipv4 = true
    ipv6 = false
    port = 0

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

    # P1: initial v1b closure rolls out and is Healthy.
    initial_head = commit_flake("v1b", v1b_template, "initial v1b")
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
    try:
        p1 = wait_latest(
            lambda result: result["status"] == "succeeded"
            and result["stage"] == "completed"
            and result.get("health", {}).get("verdict") == "healthy",
            "P1 healthy v1b rollout",
            timeout=300,
        )
    except AssertionError:
        _, diag = device.execute(
            f"{bash_bin} -c 'for f in /run/nod/activation-*.err /run/nod/activation-*.out /run/nod/activation-*.done; do echo ===$f; cat $f 2>/dev/null; done; systemctl --failed --no-legend --plain || true'"
        )
        print("P1 diagnostics:\n" + diag)
        print("P1 pull status:", pull_status())
        print("P1 coordinator rollout:", rollout_state())
        raise
    v1b_closure = current_closure()
    assert p1["expected_closure"] == v1b_closure, (p1, v1b_closure)
    wait_http_version("v1b")
    assert device.succeed("systemctl is-active podman-web.service").strip() == "active"
    device.succeed("systemctl is-active --quiet firewall.service")
    assert_no_non_loopback_listener()
    counter_after_p1 = record_counter()
    assert counter_after_p1 is not None and counter_after_p1 >= 1, counter_after_p1
    health_contract = json.loads(device.succeed(f"cat {v1b_closure}/etc/nod/health.json"))
    assert health_contract["schema"] == "nod-health/v1", health_contract
    assert health_contract["healthChecks"]["settleSecs"] == 8, health_contract
    assert "podman-web.service" in health_contract["healthChecks"]["systemd"]["requiredUnits"], health_contract
    assert health_contract["origins"]["podman-web.service"] == "nod.deviceProfile.containers.web", health_contract
    assert "http http://127.0.0.1:8080/health" in health_contract["origins"], health_contract

    # P2: crash-loop image: Degraded -> automatic local rollback to v1b.
    crash_head = commit_flake("crash-loop", crash_template, "crash loop")
    trigger_coordinator()
    p2 = wait_latest(
        lambda result: result["status"] == "failed"
        and result["stage"] == "health"
        and result.get("health", {}).get("verdict") == "degraded"
        and (result.get("local_rollback") or {}).get("status") == "succeeded",
        "P2 crash-loop local rollback",
        timeout=300,
    )
    assert p2["expected_closure"] != v1b_closure
    assert p2["local_rollback"]["previous_closure"] == v1b_closure, p2["local_rollback"]
    finding_settings = [f.get("setting") for f in p2.get("findings", [])]
    assert "nod.deviceProfile.containers.web" in finding_settings, p2.get("findings")
    assert any(
        "keeps restarting" in f.get("summary", "")
        for f in p2.get("findings", [])
        if f.get("setting") == "nod.deviceProfile.containers.web"
    ), p2.get("findings")
    assert current_closure() == v1b_closure, (current_closure(), v1b_closure)
    wait_http_version("v1b")
    counter_after_p2 = record_counter()
    assert counter_after_p2 is not None and counter_after_p2 > counter_after_p1, (
        counter_after_p1,
        counter_after_p2,
    )
    status_after_p2 = pull_status()
    assert status_after_p2["local_rollback"]["enabled"] is True, status_after_p2
    assert status_after_p2["local_rollback"]["in_flight"]["stage"] == "done", status_after_p2
    assert any(
        o["status"] == "succeeded" and o.get("previous_closure") == v1b_closure
        for o in status_after_p2["local_rollback"]["outcomes"]
    ), status_after_p2
    assert p2["expected_closure"] in status_after_p2["local_rollback"]["quarantine"], status_after_p2
    daemon_pull = daemon_status()["pull"]["status"]
    assert daemon_pull["latest_result"]["local_rollback"]["status"] == "succeeded", daemon_pull
    assert any(
        f.get("setting") == "nod.deviceProfile.containers.web"
        for f in daemon_pull["latest_result"].get("findings", [])
    ), daemon_pull
    records = events_records()
    assert any(
        r["event"]["type"] == "pull_local_rollback"
        and r["event"]["data"].get("outcome") == "succeeded"
        and r["event"]["data"].get("permit_id") == p2["permit_id"]
        for r in records
    ), [r["event"] for r in records if r["event"]["type"].startswith("pull")]
    assert any(
        r["event"]["type"] == "git_ops_permit_executed"
        and r["event"]["data"].get("verdict") == "degraded"
        for r in records
    )
    audit_text = device_audit_text()
    assert '"operation":"rollback"' in audit_text or '"rollback"' in audit_text, audit_text[-500:]

    # P3: re-delivering the same failed closure is refused by quarantine.
    p3_head = commit_flake(
        "crash-loop", crash_template, "re-deliver same crash loop", ("README", "same closure\n")
    )
    assert p3_head != crash_head
    trigger_coordinator()
    p3 = wait_latest(
        lambda result: result["permit_id"] != p2["permit_id"]
        and result["sequence"] > p2["sequence"]
        and result["status"] == "failed"
        and "gitops.pull_closure_quarantined" in (result.get("detail") or ""),
        "P3 quarantined refusal",
        timeout=300,
    )
    assert p3["expected_closure"] == p2["expected_closure"], (p3, p2)
    assert p3["stage"] == "activation", p3
    assert p3.get("local_rollback") is None, p3
    assert current_closure() == v1b_closure
    wait_http_version("v1b")
    assert len(pull_status()["local_rollback"]["outcomes"]) == 1

    # P4: HTTP-500 image -> readiness probe failure names health.http and rolls back.
    http_head = commit_flake("http-500", http500_template, "http 500")
    trigger_coordinator()
    p4 = wait_latest(
        lambda result: result["permit_id"] != p3["permit_id"]
        and result["status"] == "failed"
        and result["stage"] == "health"
        and (result.get("local_rollback") or {}).get("status") == "succeeded",
        "P4 HTTP-500 local rollback",
        timeout=300,
    )
    assert any(
        f.get("setting") == "nod.deviceProfile.containers.web.health.http"
        for f in p4.get("findings", [])
    ), p4.get("findings")
    assert current_closure() == v1b_closure, (current_closure(), v1b_closure)
    wait_http_version("v1b")
    status_after_p4 = pull_status()
    assert p4["expected_closure"] in status_after_p4["local_rollback"]["quarantine"]
    assert len(status_after_p4["local_rollback"]["outcomes"]) == 2, status_after_p4

    # P5: cut the network, commit v4 then v5, reconnect: only head v5 activates.
    outcomes_before = len(status_after_p4["local_rollback"]["outcomes"])
    results_before = status_after_p4["executed_count"]
    device.succeed(f"{ip_bin} route replace blackhole {coordinator_ip}/32")
    assert device.execute(f"{curl_bin} --max-time 2 http://{coordinator_ip}:5000/v2/")[0] != 0
    v4_head = commit_flake("v4", v4_template, "offline v4")
    trigger_coordinator()
    wait_coordinator_revision(v4_head, "coordinator v4 while device offline", timeout=240)
    v4_closure = None
    rollout = rollout_state()
    host_entry = (rollout.get("hosts") or {}).get("device") or {}
    v4_closure = host_entry.get("target_closure")
    v5_head = commit_flake("v5", v5_template, "offline v5")
    trigger_coordinator()
    wait_coordinator_revision(v5_head, "coordinator v5 while device offline", timeout=240)
    assert current_closure() == v1b_closure, (current_closure(), v1b_closure)
    offline_status = pull_status()
    assert offline_status["executed_count"] == results_before, offline_status
    assert len(offline_status["local_rollback"]["outcomes"]) == outcomes_before, offline_status
    assert len(pull_state()["results"]) == results_before, pull_state()["results"]
    wait_http_version("v1b")

    device.succeed(f"{ip_bin} route del {coordinator_ip}/32")
    trigger_coordinator()
    p5 = wait_latest(
        lambda result: result["sequence"] > p4["sequence"]
        and result["status"] == "succeeded"
        and result.get("health", {}).get("verdict") == "healthy",
        "P5 offline catch-up to v5",
        timeout=300,
    )
    v5_closure = p5["expected_closure"]
    assert v5_closure != v1b_closure, (v5_closure, v1b_closure)
    assert v4_closure is None or v5_closure != v4_closure, (v4_closure, v5_closure)
    assert current_closure() == v5_closure, (current_closure(), v5_closure)
    wait_http_version("v5")
    all_results = pull_status()
    assert all_results["executed_count"] == results_before + 1, all_results
    results = pull_state()["results"]
    assert len(results) == results_before + 1, results
    assert results[-1]["expected_closure"] == v5_closure, results[-1]
    assert not any(
        r.get("expected_closure") == v4_closure
        for r in results
        if v4_closure
    )
    assert device.succeed("systemctl is-active podman-web.service").strip() == "active"
    device.succeed("systemctl is-active --quiet firewall.service")
    assert_no_non_loopback_listener()
    device.succeed(f"test -x {v5_closure}/bin/switch-to-configuration")

    coordinator.execute("systemctl stop nod-coord 2>/dev/null || true")
    device.execute("systemctl stop nod-target 2>/dev/null || true")
    coordinator.execute("systemctl stop nod-relay 2>/dev/null || true")
    print("vm-device-health-rollback: all phases passed")
  '';
}
