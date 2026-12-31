# Device profile end-to-end verification (M2.3, ADR-097).
#
# Two offline nodes: `registry` serves a test CA TLS CNCF distribution
# registry with runtime-generated htpasswd; `device` runs the profile module
# with firewall enabled and no nod daemon. Deterministic OCI fixtures are
# built without IFD (tests/nixos/lib/oci-fixture.nix).
{ pkgs, nodModule }:
let
  lib = pkgs.lib;

  oci = import ./lib/oci-fixture.nix { inherit pkgs; };

  busybox = pkgs.busybox;

  appScript = pkgs.writeText "nod-device-profile-app.sh" ''
    BB=${busybox}/bin/busybox
    VERSION="''${NOD_FIXTURE_VERSION:-unknown}"
    GREETING="''${NOD_PROFILE_GREETING:-none}"
    if [ -n "$SECRET_TOKEN" ]; then ENVFILE=set; else ENVFILE=unset; fi
    $BB mkdir -p /data/www || exit 1
    if [ -f /data/counter ]; then
      n=$($BB cat /data/counter)
    else
      n=0
    fi
    n=$((n + 1))
    $BB printf '%s\n' "$n" > /data/counter
    uid=$($BB id -u)
    $BB cat > /data/www/index.html <<EOF
    version=$VERSION
    greeting=$GREETING
    uid=$uid
    counter=$n
    envfile=$ENVFILE
    EOF
    exec $BB httpd -f -p 8080 -h /data/www
  '';

  registryCerts =
    pkgs.runCommand "nod-vm-registry-certs"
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
          -days 3650 -subj "/CN=nod-vm-test-ca" \
          -addext "basicConstraints=critical,CA:TRUE" \
          -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
        openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr \
          -subj "/CN=registry" 2>/dev/null
        printf 'subjectAltName=DNS:registry\nbasicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' > server.ext
        openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
          -out server.crt -days 3650 -extfile server.ext 2>/dev/null
        rm -f ca.key server.csr server.ext ca.srl
      '';

  registryConfig = pkgs.writeText "nod-vm-registry-config.yml" ''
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

  pushScript = pkgs.writeScript "push-oci-fixture.py" ''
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
in
{
  name = "nod-vm-device-profile";
  globalTimeout = 1200;

  nodes = {
    registry = { lib, pkgs, ... }: {
      imports = [ ];
      system.stateVersion = "24.11";
      documentation.enable = false;
      documentation.nixos.enable = false;
      virtualisation.memorySize = 1024;
      virtualisation.diskSize = 2048;
      networking.firewall.enable = false;
      environment.systemPackages = [
        pkgs.curl
        pkgs.python3
        pkgs.apacheHttpd
        pkgs.coreutils
        pkgs.gnugrep
      ];
      virtualisation.additionalPaths = [
        pushScript
        oci.emptyLayer
        oci.v1.configFile
        oci.v1.manifestFile
        oci.v2.configFile
        oci.v2.manifestFile
        oci.archiveImage.configFile
        oci.archiveImage.manifestFile
      ];
      environment.etc = {
        "nod-registry/ca.crt".source = "${registryCerts}/ca.crt";
        "nod-registry/server.crt".source = "${registryCerts}/server.crt";
        "nod-registry/server.key" = {
          source = "${registryCerts}/server.key";
          mode = "0600";
        };
      };
      systemd.services.nod-registry = {
        description = "nod device-profile fixture OCI registry";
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

    device = { lib, pkgs, ... }: {
      imports = [ nodModule ];
      system.stateVersion = "24.11";
      documentation.enable = false;
      documentation.nixos.enable = false;
      virtualisation.memorySize = 1536;
      virtualisation.diskSize = 4096;
      virtualisation.cores = 2;
      networking.firewall.enable = true;
      environment.etc."containers/certs.d/registry:5000/ca.crt".source = "${registryCerts}/ca.crt";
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

      nod.deviceProfile = {
        enable = true;
        image = {
          name = oci.repository;
          tag = lib.mkDefault "v1";
          digest = lib.mkDefault oci.v1.manifestDigest;
        };
        registryAuth = lib.mkDefault {
          username = "fixture";
          passwordFile = "/run/secrets/registry-password";
        };
        environment = {
          NOD_PROFILE_GREETING = "hello-profile";
        };
        environmentFiles = [ "/run/secrets/app.env" ];
        containers.app = {
          entrypoint = "${busybox}/bin/sh";
          command = [ "/app/run.sh" ];
          ports = [
            { container = 8080; }
            {
              container = 8080;
              host = 8081;
              address = "0.0.0.0";
            }
          ];
          volumes.data = {
            path = "/data";
          };
          user = {
            uid = 1000;
            gid = 1000;
          };
          network = "bridge";
          restart = "always";
          resources.memoryMiB = 64;
        };
      };

      virtualisation.oci-containers.containers.app.volumes = [
        "/nix/store:/nix/store:ro"
        "${appScript}:/app/run.sh:ro"
      ];

      specialisation.v2.configuration = {
        nod.deviceProfile.image = {
          digest = oci.v2.manifestDigest;
          tag = "v2";
        };
      };

      specialisation.archive.configuration = {
        nod.deviceProfile.image = {
          digest = null;
          archive = oci.archive;
          tag = "archive";
        };
        nod.deviceProfile.registryAuth = null;
      };
    };
  };

  testScript = ''
    import base64
    import json
    import re
    import secrets
    import shlex
    import time

    v1_digest = "${oci.v1.manifestDigest}"
    v2_digest = "${oci.v2.manifestDigest}"
    v1_config = "${oci.v1.configFile}"
    v1_manifest = "${oci.v1.manifestFile}"
    v1_config_digest = "${oci.v1.configDigest}"
    v2_config = "${oci.v2.configFile}"
    v2_manifest = "${oci.v2.manifestFile}"
    v2_config_digest = "${oci.v2.configDigest}"
    layer_blob = "${oci.emptyLayer}"
    layer_digest = "${oci.emptyLayerDigest}"
    repository = "${oci.repository}"
    repo_path = "fixture/app"
    push_script = "${pushScript}"
    password_file = "/run/nod-registry/password"
    htpasswd_file = "/run/nod-registry/htpasswd"

    registry_password = secrets.token_hex(16)
    env_secret = secrets.token_hex(16)

    def write_secret(machine, path, content):
        data = base64.b64encode(content.encode()).decode()
        parent = path.rsplit("/", 1)[0]
        machine.succeed(f"install -d -m 0700 {parent}")
        machine.succeed(f"printf '%s' {data} | base64 -d > {path}")
        machine.succeed(f"chmod 600 {path}")

    def body_dict(body):
        values = {}
        for line in body.strip().splitlines():
            if "=" in line:
                key, value = line.split("=", 1)
                values[key] = value
        return values

    def read_body(machine, url="http://127.0.0.1:8080/"):
        return body_dict(machine.succeed(f"curl -fsS {url}"))

    def push_image(tag, config_path, manifest_path, config_digest, manifest_digest):
        return registry.succeed(
            " ".join(
                [
                    push_script,
                    repo_path,
                    tag,
                    password_file,
                    config_path,
                    manifest_path,
                    config_digest,
                    layer_blob,
                    layer_digest,
                    manifest_digest,
                ]
            )
        )

    def switch_to(path):
        device.succeed(f"{path}/bin/switch-to-configuration test")

    def wait_body(predicate, label, timeout=120):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            status, out = device.execute(
                "curl --connect-timeout 2 --max-time 2 -fsS http://127.0.0.1:8080/"
            )
            if status == 0:
                try:
                    last = body_dict(out)
                    if predicate(last):
                        return last
                except Exception as error:
                    last = f"{error}: {out!r}"
            time.sleep(0.5)
        ps = device.execute(
            "podman ps -a --format '{{.ID}} {{.Status}} {{.Ports}}' 2>&1"
        )[1]
        logs = device.execute("podman logs --tail 30 app 2>&1")[1]
        unit = device.execute(
            "systemctl status podman-app.service --no-pager -l 2>&1 | tail -25"
        )[1]
        listen = device.execute("ss -lntp 2>&1 | grep -E ':8080|:8081' || true")[1]
        raise AssertionError(
            f"timed out waiting for {label}; last={last!r}\n"
            f"ps:\n{ps}\nlogs:\n{logs}\nunit:\n{unit}\nlisten:\n{listen}"
        )

    def assert_secret_absent(machine, label, command, secret):
        status, out = machine.execute(command)
        if secret in out:
            raise AssertionError(f"{label} leaked the random secret")

    def assert_secret_not_in_etc(machine, label, secret):
        status, out = machine.execute(
            f"grep -R -F -- {shlex.quote(secret)} /etc 2>/dev/null || true"
        )
        if secret in out:
            raise AssertionError(f"{label} leaked the random secret")

    start_all()
    registry.wait_for_unit("multi-user.target")
    device.wait_for_unit("multi-user.target")

    # Phase 1: boot without runtime secrets. The unit retries and never stays
    # failed; upstream login fails because passwordFile is absent.
    device.wait_until_succeeds(
        "test $(systemctl show podman-app.service -p NRestarts --value) -gt 0",
        timeout=90,
    )
    device.wait_until_succeeds(
        "journalctl -u podman-app.service -b --no-pager | grep -q 'login failed'",
        timeout=90,
    )
    active, active_out = device.execute("systemctl is-active podman-app.service")
    assert active_out.strip() != "active", active_out
    failed, failed_out = device.execute("systemctl is-failed podman-app.service")
    assert failed != 0, f"unit stayed failed: {failed_out}"
    assert "failed" not in active_out.strip(), active_out

    # Start the registry with runtime-generated htpasswd (bcrypt) and push the
    # deterministic v1/v2 OCI images.
    write_secret(registry, password_file, registry_password)
    registry.succeed("install -d -m 0700 /run/nod-registry")
    registry.succeed(
        f"htpasswd -Bbn fixture \"$(cat {password_file})\" > {htpasswd_file}"
    )
    registry.succeed(f"chmod 600 {htpasswd_file}")
    registry.succeed("systemctl start nod-registry.service")
    registry.wait_for_unit("nod-registry.service", timeout=60)
    registry.wait_for_open_port(5000, timeout=60)
    push_image("v1", v1_config, v1_manifest, v1_config_digest, v1_digest)
    push_image("v2", v2_config, v2_manifest, v2_config_digest, v2_digest)

    # Phase 2: runtime secrets start the pinned v1 digest.
    write_secret(device, "/run/secrets/registry-password", registry_password)
    write_secret(device, "/run/secrets/app.env", f"SECRET_TOKEN={env_secret}\n")
    device.succeed("systemctl restart podman-app.service")
    device.wait_for_unit("podman-app.service", timeout=180)
    body = wait_body(lambda b: b.get("counter") == "1", "v1 start")
    assert body.get("version") == "v1", body
    assert body.get("greeting") == "hello-profile", body
    assert body.get("uid") == "1000", body
    assert body.get("envfile") == "set", body
    container = json.loads(device.succeed("podman inspect app --format json"))[0]
    assert container["HostConfig"]["Memory"] == 64 * 1024 * 1024, container["HostConfig"]
    image_name = container.get("ImageName") or container.get("Config", {}).get("Image") or ""
    image_id = container.get("Image", "")
    v1_image_id = v1_config_digest.split(":", 1)[1]
    names = device.succeed("podman ps --format '{{.Image}}'").strip().splitlines()
    assert (
        v1_image_id in image_id
        or v1_digest in image_name
        or any(
            v1_image_id in name or v1_digest in name
            for name in names
        )
    ), (image_name, image_id, names)
    stat = device.succeed(
        "stat -c '%u:%g %a' /var/lib/nod-profile/app/data/counter"
    ).strip()
    assert stat == "1000:1000 644", stat
    stat_dir = device.succeed(
        "stat -c '%u:%g %a' /var/lib/nod-profile/app/data"
    ).strip()
    assert stat_dir == "1000:1000 750", stat_dir

    # Phase 3: loopback default is not reachable from the other node; an
    # explicit 0.0.0.0 port is. The device firewall is enabled.
    registry.succeed("curl -fsS http://device:8081/ | grep -q 'version=v1'")
    status, _ = registry.execute("curl -fsS --connect-timeout 2 http://device:8080/")
    assert status != 0, "loopback 8080 must not be reachable from another node"
    device.succeed("systemctl is-active --quiet firewall.service")

    # Phase 4: podman kill restarts the container; the volume counter
    # increments and data survives.
    device.succeed("podman kill app")
    body = wait_body(
        lambda b: b.get("counter") == "2" and b.get("version") == "v1",
        "restart after podman kill",
        timeout=45,
    )
    assert body.get("uid") == "1000", body

    # Phase 5: move tag v1 to v2 content, remove the local image, restart:
    # the profile still pulls v1 by digest.
    push_image("v1", v2_config, v2_manifest, v2_config_digest, v2_digest)
    registry.succeed(
        f"curl -fsS --cacert /etc/nod-registry/ca.crt -u fixture:$(cat {password_file}) "
        f"-H 'Accept: application/vnd.oci.image.manifest.v1+json' "
        f"https://registry:5000/v2/{repo_path}/manifests/v1 | sha256sum | grep -q '^{v2_digest.split(':', 1)[1]}'"
    )
    device.succeed("systemctl stop podman-app.service")
    device.succeed("podman images -q | xargs -r podman image rm -f")
    assert device.succeed("podman images -q").strip() == "", "local images were not removed"
    device.succeed("systemctl start podman-app.service")
    device.wait_for_unit("podman-app.service", timeout=180)
    body = wait_body(lambda b: b.get("counter") == "3" and b.get("version") == "v1", "digest pin after tag move")

    # Phase 6: v2 specialization runs the new image and keeps data.
    switch_to("/run/booted-system/specialisation/v2")
    device.wait_for_unit("podman-app.service", timeout=180)
    body = wait_body(lambda b: b.get("counter") == "4" and b.get("version") == "v2", "v2 specialization")

    # Phase 7: registry stopped; switch back to booted v1: starts offline from
    # the local image.
    registry.succeed("systemctl stop nod-registry.service")
    registry.wait_until_succeeds("! systemctl is-active --quiet nod-registry.service")
    switch_to("/run/booted-system")
    device.wait_for_unit("podman-app.service", timeout=180)
    body = wait_body(lambda b: b.get("counter") == "5" and b.get("version") == "v1", "offline switch to v1")

    # Phase 8: archive specialization loads the store archive offline.
    switch_to("/run/booted-system/specialisation/archive")
    device.wait_for_unit("podman-app.service", timeout=180)
    body = wait_body(lambda b: b.get("counter") == "6" and b.get("version") == "archive", "offline archive")

    # Phase 9: secret leak checks and root-only auth.json.
    for secret in (registry_password, env_secret):
        assert_secret_absent(device, "device journal", "journalctl -b --no-pager", secret)
        assert_secret_absent(device, "device systemctl show", "systemctl show podman-app.service", secret)
        assert_secret_not_in_etc(device, "device /etc", secret)
        assert_secret_absent(registry, "registry journal", "journalctl -b --no-pager", secret)
        assert_secret_not_in_etc(registry, "registry /etc", secret)
    auth_stat = device.succeed("stat -c '%a %u:%g' /run/containers/0/auth.json").strip()
    assert auth_stat == "600 0:0", auth_stat

    # Phase 10: the nod package/daemon is not part of the device closure.
    closure = device.succeed("nix-store -qR /run/current-system")
    assert not re.search(
        r"/[a-z0-9]{32}-nod-[0-9]", closure
    ), "nod package leaked into device closure"
    device.fail("systemctl cat nod-daemon.service")
    device.fail("test -e /run/current-system/sw/bin/nod")
    print("vm-device-profile: all phases passed")
  '';
}
