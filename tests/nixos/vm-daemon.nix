# Real single-VM daemon verification for P2.
#
# Real: NixOS systemd unit from modules/nixos/default.nix, the nod daemon
# process, UDS socket permissions, peer credentials, event journal, follow
# stream, control operations, reload/SIGHUP and drain. The flake is an empty
# local store flake so startup never needs network or a real deployment.
{ pkgs, nod, nodModule }:
let
  nodBin = "${nod}/bin/nod";
  runuser = "${pkgs.util-linux}/bin/runuser";
  minimalFlake = pkgs.writeTextFile {
    name = "nod-vm-daemon-flake";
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
  name = "nod-vm-daemon";

  nodes.machine = { pkgs, ... }: {
    imports = [ nodModule ];

    system.stateVersion = "24.11";
    networking.firewall.enable = false;

    environment.systemPackages = [
      nod
      pkgs.nix
      pkgs.git
      pkgs.openssh
      pkgs.util-linux
      pkgs.coreutils
      pkgs.bash
    ];

    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    nix.settings.sandbox = false;

    users.groups.reader = { };
    users.groups.operator = { };
    users.users.reader = {
      isNormalUser = true;
      group = "reader";
      extraGroups = [ "nod" ];
    };
    users.users.operator = {
      isNormalUser = true;
      group = "operator";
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
      id = "operator-trigger"
      actors = ["user:operator"]
      capabilities = ["daemon_trigger"]
      effect = "allow"

      [[rules]]
      id = "reader-trigger-denied"
      actors = ["user:reader"]
      capabilities = ["daemon_trigger"]
      effect = "deny"
    '';

    nod = {
      enable = true;
      targetHost = "machine";
      role = "server";
      tags = [ "vm-test" ];
      daemon = {
        enable = true;
        package = nod;
        flakePath = "${minimalFlake}";
        policyFile = "/etc/nod/policy.toml";
        stateDir = "/var/lib/nod";
        socket = "/run/nod/daemon.sock";
        interval = 60;
        gateInterval = 0;
        all = true;
        timeoutStopSec = 30;
      };
    };
  };

  testScript = ''
    import datetime as dt
    import json
    import shlex
    import time

    nod = "${nodBin}"
    runuser = "${runuser}"

    def parse_json(out):
        lines = [line for line in out.strip().splitlines() if line.strip()]
        assert lines, "expected JSON output, got empty output"
        return json.loads(lines[-1])

    def run_json(cmd, timeout=60):
        if not isinstance(timeout, dt.timedelta):
            timeout = dt.timedelta(seconds=timeout)
        status, out = machine.execute(cmd, timeout=timeout)
        assert status == 0, f"{cmd} failed with {status}: {out}"
        return parse_json(out)

    def wait_for_json(cmd, predicate, label, timeout=60):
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

    start_all()
    machine.wait_for_unit("nod-daemon.service")
    machine.wait_until_succeeds("test -S /run/nod/daemon.sock")
    mode = machine.succeed("stat -c '%a' /run/nod/daemon.sock").strip()
    assert mode == "660", f"socket mode is {mode}, expected 660"
    owner_group = machine.succeed("stat -c '%U:%G' /run/nod/daemon.sock").strip()
    assert owner_group == "nod:nod", f"socket owner is {owner_group}, expected nod:nod"
    service_user = machine.succeed("systemctl show -p User --value nod-daemon.service").strip()
    assert service_user == "nod", f"daemon service user is {service_user}, expected nod"
    state_mode = machine.succeed("stat -c '%a' /var/lib/nod").strip()
    state_owner = machine.succeed("stat -c '%U:%G' /var/lib/nod").strip()
    assert state_mode == "770", f"state dir mode is {state_mode}, expected 770"
    assert state_owner == "nod:nod", f"state dir owner is {state_owner}, expected nod:nod"

    status = wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value.get("ok")
        and value["data"]["snapshot"]["lifecycle"] == "running",
        "daemon running",
    )
    snapshot = status["data"]["snapshot"]
    assert snapshot["schema_version"] == 1
    assert snapshot["paused"] is False
    assert snapshot["flake_path"] == "${minimalFlake}"
    assert snapshot["state_dir"] == "/var/lib/nod"
    assert snapshot["repo"] == "origin/main", snapshot["repo"]
    assert snapshot["scope"]["all"] is True

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle",
    )

    machine.wait_until_succeeds("test -s /var/lib/nod/events.jsonl")
    page = run_json(f"{nod} --json daemon events --tail 50")
    records = page["data"]["records"]
    assert records, "expected event records in the journal"
    kinds = [record["event"]["type"] for record in records]
    assert "daemon_started" in kinds, kinds
    assert "cycle_started" in kinds, kinds
    assert page["data"]["latest_cursor"], page["data"]

    before_cursor = page["data"]["latest_cursor"]
    trigger = run_json(f"{nod} --json daemon trigger")
    assert trigger["data"]["outcome"] in ("started", "queued"), trigger
    page = wait_for_json(
        f"{nod} --json daemon events --after {shlex.quote(before_cursor)}",
        lambda value: any(
            record["event"]["type"] == "cycle_started"
            and record["event"]["data"]["trigger"] == "manual"
            for record in value["data"]["records"]
        ),
        "manual cycle_started event",
    )
    assert page["data"]["next_cursor"], page["data"]

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle after manual trigger",
    )

    paused = run_json(f"{nod} --json daemon pause")
    assert paused["data"]["paused"] is True
    status = run_json(f"{nod} --json daemon status")
    assert status["data"]["snapshot"]["paused"] is True

    status_code, out = machine.execute(f"{nod} --json daemon trigger")
    assert status_code == 3, f"paused trigger exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["kind"] == "refused", value["error"]
    assert value["error"]["code"] == "daemon.paused", value["error"]

    resumed = run_json(f"{nod} --json daemon resume")
    assert resumed["data"]["paused"] is False
    status = run_json(f"{nod} --json daemon status")
    assert status["data"]["snapshot"]["paused"] is False

    machine.succeed(
        f"{nod} --json-stream daemon events --follow > /tmp/follow.ndjson 2> /tmp/follow.err & echo $! > /tmp/follow.pid"
    )
    time.sleep(1)
    run_json(f"{nod} --json daemon pause")
    run_json(f"{nod} --json daemon resume")
    machine.wait_until_succeeds(
        "grep -q '\"daemon_paused\"' /tmp/follow.ndjson && grep -q '\"daemon_resumed\"' /tmp/follow.ndjson"
    )
    machine.succeed("kill $(cat /tmp/follow.pid) 2>/dev/null || true")

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle before reload",
    )
    reload = run_json(f"{nod} --json daemon reload")
    assert reload["data"]["providers"] == 0, reload
    page = run_json(f"{nod} --json daemon events --tail 100")
    reloaded = sum(
        1
        for record in page["data"]["records"]
        if record["event"]["type"] == "daemon_reloaded"
    )
    assert reloaded >= 1, "control reload should emit daemon_reloaded"

    wait_for_json(
        f"{nod} --json daemon status",
        lambda value: value["data"]["snapshot"]["activity"]["kind"] == "idle",
        "daemon idle before SIGHUP",
    )
    machine.succeed("systemctl kill --signal=HUP nod-daemon.service")
    page = wait_for_json(
        f"{nod} --json daemon events --tail 100",
        lambda value: sum(
            1
            for record in value["data"]["records"]
            if record["event"]["type"] == "daemon_reloaded"
        )
        > reloaded,
        "SIGHUP daemon_reloaded event",
    )

    latest = run_json(f"{nod} --json daemon events --tail 1")["data"]["latest_cursor"]
    after_latest = run_json(
        f"{nod} --json daemon events --after {shlex.quote(latest)}"
    )
    assert after_latest["data"]["records"] == [], after_latest

    status_code, out = machine.execute(
        f"{nod} --json daemon events --after bogus:999"
    )
    assert status_code == 2, f"expired cursor exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["code"] == "daemon.cursor_expired", value["error"]

    reader_status = run_json(
        f"{runuser} -u reader -- {nod} --json daemon status"
    )
    assert reader_status["ok"] is True
    assert reader_status["data"]["snapshot"]["lifecycle"] == "running"
    reader_events = run_json(
        f"{runuser} -u reader -- {nod} --json daemon events --tail 1"
    )
    assert reader_events["ok"] is True

    status_code, out = machine.execute(
        f"{runuser} -u reader -- {nod} --json daemon trigger"
    )
    assert status_code == 1, f"unauthorized trigger exit {status_code}: {out}"
    value = parse_json(out)
    assert value["ok"] is False
    assert value["error"]["kind"] == "auth", value["error"]
    assert value["error"]["code"] == "control.unauthorized", value["error"]

    operator_trigger = run_json(
        f"{runuser} -u operator -- {nod} --json daemon trigger"
    )
    assert operator_trigger["data"]["outcome"] in ("started", "queued"), operator_trigger

    drain = run_json(f"{nod} --json daemon drain")
    assert drain["data"]["draining"] is True
    machine.wait_until_fails("systemctl is-active --quiet nod-daemon.service")
    machine.wait_until_succeeds("test ! -e /run/nod/daemon.sock")
  '';
}
