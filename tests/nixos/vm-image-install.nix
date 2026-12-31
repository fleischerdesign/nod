# Self-installing device image end-to-end verification (M2.1, ADR-096).
#
# P1: raw installer image boots on UEFI, installs to a blank 4 GiB target and
#     exits on reboot.
# P2a: target-only fresh UEFI boot verifies hostname, current-system, labels,
#      GPT types, systemd-boot files, store verification, nod-daemon, first-boot
#      node key mode/owner/time, installed.json, no installer disk and no network.
# P2b: target plus pristine installer image read-only re-boots; same toplevel
#      and node id. Image manifest/checksum/scan checks also run here.
# P3: qcow2 installer medium + overlay on the installed target reports
#     already-installed, powers off and leaves the target overlay unchanged.
# P4: qcow2 medium + GPT-only host disk refuses target-not-empty and leaves the
#     disk unchanged after a forced crash.
# P5: qcow2 medium + two blank disks refuses ambiguous-target with no writes.
{ pkgs, nod, nodModule }:
let
  lib = pkgs.lib;

  payloadConfig = (import (pkgs.path + "/nixos/lib/eval-config.nix") {
    system = null;
    pkgs = pkgs;
    modules = [
      nodModule
      "${pkgs.path}/nixos/modules/testing/test-instrumentation.nix"
      ({ ... }: {
        system.stateVersion = "24.11";
        networking.hostName = "nod-device";
        networking.useDHCP = false;
        networking.firewall.enable = false;
        documentation.enable = false;
        documentation.nixos.enable = false;

        environment.systemPackages = [
          pkgs.coreutils
          pkgs.util-linux
          pkgs.findutils
          pkgs.gnugrep
          pkgs.gawk
          pkgs.jq
          pkgs.openssl
          pkgs.nix
          pkgs.gptfdisk
        ];

        boot.kernelParams = [
          "console=tty0"
          "console=ttyS0"
        ];
        boot.initrd.availableKernelModules = [
          "virtio_pci"
          "virtio_blk"
          "virtio_scsi"
          "virtio_console"
          "sd_mod"
          "ext4"
          "vfat"
        ];
        boot.kernelModules = [
          "virtio_console"
          "virtio_pci"
          "virtio_blk"
        ];
        boot.loader.timeout = 0;

        nix.settings = {
          experimental-features = [ "nix-command" "flakes" ];
          sandbox = false;
          substituters = lib.mkForce [ ];
          trusted-public-keys = lib.mkForce [
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
          ];
        };

        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.keyPath = "/var/lib/nod/private/node.key";
          trust = {
            tenant = "acme";
            trustDomain = "default";
            trustAnchors = [
              "ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1"
            ];
          };
          enrollment = {
            tokenFile = "/var/lib/nod/private/enrollment.token";
            coordinatorNodeId = "ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c";
            trustAnchor = "ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c";
            coordinatorAddresses = [ "nod-iroh:v1:image-seed-test" ];
            remote = true;
            displayLabel = "Image Device";
          };
          transport.iroh = {
            enabled = true;
            bindAddr = "127.0.0.1";
            ipv4 = true;
            ipv6 = false;
            port = 0;
          };
          coordinator = {
            enabled = true;
            nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
            trustAnchor = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          };
          policy.trustAnchors = [
            "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"
          ];
          store.trust.trustedNixKeys = [
            "store-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
          ];
          cache.trust.trustedNixKeys = [
            "cache-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
          ];
        };

        nod.deviceImage = {
          enable = true;
          baseName = "nod-device";
          install = {
            unattended = true;
            overwrite = "empty-only";
            afterInstall = "reboot";
          };
          layout = {
            espSizeMiB = 256;
            espLabel = "NOD-ESP";
            rootLabel = "nod-root";
          };
        };
      })
    ];
  }).config;

  payloadToplevel = payloadConfig.system.build.toplevel;
  rawImage = payloadConfig.system.build.raw;
  qcowImage = payloadConfig.system.build.qcow;
  payloadClosureInfo = pkgs.closureInfo { rootPaths = [ payloadToplevel ]; };

  qemu-common = import (pkgs.path + "/nixos/lib/qemu-common.nix") {
    inherit (pkgs) lib stdenv;
  };
  qemuBinary = qemu-common.qemuBinary pkgs.qemu_test;
in
{
  name = "nod-vm-image-install";

  nodes = { };

  testScript = ''
    import datetime as dt
    import json
    import os
    import re
    import shlex
    import subprocess
    import tempfile

    raw_dir = "${rawImage}"
    qcow_dir = "${qcowImage}"
    payload = "${payloadToplevel}"
    closure_paths = "${payloadClosureInfo}/store-paths"
    qemu_bin = "${qemuBinary}"
    qemu_img = "${pkgs.qemu-utils}/bin/qemu-img"
    sgdisk = "${pkgs.gptfdisk}/bin/sgdisk"
    dd = "${pkgs.coreutils}/bin/dd"
    sha256sum = "${pkgs.coreutils}/bin/sha256sum"
    debugfs = "${pkgs.e2fsprogs}/bin/debugfs"
    mmd = "${pkgs.mtools}/bin/mmd"
    mcopy = "${pkgs.mtools}/bin/mcopy"
    ovmf_firmware = "${pkgs.OVMF.firmware}"
    ovmf_variables = "${pkgs.OVMF.variables}"

    work = tempfile.mkdtemp(prefix="nod-image-vm-")
    print("work dir:", work)

    def run_host(cmd, cwd=None, check=True):
        result = subprocess.run(
            cmd,
            cwd=cwd,
            text=True,
            capture_output=True,
            check=False,
        )
        if check and result.returncode != 0:
            raise AssertionError(
                f"host command failed ({result.returncode}): {cmd}\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
            )
        return result

    def sha256_host(path):
        return run_host([sha256sum, path]).stdout.split()[0]

    def make_overlay(backing, backing_fmt, name):
        path = os.path.join(work, name)
        run_host([
            qemu_img, "create", "-f", "qcow2", "-F", backing_fmt,
            "-b", backing, path,
        ])
        return path

    def make_raw(path, size="4G"):
        run_host([qemu_img, "create", "-f", "raw", path, size])
        return path

    def start_command(drives):
        parts = [
            qemu_bin,
            "-m 2048",
            "-device virtio-rng-pci",
            f"-drive if=pflash,format=raw,unit=0,readonly=on,file={ovmf_firmware}",
            f"-drive if=pflash,format=raw,unit=1,readonly=on,file={ovmf_variables}",
            "-nic none",
        ]
        for drive_id, path, fmt, readonly, serial in drives:
            ro = ",readonly=on" if readonly else ""
            parts.append(
                f"-drive if=none,id={drive_id},file={shlex.quote(path)},format={fmt}{ro}"
            )
            parts.append(f"-device virtio-blk-pci,drive={drive_id},serial={serial}")
        return " ".join(parts)

    def wait_console(machine, text, timeout_minutes=10):
        machine.wait_for_console_text(text, timeout=dt.timedelta(minutes=timeout_minutes))

    def node_id_from_key(machine, key_path):
        machine.succeed(
            "printf '\\x30\\x2e\\x02\\x01\\x00\\x30\\x05\\x06\\x03\\x2b\\x65\\x70\\x04\\x22\\x04\\x20' > /tmp/key.der"
        )
        machine.succeed(f"cat {key_path} >> /tmp/key.der")
        raw = machine.succeed(
            "openssl pkey -inform DER -in /tmp/key.der -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \\n'"
        ).strip()
        assert len(raw) == 64 and all(c in "0123456789abcdef" for c in raw), raw
        return raw

    def check_manifest(manifest, fmt, filename):
        assert manifest["schema"] == "nod-image/v1", manifest
        assert manifest["layoutVersion"] == 1, manifest
        assert manifest["format"] == fmt, manifest
        assert manifest["file"] == filename, manifest
        assert manifest["baseName"] == "nod-device", manifest
        assert manifest["hostName"] == "nod-device", manifest
        assert manifest["payload"] == payload, manifest
        assert manifest["installer"].startswith("/nix/store/"), manifest
        assert manifest["imageId"] == os.path.basename(payload)[:32], manifest
        assert manifest["layout"] == {
            "espSizeMiB": 256,
            "espLabel": "NOD-ESP",
            "rootLabel": "nod-root",
        }, manifest
        assert manifest["install"]["targetDevice"] is None, manifest
        assert manifest["install"]["unattended"] is True, manifest
        assert manifest["install"]["overwrite"] == "empty-only", manifest
        assert manifest["install"]["afterInstall"] == "reboot", manifest
        min_size = manifest["install"]["minDiskSizeMiB"]
        assert isinstance(min_size, int) and 0 < min_size <= 4096, min_size
        trust = manifest["trust"]
        assert trust["node"]["trustAnchors"] == [
            "ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1"
        ], trust
        assert trust["enrollment"]["coordinatorNodeId"] == (
            "ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c"
        ), trust
        assert trust["enrollment"]["trustAnchor"] == (
            "ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c"
        ), trust
        assert trust["coordinator"]["nodeId"] == (
            "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
        ), trust
        assert trust["coordinator"]["trustAnchor"] == (
            "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
        ), trust
        assert trust["policy"]["trustAnchors"] == [
            "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"
        ], trust
        assert trust["store"]["trustedNixKeys"] == [
            "store-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        ], trust
        assert trust["cache"]["trustedNixKeys"] == [
            "cache-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        ], trust
        assert trust["nix"]["trustedPublicKeys"] == [
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
        ], trust
        assert "PRIVATE KEY" not in json.dumps(manifest), manifest
        assert "node.key" not in json.dumps(manifest), manifest

    def scan_image():
        with open(os.path.join(raw_dir, "nod-image.json")) as f:
            raw_manifest = json.load(f)
        with open(os.path.join(qcow_dir, "nod-image.json")) as f:
            qcow_manifest = json.load(f)
        check_manifest(raw_manifest, "raw", "nod-device.img")
        check_manifest(qcow_manifest, "qcow2", "nod-device.qcow2")
        for directory in [raw_dir, qcow_dir]:
            run_host([sha256sum, "-c", "SHA256SUMS"], cwd=directory)

        # Installer image root filesystem must not contain runtime state.
        raw_img = os.path.join(raw_dir, "nod-device.img")
        gpt_info = run_host([sgdisk, "-i", "2", raw_img]).stdout
        first_match = re.search(r"First sector:\s+(\d+)", gpt_info)
        last_match = re.search(r"Last sector:\s+(\d+)", gpt_info)
        assert first_match is not None, gpt_info
        assert last_match is not None, gpt_info
        first = int(first_match.group(1))
        last = int(last_match.group(1))
        sectors = last - first + 1
        rootfs = os.path.join(work, "installer-rootfs.ext4")
        run_host([
            dd, f"if={raw_img}", f"of={rootfs}", "bs=512",
            f"skip={first}", f"count={sectors}", "conv=sparse", "status=none",
        ])
        for absent in [
            "/var/lib/nod",
            "/var/lib/nod/private/node.key",
            "/var/lib/nod-image",
            "/nod-seed",
            "/nod-seed/enrollment.token",
            "/etc/ssh/ssh_host_ed25519_key",
            "/etc/ssh/ssh_host_rsa_key",
        ]:
            result = run_host([debugfs, "-R", f"stat {absent}", rootfs], check=False)
            output = result.stdout + result.stderr
            assert "File not found" in output, (absent, output)
        install_json_stat = run_host([debugfs, "-R", "stat /etc/nod-image/install.json", rootfs])
        assert "Inode:" in install_json_stat.stdout or "Inode:" in install_json_stat.stderr
        os.unlink(rootfs)

        # Payload closure must not carry key/token files or PEM private keys.
        with open(closure_paths) as f:
            paths = [line.strip() for line in f if line.strip()]
        for store_path in paths:
            for root, dirs, files in os.walk(store_path):
                for name in files:
                    if name == "node.key" or name == "enrollment.token" or name.startswith("ssh_host_"):
                        raise AssertionError(f"forbidden file in payload closure: {os.path.join(root, name)}")
                    full = os.path.join(root, name)
                    if os.path.islink(full):
                        continue
                    try:
                        with open(full, "rb") as fh:
                            head = fh.read(64)
                    except OSError:
                        continue
                    if head.startswith(b"-----BEGIN ") and b"PRIVATE KEY-----" in head:
                        raise AssertionError(f"PEM private key in payload closure: {full}")
        return raw_manifest

    print("scanning image and manifests")
    raw_manifest = scan_image()

    # P1: seeded raw installer medium + blank 4 GiB target.
    print("P1: install seeded raw image to blank target")
    target1 = make_raw(os.path.join(work, "target1.raw"))
    now_utc = dt.datetime.now(dt.timezone.utc)
    seed_token = {
        "schema_version": 1,
        "token_id": "0123456789abcdef0123456789abcdef",
        "kind": "batch",
        "tenant": "acme",
        "trust_domain": "default",
        "coordinator_node_id": "ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c",
        "issued_by": "user:test",
        "issued_at": (now_utc - dt.timedelta(minutes=1)).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "expires_at": (now_utc + dt.timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "max_uses": 2,
        "host_binding": None,
        "replaces_node_id": None,
        "nonce": "11" * 32,
        "signature": "22" * 64,
    }
    seed_file = os.path.join(work, "enrollment.token")
    with open(seed_file, "w") as f:
        json.dump(seed_token, f)
    medium1 = os.path.join(work, "medium-p1-seeded.raw")
    run_host([
        qemu_img, "convert", "-f", "raw", "-O", "raw",
        os.path.join(raw_dir, "nod-device.img"), medium1,
    ])
    esp_info = run_host([sgdisk, "-i", "1", medium1]).stdout
    esp_first_match = re.search(r"First sector:\s+(\d+)", esp_info)
    esp_last_match = re.search(r"Last sector:\s+(\d+)", esp_info)
    assert esp_first_match is not None and esp_last_match is not None, esp_info
    esp_first = int(esp_first_match.group(1))
    esp_last = int(esp_last_match.group(1))
    esp_file = os.path.join(work, "medium-p1-esp.vfat")
    run_host([
        dd, f"if={medium1}", f"of={esp_file}", "bs=512",
        f"skip={esp_first}", f"count={esp_last - esp_first + 1}",
        "conv=sparse", "status=none",
    ])
    run_host([mmd, "-i", esp_file, "::/nod-seed"])
    run_host([mcopy, "-i", esp_file, seed_file, "::/nod-seed/enrollment.token"])
    run_host([
        dd, f"if={esp_file}", f"of={medium1}", "bs=512",
        f"seek={esp_first}", "conv=notrunc", "status=none",
    ])
    m = create_machine(
        start_command([
            ("medium", medium1, "raw", False, "NODMEDIUM01"),
            ("target", target1, "raw", False, "NODTARGET01"),
        ]),
        name="p1",
    )
    m.start()
    wait_console(m, "nod-install: result=installed reason=ok stage=finish", 10)
    assert "serial=NODTARGET01" in m.get_console_log()
    assert f"imageId={raw_manifest['imageId']}" in m.get_console_log()
    m.wait_for_shutdown()

    # P2a: boot the installed target alone with fresh UEFI variables.
    print("P2a: first boot of installed target")
    m = create_machine(
        start_command([("target", target1, "raw", False, "NODTARGET01")]),
        name="p2a",
    )
    m.start()
    m.wait_for_unit("multi-user.target", timeout=dt.timedelta(minutes=6))

    assert m.succeed("hostname").strip() == "nod-device"
    assert m.succeed("readlink -f /run/current-system").strip() == payload

    root_src = m.succeed("findmnt -n -o SOURCE /").strip()
    assert m.succeed(f"lsblk -no LABEL {root_src}").strip() == "nod-root"
    boot_src = m.succeed("findmnt -n -o SOURCE /boot").strip()
    assert m.succeed(f"lsblk -no LABEL {boot_src}").strip() == "NOD-ESP"
    assert m.succeed("findmnt -n -o FSTYPE /").strip() == "ext4"
    assert m.succeed("findmnt -n -o FSTYPE /boot").strip() == "vfat"

    gpt_table = m.succeed("sgdisk -p /dev/vda")
    assert re.search(r"EF00\s+nod-esp", gpt_table), gpt_table
    assert re.search(r"8304\s+nod-root", gpt_table), gpt_table

    m.succeed("test -f /boot/EFI/BOOT/BOOTX64.EFI")
    loader_entries = m.succeed("ls /boot/loader/entries/*.conf").strip()
    assert loader_entries.endswith(".conf"), loader_entries
    m.succeed("nix store verify --no-trust -r /run/current-system", timeout=dt.timedelta(minutes=5))
    m.wait_for_unit("nod-daemon.service", timeout=dt.timedelta(seconds=90))
    assert m.succeed("systemctl is-active nod-daemon.service").strip() == "active"

    installed = json.loads(m.succeed("cat /var/lib/nod-image/installed.json"))
    assert installed["schema"] == "nod-image-install-state/v1", installed
    assert installed["layoutVersion"] == 1, installed
    assert installed["imageId"] == raw_manifest["imageId"], installed
    assert installed["payload"] == payload, installed
    assert installed["targetSerial"] == "NODTARGET01", installed
    assert "installedAt" in installed, installed

    assert m.succeed("stat -c '%a %U' /var/lib/nod/private/node.key").strip() == "600 nod"
    assert m.succeed("stat -c '%a %U:%G' /var/lib/nod/private/enrollment.token").strip() == "600 nod:nod"
    assert m.succeed("stat -c '%a %U:%G' /var/lib/nod/private").strip() == "700 nod:nod"
    assert m.succeed("stat -c '%a %U:%G' /var/lib/nod").strip() == "750 nod:nod"
    installed_seed = json.loads(m.succeed("cat /var/lib/nod/private/enrollment.token"))
    assert installed_seed["token_id"] == seed_token["token_id"], installed_seed
    node_mtime = int(m.succeed("stat -c %Y /var/lib/nod/private/node.key").strip())
    installed_epoch = int(
        m.succeed(f"date -u -d '{installed['installedAt']}' +%s").strip()
    )
    assert node_mtime >= installed_epoch, (node_mtime, installed_epoch)

    p2_node_id = node_id_from_key(m, "/var/lib/nod/private/node.key")

    labels = m.succeed("lsblk -no LABEL").splitlines()
    assert "nod-installer" not in [label.strip() for label in labels], labels
    assert m.succeed("ls /sys/class/net").split() == ["lo"]
    m.succeed("sync")
    m.shutdown()

    # P2b: second boot with pristine installer image attached read-only.
    print("P2b: second boot with pristine image attached")
    m = create_machine(
        start_command([
            ("target", target1, "raw", False, "NODTARGET01"),
            ("pristine", os.path.join(raw_dir, "nod-device.img"), "raw", True, "NODPRISTINE"),
        ]),
        name="p2b",
    )
    m.start()
    m.wait_for_unit("multi-user.target", timeout=dt.timedelta(minutes=6))
    assert m.succeed("readlink -f /run/current-system").strip() == payload
    assert node_id_from_key(m, "/var/lib/nod/private/node.key") == p2_node_id
    m.succeed("sync")
    m.shutdown()

    # P3: qcow2 medium with an overlay over the installed target: already-installed.
    print("P3: qcow2 medium on installed target reports already-installed")
    target_overlay = os.path.join(work, "target-p3.qcow2")
    run_host([
        qemu_img, "create", "-f", "qcow2", "-F", "raw",
        "-b", target1, target_overlay,
    ])
    medium_p3 = make_overlay(
        os.path.join(qcow_dir, "nod-device.qcow2"), "qcow2", "medium-p3.qcow2"
    )
    m = create_machine(
        start_command([
            ("medium", medium_p3, "qcow2", False, "NODMEDIUM03"),
            ("target", target_overlay, "qcow2", False, "NODTARGET01"),
        ]),
        name="p3",
    )
    m.start()
    wait_console(m, "nod-install: result=already-installed reason=installed-same stage=classify", 10)
    assert "already installed, remove medium" in m.get_console_log()
    m.wait_for_shutdown()
    run_host([qemu_img, "compare", "-f", "qcow2", "-F", "raw", target_overlay, target1])

    # P4: qcow2 medium with a GPT-only host disk refuses target-not-empty.
    print("P4: non-empty host disk refuses without writes")
    host_disk = make_raw(os.path.join(work, "host-gpt.raw"))
    run_host([sgdisk, "--clear", host_disk])
    host_before = sha256_host(host_disk)
    medium_p4 = make_overlay(
        os.path.join(qcow_dir, "nod-device.qcow2"), "qcow2", "medium-p4.qcow2"
    )
    m = create_machine(
        start_command([
            ("medium", medium_p4, "qcow2", False, "NODMEDIUM04"),
            ("target", host_disk, "raw", False, "NODTARGET04"),
        ]),
        name="p4",
    )
    m.start()
    wait_console(m, "nod-install: result=refused reason=target-not-empty stage=confirm", 10)
    m.crash()
    assert sha256_host(host_disk) == host_before

    # P5: qcow2 medium with two blank disks refuses ambiguous-target.
    print("P5: two blank disks refuse ambiguous-target without writes")
    blank_a = make_raw(os.path.join(work, "blank-a.raw"))
    blank_b = make_raw(os.path.join(work, "blank-b.raw"))
    before_a = sha256_host(blank_a)
    before_b = sha256_host(blank_b)
    medium_p5 = make_overlay(
        os.path.join(qcow_dir, "nod-device.qcow2"), "qcow2", "medium-p5.qcow2"
    )
    m = create_machine(
        start_command([
            ("medium", medium_p5, "qcow2", False, "NODMEDIUM05"),
            ("targeta", blank_a, "raw", False, "NODBLANKA"),
            ("targetb", blank_b, "raw", False, "NODBLANKB"),
        ]),
        name="p5",
    )
    m.start()
    wait_console(m, "nod-install: result=refused reason=ambiguous-target stage=select", 10)
    console_log = m.get_console_log()
    assert "/dev/vdb" in console_log and "/dev/vdc" in console_log, console_log
    m.crash()
    assert sha256_host(blank_a) == before_a
    assert sha256_host(blank_b) == before_b

    print("vm-image-install: all phases passed")
  '';
}
