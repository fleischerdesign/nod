#!/usr/bin/env bash
# Pure check for nod.bootAssessment's boot check and recovery scripts (ADR-099).
# Uses fake systemctl and EFI variable inputs; no booted system or systemd is
# touched.
set -eu

check_script="$1"
recover_script="$2"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

make_efivar() {
  local path="$1" value="$2"
  python3 - "$path" "$value" <<'PY'
import sys
path, value = sys.argv[1], sys.argv[2]
with open(path, "wb") as fh:
    fh.write(b"\x07\x00\x00\x00" + value.encode("utf-16-le"))
PY
}

bash_bin=$(command -v bash)
cat > "$work/fake-systemctl" <<'EOF'
#!__BASH__
set -eu
dir="${FAKE_SYSTEMCTL_DIR:?}"
if [ "$1" = "reboot" ]; then
  echo reboot >> "$dir/actions"
  exit 0
fi
prop=""
unit=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    show) shift ;;
    -p|--property)
      prop="$2"
      shift 2
      ;;
    --value)
      shift
      ;;
    *)
      unit="$1"
      shift
      ;;
  esac
done
case "$prop" in
  ActiveState)
    if [ -f "$dir/unit-active" ]; then
      cat "$dir/unit-active"
    else
      echo active
    fi
    ;;
  NRestarts)
    count=0
    if [ -f "$dir/unit-restarts" ]; then
      count=$(cat "$dir/unit-restarts")
    fi
    if [ "${FAKE_RESTARTING:-0}" = "1" ]; then
      count=$((count + 1))
      echo "$count" > "$dir/unit-restarts"
    fi
    echo "$count"
    ;;
  *)
    echo "unknown property: $prop" >&2
    exit 1
    ;;
esac
EOF
sed -i "1s|__BASH__|${bash_bin//|/\\|}|" "$work/fake-systemctl"
chmod +x "$work/fake-systemctl"

run_check() {
  local name="$1" efi_value="$2" reboot_on_failure="$3" restarting="$4"
  local dir="$work/$name"
  mkdir -p "$dir/units"
  make_efivar "$dir/efi-var" "$efi_value"
  set +e
  output=$(FAKE_SYSTEMCTL_DIR="$dir" FAKE_RESTARTING="$restarting" \
    bash "$check_script" \
      --required-unit test.service \
      --settle-secs 1 \
      --timeout-secs 2 \
      --reboot-on-failure "$reboot_on_failure" \
      --efi-var "$dir/efi-var" \
      --systemctl "$work/fake-systemctl" 2>&1)
  status=$?
  set -e
  actions=""
  if [ -f "$dir/actions" ]; then
    actions=$(cat "$dir/actions")
  fi
  printf '%s\n' "$output" > "$dir/output"
  printf '%s\n' "$actions" > "$dir/actions.seen"
  printf '%s' "$status" > "$dir/status"
}

assert_contains() {
  local file="$1" needle="$2" label="$3"
  if ! grep -qF "$needle" "$file"; then
    echo "FAIL ($label): expected '$needle' in $file:" >&2
    cat "$file" >&2
    exit 1
  fi
}

assert_not_contains() {
  local file="$1" needle="$2" label="$3"
  if grep -qF "$needle" "$file"; then
    echo "FAIL ($label): unexpected '$needle' in $file:" >&2
    cat "$file" >&2
    exit 1
  fi
}

# Healthy unit stays active without restarting: check succeeds and bless-boot
# is left to remove the counter.
run_check healthy "\\loader\\entries\\nixos-0123456789abcdef+2.conf" 1 0
[ "$(cat "$work/healthy/status")" = "0" ] || {
  echo "FAIL (healthy): expected exit 0, output:" >&2
  cat "$work/healthy/output" >&2
  exit 1
}
assert_not_contains "$work/healthy/actions.seen" "reboot" "healthy no reboot"

# Failure with tries left logs the failure and reboots.
run_check tries-left "\\loader\\entries\\nixos-0123456789abcdef+2-1.conf" 1 1
[ "$(cat "$work/tries-left/status")" = "1" ] || {
  echo "FAIL (tries-left): expected exit 1" >&2
  exit 1
}
assert_contains "$work/tries-left/output" \
  "nod-boot: result=failed reason=test.service tries_left=2" "tries-left log"
assert_contains "$work/tries-left/actions.seen" "reboot" "tries-left reboot"

# Failure with zero tries left does not reboot.
run_check tries-used "\\loader\\entries\\nixos-0123456789abcdef+0-2.conf" 1 1
[ "$(cat "$work/tries-used/status")" = "1" ] || {
  echo "FAIL (tries-used): expected exit 1" >&2
  exit 1
}
assert_contains "$work/tries-used/output" "nod-boot: result=exhausted" "tries-used log"
assert_not_contains "$work/tries-used/actions.seen" "reboot" "tries-used no reboot"

# A blessed entry (counter already removed) does not reboot either.
run_check blessed "\\loader\\entries\\nixos-0123456789abcdef.conf" 1 1
[ "$(cat "$work/blessed/status")" = "1" ] || {
  echo "FAIL (blessed): expected exit 1" >&2
  exit 1
}
assert_contains "$work/blessed/output" "nod-boot: result=exhausted" "blessed log"
assert_not_contains "$work/blessed/actions.seen" "reboot" "blessed no reboot"

# Restarting unit fails even though it reports active.
run_check restarting "\\loader\\entries\\nixos-0123456789abcdef+3.conf" 0 1
[ "$(cat "$work/restarting/status")" = "1" ] || {
  echo "FAIL (restarting): expected exit 1" >&2
  exit 1
}
assert_contains "$work/restarting/output" \
  "nod-boot: result=failed reason=test.service tries_left=3" "restarting failure"
assert_not_contains "$work/restarting/actions.seen" "reboot" "restarting reboot disabled"

# Recovery script reboots only while the profile's loader entry still has a
# counter with tries left.
recover_dir="$work/recover"
mkdir -p "$recover_dir/entries" "$recover_dir/store/aaaaaaaa-system"
ln -s "$recover_dir/store/aaaaaaaa-system" "$recover_dir/profile"
cat > "$recover_dir/entries/nixos-aaaaaaaa+2.conf" <<EOF
title NixOS
version 2
options init=$recover_dir/store/aaaaaaaa-system/init
EOF
FAKE_SYSTEMCTL_DIR="$recover_dir" bash "$recover_script" \
  --entries-dir "$recover_dir/entries" \
  --profile "$recover_dir/profile" \
  --systemctl "$work/fake-systemctl" > "$recover_dir/output" 2>&1
assert_contains "$recover_dir/output" "nod-boot: result=recover-reboot tries_left=2" "recover reboot log"
[ -f "$recover_dir/actions" ] && grep -qF "reboot" "$recover_dir/actions" || {
  echo "FAIL (recover): expected reboot action" >&2
  exit 1
}

rm -f "$recover_dir/actions" "$recover_dir/output"
cat > "$recover_dir/entries/nixos-aaaaaaaa.conf" <<EOF
title NixOS
version 2
options init=$recover_dir/store/aaaaaaaa-system/init
EOF
rm -f "$recover_dir/entries/nixos-aaaaaaaa+2.conf"
FAKE_SYSTEMCTL_DIR="$recover_dir" bash "$recover_script" \
  --entries-dir "$recover_dir/entries" \
  --profile "$recover_dir/profile" \
  --systemctl "$work/fake-systemctl" > "$recover_dir/output" 2>&1
assert_contains "$recover_dir/output" "nod-boot: result=recover-no-tries" "recover no tries log"
[ ! -f "$recover_dir/actions" ] || {
  echo "FAIL (recover blessed): unexpected reboot" >&2
  exit 1
}

# Exhausted profile entry with an older non-bad entry reboots once so
# systemd-boot can fall back; with no other entry it stays put.
rm -f "$recover_dir/actions" "$recover_dir/output" "$recover_dir/entries/nixos-aaaaaaaa.conf"
mkdir -p "$recover_dir/store/cccccccc-system"
# Both filenames start their hash with a digit: a blessed hash with no
# exhausted suffix must not be misread as `nixos-<hash>-<digits>`.
cat > "$recover_dir/entries/nixos-1ccccccc.conf" <<EOF
title NixOS
version 1
options init=$recover_dir/store/cccccccc-system/init
EOF
cat > "$recover_dir/entries/nixos-0bbbbbbb-2.conf" <<EOF
title NixOS
version 3
options init=$recover_dir/store/aaaaaaaa-system/init
EOF
FAKE_SYSTEMCTL_DIR="$recover_dir" bash "$recover_script" \
  --entries-dir "$recover_dir/entries" \
  --profile "$recover_dir/profile" \
  --systemctl "$work/fake-systemctl" > "$recover_dir/output" 2>&1
assert_contains "$recover_dir/output" "nod-boot: result=recover-reboot tries_left=0 fallback=available" "recover exhausted fallback log"
[ -f "$recover_dir/actions" ] && grep -qF "reboot" "$recover_dir/actions" || {
  echo "FAIL (recover exhausted fallback): expected reboot action" >&2
  exit 1
}

rm -f "$recover_dir/actions" "$recover_dir/output" "$recover_dir/entries/nixos-1ccccccc.conf"
FAKE_SYSTEMCTL_DIR="$recover_dir" bash "$recover_script" \
  --entries-dir "$recover_dir/entries" \
  --profile "$recover_dir/profile" \
  --systemctl "$work/fake-systemctl" > "$recover_dir/output" 2>&1
assert_contains "$recover_dir/output" "nod-boot: result=recover-no-tries" "recover exhausted no fallback log"
[ ! -f "$recover_dir/actions" ] || {
  echo "FAIL (recover exhausted no fallback): unexpected reboot" >&2
  exit 1
}

echo "boot-check-script: all assertions passed"
