#!/usr/bin/env bash
# Boot assessment recovery for a failed nod-daemon (ADR-099).
#
# Triggered by OnFailure= of nod-daemon.service. Reboots when the profile's
# default loader entry still has tries left, or when its counter is exhausted
# and another non-bad loader entry exists (so systemd-boot falls back to an
# older good generation). A blessed entry (no counter) never triggers a reboot
# and an exhausted entry with no fallback stays put to avoid a reboot loop.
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

entry_counters() {
  # Prints "<tries_left> <has_counter>" for a loader entry filename. The
  # hash part after `nixos-` is hex and has no hyphen, so a numeric suffix
  # after the hash is unambiguously an exhausted boot-counter suffix.
  name=$(basename "$1")
  name=${name%.conf}
  rest=${name#nixos-}
  candidate=""
  has_counter=0
  case "$rest" in
    *+[0-9]*-[0-9]*)
      has_counter=1
      tail=${rest##*+}
      candidate=${tail%%-*}
      ;;
    *+[0-9]*)
      has_counter=1
      tail=${rest##*+}
      candidate=$tail
      ;;
    *-[0-9]*)
      prefix=${rest%-*}
      suffix=${rest##*-}
      case "$prefix" in
        ''|*[!0-9a-f]*) ;;
        *)
          case "$suffix" in
            ''|*[!0-9]*) ;;
            *)
              has_counter=1
              candidate=0
              ;;
          esac
          ;;
      esac
      ;;
  esac
  case "$candidate" in
    ''|*[!0-9]*) candidate=0 ;;
  esac
  printf '%s %s' "$candidate" "$has_counter"
}

profile_tries=0
profile_has_counter=0
profile_found=0
fallback_available=0
for entry in "$entries_dir"/*.conf; do
  [ -f "$entry" ] || continue
  read -r tries has_counter <<<"$(entry_counters "$entry")"
  if grep -qF "init=${closure}/init" "$entry" 2>/dev/null; then
    profile_found=1
    profile_tries=$tries
    profile_has_counter=$has_counter
  elif [ "$has_counter" -eq 0 ] || [ "$tries" -gt 0 ]; then
    fallback_available=1
  fi
done

if [ "$profile_found" -eq 1 ] && [ "$profile_tries" -gt 0 ]; then
  echo "nod-boot: result=recover-reboot tries_left=${profile_tries}"
  "$systemctl" reboot || true
elif [ "$profile_found" -eq 1 ] && [ "$profile_has_counter" -eq 1 ] && [ "$fallback_available" -eq 1 ]; then
  echo "nod-boot: result=recover-reboot tries_left=0 fallback=available"
  "$systemctl" reboot || true
else
  echo "nod-boot: result=recover-no-tries"
fi
exit 0
