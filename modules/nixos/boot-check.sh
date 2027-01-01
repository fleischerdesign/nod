#!/usr/bin/env bash
# Boot assessment check for nod.bootAssessment (ADR-099).
#
# Waits until every required unit is active with an unchanged NRestarts
# counter for settleSecs, bounded by timeoutSecs. On failure the boot entry's
# remaining tries are read from the LoaderBootCountPath EFI variable: with
# tries left and rebootOnFailure enabled the machine reboots; exhausted or
# already-blessed entries fail without a reboot.
set -eu

required_units=""
settle_secs=30
timeout_secs=300
reboot_on_failure=1
efi_var="/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"
systemctl="systemctl"

usage() {
  cat <<'EOF'
Usage: boot-check.sh [options]

  --required-units LIST      space-separated systemd units to check
  --settle-secs N            seconds each unit must stay active/unchanged
  --timeout-secs N           upper bound for the whole check
  --reboot-on-failure 1|0    reboot when tries remain (default 1)
  --efi-var PATH             LoaderBootCountPath EFI variable file
  --systemctl PATH           systemctl program (default systemctl)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --required-units)
      required_units="${2:-}"
      shift 2
      ;;
    --required-unit)
      required_units="${required_units} ${2:-}"
      shift 2
      ;;
    --settle-secs)
      settle_secs="${2:-30}"
      shift 2
      ;;
    --timeout-secs)
      timeout_secs="${2:-300}"
      shift 2
      ;;
    --reboot-on-failure)
      case "${2:-1}" in
        1|true|yes) reboot_on_failure=1 ;;
        0|false|no) reboot_on_failure=0 ;;
        *) echo "invalid --reboot-on-failure value: ${2:-}" >&2; exit 2 ;;
      esac
      shift 2
      ;;
    --efi-var)
      efi_var="${2:-}"
      shift 2
      ;;
    --systemctl)
      systemctl="${2:-systemctl}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

# Extracts remaining tries from the EFI variable value. EFI variables are a
# 4-byte attribute prefix followed by a UTF-16LE string. The boot entry name
# carries a `+<tries_left>` suffix (and optionally `-<tries_done>`) until
# systemd-bless-boot removes it after a successful assessment.
tries_left_from_efi() {
  tries=0
  if [ -r "$efi_var" ]; then
    raw=$(tail -c +5 "$efi_var" 2>/dev/null | tr -d '\000\r\n' 2>/dev/null || true)
    base=${raw##*\\}
    base=${base##*/}
    name=${base%.conf}
    candidate=""
    case "$name" in
      *+[0-9]*-[0-9]*)
        rest=${name##*+}
        candidate=${rest%%-*}
        ;;
      *+[0-9]*)
        rest=${name##*+}
        candidate=$rest
        ;;
    esac
    case "$candidate" in
      ''|*[!0-9]*) tries=0 ;;
      *) tries=$candidate ;;
    esac
  fi
  printf '%s' "$tries"
}

if [ "${required_units# }" = "" ]; then
  exit 0
fi

# Word splitting is intentional: requiredUnits is a bounded list of systemd
# unit names rendered by the NixOS module.
# shellcheck disable=SC2206
units=($required_units)
count=${#units[@]}

declare -a last_restarts
declare -a stable_since
for ((i = 0; i < count; i++)); do
  last_restarts[i]=""
  stable_since[i]=0
done

deadline=$(( $(date +%s) + timeout_secs ))

while :; do
  now=$(date +%s)
  all_stable=1
  failure_unit=""
  for ((i = 0; i < count; i++)); do
    unit="${units[$i]}"
    state=$("$systemctl" show -p ActiveState --value "$unit" 2>/dev/null | tr -d '\r' | head -n 1 || true)
    restarts=$("$systemctl" show -p NRestarts --value "$unit" 2>/dev/null | tr -d '\r' | head -n 1 || true)
    if [ "$state" != "active" ] || ! [[ "$restarts" =~ ^[0-9]+$ ]]; then
      stable_since[i]=0
      last_restarts[i]="$restarts"
      all_stable=0
      if [ -z "$failure_unit" ]; then
        failure_unit="$unit"
      fi
      continue
    fi
    if [ "${last_restarts[$i]}" != "$restarts" ]; then
      last_restarts[i]="$restarts"
      stable_since[i]=$now
    fi
    if [ "${stable_since[$i]}" -eq 0 ]; then
      stable_since[i]=$now
    fi
    elapsed=$(( now - stable_since[i] ))
    if [ "$elapsed" -lt "$settle_secs" ]; then
      all_stable=0
      if [ -z "$failure_unit" ]; then
        failure_unit="$unit"
      fi
    fi
  done
  if [ "$all_stable" -eq 1 ]; then
    exit 0
  fi
  if [ "$now" -ge "$deadline" ]; then
    reason="${failure_unit:-${units[0]}}"
    tries=$(tries_left_from_efi)
    if [ "$tries" -gt 0 ] 2>/dev/null; then
      echo "nod-boot: result=failed reason=${reason} tries_left=${tries}"
      if [ "$reboot_on_failure" = "1" ]; then
        "$systemctl" reboot || true
      fi
    else
      echo "nod-boot: result=exhausted"
    fi
    exit 1
  fi
  remaining=$(( deadline - now ))
  if [ "$remaining" -gt 0 ]; then
    sleep 1
  fi
done
