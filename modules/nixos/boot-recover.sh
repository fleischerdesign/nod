#!/usr/bin/env bash
# Boot assessment recovery for a failed nod-daemon (ADR-099).
#
# Triggered by OnFailure= of nod-daemon.service. Reboots only when the
# profile's default loader entry still has a boot counter with tries left;
# once the entry is blessed (no counter) or exhausted, it does nothing.
set -eu

entries_dir="/boot/loader/entries"
profile="/nix/var/nix/profiles/system"
systemctl="systemctl"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --entries-dir)
      entries_dir="${2:-$entries_dir}"
      shift 2
      ;;
    --profile)
      profile="${2:-$profile}"
      shift 2
      ;;
    --systemctl)
      systemctl="${2:-$systemctl}"
      shift 2
      ;;
    -h|--help)
      cat <<'EOF'
Usage: boot-recover.sh [--entries-dir DIR] [--profile PATH] [--systemctl PATH]
EOF
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

closure=$(readlink -f "$profile" 2>/dev/null || true)
if [ -z "$closure" ]; then
  echo "nod-boot: result=recover-no-profile"
  exit 0
fi

tries_left_for_profile=""
for entry in "$entries_dir"/*.conf; do
  [ -f "$entry" ] || continue
  if grep -qF "init=${closure}/init" "$entry" 2>/dev/null; then
    name=$(basename "$entry")
    name=${name%.conf}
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
      ''|*[!0-9]*) candidate=0 ;;
    esac
    if [ -z "$tries_left_for_profile" ] || [ "$candidate" -gt "$tries_left_for_profile" ]; then
      tries_left_for_profile=$candidate
    fi
  fi
done

if [ -n "$tries_left_for_profile" ] && [ "$tries_left_for_profile" -gt 0 ]; then
  echo "nod-boot: result=recover-reboot tries_left=${tries_left_for_profile}"
  "$systemctl" reboot || true
else
  echo "nod-boot: result=recover-no-tries"
fi
exit 0
