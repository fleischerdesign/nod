# shellcheck shell=bash
# nod-image-install: install the payload system onto a target disk (ADR-096).
#
# Modes:
#   nod-image-install
#       Real installation using /etc/nod-image/install.json.
#   nod-image-install --plan-only --lsblk-json FILE --config FILE --medium PATH
#       Pure selection/classification; prints one JSON plan and writes nothing.

set -o errtrace

PLAN_ONLY=false
CONFIG_FILE="${NOD_IMAGE_INSTALL_CONFIG:-/etc/nod-image/install.json}"
LSBLK_FILE=""
PROBE_JSON_FILE=""
MEDIUM_OVERRIDE=""
VALIDATE_SEED_FILE=""
VALIDATE_SEED_PIN=""
VALIDATE_SEED_NOW=""
NOD_NIXOS_INSTALL="${NOD_NIXOS_INSTALL:-nixos-install}"
WORK_DIR=""
MOUNTED_ROOT=false
MOUNTED_BOOT=false
MEDIUM_ESP_MOUNT=""
MEDIUM_SEED_ROOT=""
CURRENT_STAGE="init"
RESULT_REPORTED=false

payload=""
image_id=""
base_name=""
host_name=""
layout_version="1"
root_label=""
esp_label=""
esp_size_mib=""
target_device=""
unattended="false"
overwrite="empty-only"
after_install="reboot"
min_disk_mib=""
enrollment_pin=""
guard_paths=()

DISK_JSON=""
DISK_JSON_PATH=""
DISK_NAME=""
DISK_SIZE="0"
DISK_SERIAL=""
DISK_MODEL=""
TARGET_STATE=""
REAL_INSTALLED_IMAGE=""
REAL_INSTALLING_IMAGE=""

medium=""
selected_target=""
target_state=""
candidates=()

usage() {
  cat <<'EOF'
Usage: nod-image-install [OPTIONS]

Installs the payload system described by /etc/nod-image/install.json to a
target disk. Refuses to overwrite an installed same-image target or a busy
disk; non-empty disks require install.overwrite = "allow" and confirmation.

Options:
  --plan-only           Only select/classify a target and print a JSON plan.
  --config FILE         Install configuration JSON (default /etc/nod-image/install.json).
  --lsblk-json FILE     lsblk JSON input for --plan-only.
  --probe-json FILE     Optional read-only probe fixture for --plan-only.
  --medium PATH         Boot medium path for --plan-only.
  --validate-seed FILE  Validate a seed token file without installing.
  --enrollment-pin HEX  Image enrollment pin for --validate-seed.
  --now EPOCH           Override the current time for --validate-seed.
  -h, --help            Show this help.
EOF
}

write_all() {
  local line="$1"
  printf '%s\n' "$line" || true
  local tty
  for tty in /dev/tty1 /dev/ttyS0 /dev/console; do
    if [ -w "$tty" ]; then
      printf '%s\n' "$line" > "$tty" 2>/dev/null || true
    fi
  done
}

report_result() {
  local result="$1"
  local reason="$2"
  local stage="$3"
  RESULT_REPORTED=true
  write_all "nod-install: result=${result} reason=${reason} stage=${stage}"
}

cleanup_mounts() {
  if [ "${MOUNTED_BOOT:-false}" = true ]; then
    umount /mnt/boot 2>/dev/null || true
    MOUNTED_BOOT=false
  fi
  if [ "${MOUNTED_ROOT:-false}" = true ]; then
    umount /mnt 2>/dev/null || true
    MOUNTED_ROOT=false
  fi
  unmount_medium_seed
}

unmount_medium_seed() {
  if [ -n "${MEDIUM_ESP_MOUNT:-}" ]; then
    umount "$MEDIUM_ESP_MOUNT" 2>/dev/null || true
    rmdir "$MEDIUM_ESP_MOUNT" 2>/dev/null || true
    MEDIUM_ESP_MOUNT=""
  fi
  MEDIUM_SEED_ROOT=""
}

validate_seed_file() {
  local file="$1"
  local pin="$2"
  local now_epoch="${3:-}"
  if [ -z "$pin" ] || [ ! -f "$file" ] || [ -L "$file" ]; then
    return 1
  fi
  local size
  size=$(stat -c %s "$file" 2>/dev/null || true)
  if [ -z "$size" ] || [ "$size" -le 0 ] || [ "$size" -gt 16384 ]; then
    return 1
  fi
  if ! jq -e --arg pin "$pin" '
    type == "object"
    and .schema_version == 1
    and .kind == "batch"
    and (.coordinator_node_id | type == "string")
    and .coordinator_node_id == $pin
    and (.token_id | type == "string" and length >= 1 and length <= 256)
    and (.tenant | type == "string" and length > 0)
    and (.trust_domain | type == "string" and length > 0)
    and (.issued_by | type == "string" and length >= 1 and length <= 256)
    and (.max_uses | type == "number" and . >= 1 and . <= 1000 and floor == .)
    and ((has("host_binding") | not) or .host_binding == null)
    and ((has("replaces_node_id") | not) or .replaces_node_id == null)
    and (.nonce | type == "string" and length == 64)
    and (.signature | type == "string" and length == 128)
    and (.issued_at | type == "string" and length > 0)
    and (.expires_at | type == "string" and length > 0)
  ' "$file" >/dev/null 2>&1; then
    return 1
  fi
  local issued_at expires_at issued_epoch expires_epoch
  issued_at=$(jq -r '.issued_at // empty' "$file" 2>/dev/null || true)
  expires_at=$(jq -r '.expires_at // empty' "$file" 2>/dev/null || true)
  if [ -z "$issued_at" ] || [ -z "$expires_at" ]; then
    return 1
  fi
  issued_epoch=$(date -u -d "$issued_at" +%s 2>/dev/null || true)
  expires_epoch=$(date -u -d "$expires_at" +%s 2>/dev/null || true)
  if [ -z "$issued_epoch" ] || [ -z "$expires_epoch" ] || [ "$expires_epoch" -le "$issued_epoch" ]; then
    return 1
  fi
  if [ -z "$now_epoch" ]; then
    now_epoch=$(date -u +%s)
  fi
  if [ "$now_epoch" -ge "$expires_epoch" ]; then
    return 1
  fi
  return 0
}

cleanup() {
  local rc=$?
  trap - EXIT
  if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR" 2>/dev/null || true
  fi
  exit "$rc"
}

on_error() {
  local rc=$?
  trap - ERR
  if [ "$PLAN_ONLY" = true ]; then
    exit "$rc"
  fi
  cleanup_mounts
  if [ "$RESULT_REPORTED" != true ]; then
    report_result failed "command-failed" "$CURRENT_STAGE"
  fi
  exit "$rc"
}

trap cleanup EXIT
trap on_error ERR

fail() {
  local reason="$1"
  local stage="$2"
  local message="${3:-}"
  trap - ERR
  cleanup_mounts
  if [ -n "$message" ]; then
    write_all "$message"
  fi
  report_result failed "$reason" "$stage"
  exit 1
}

refuse() {
  local reason="$1"
  local stage="$2"
  local message="${3:-}"
  trap - ERR
  cleanup_mounts
  if [ -n "$message" ]; then
    write_all "$message"
  fi
  report_result refused "$reason" "$stage"
  exit 1
}

plan_decision=""
plan_reason=""
plan_stage=""
plan_target=""
plan_state=""
plan_confirmation=""
plan_candidates_json="[]"

emit_plan() {
  jq -n \
    --arg schema "nod-image-plan/v1" \
    --arg decision "$plan_decision" \
    --arg reason "$plan_reason" \
    --arg stage "$plan_stage" \
    --arg medium "$medium" \
    --arg target "$plan_target" \
    --arg targetState "$plan_state" \
    --arg overwrite "$overwrite" \
    --argjson unattended "$unattended" \
    --argjson minDiskSizeMiB "$min_disk_mib" \
    --argjson candidates "$plan_candidates_json" \
    --arg confirmation "$plan_confirmation" \
    '{
      schema: $schema,
      decision: $decision,
      reason: $reason,
      stage: $stage,
      medium: $medium,
      target: (if $target == "" then null else $target end),
      targetState: (if $targetState == "" then null else $targetState end),
      candidates: $candidates,
      overwrite: $overwrite,
      unattended: $unattended,
      minDiskSizeMiB: $minDiskSizeMiB,
      confirmation: (if $confirmation == "" then null else $confirmation end)
    }'
}

plan_stop_refuse() {
  plan_decision="refuse"
  plan_reason="$1"
  plan_stage="$2"
  emit_plan
  exit 0
}

normalize_path() {
  local path="$1"
  local resolved
  if [ -e "$path" ]; then
    resolved=$(readlink -f "$path")
    if [ -n "$resolved" ]; then
      printf '%s\n' "$resolved"
      return 0
    fi
  fi
  printf '%s\n' "$path"
}

load_config() {
  if [ ! -r "$CONFIG_FILE" ]; then
    printf 'nod-image-install: cannot read configuration %s\n' "$CONFIG_FILE" >&2
    exit 1
  fi
  if ! jq -e '.schema == "nod-image-install/v1"' "$CONFIG_FILE" >/dev/null 2>&1; then
    printf 'nod-image-install: invalid install configuration schema in %s\n' "$CONFIG_FILE" >&2
    exit 1
  fi
  layout_version=$(jq -r '.layoutVersion // 1' "$CONFIG_FILE")
  payload=$(jq -r '.payload // ""' "$CONFIG_FILE")
  image_id=$(jq -r '.imageId // ""' "$CONFIG_FILE")
  base_name=$(jq -r '.baseName // ""' "$CONFIG_FILE")
  host_name=$(jq -r '.hostName // ""' "$CONFIG_FILE")
  root_label=$(jq -r '.layout.rootLabel // ""' "$CONFIG_FILE")
  esp_label=$(jq -r '.layout.espLabel // ""' "$CONFIG_FILE")
  esp_size_mib=$(jq -r '.layout.espSizeMiB // ""' "$CONFIG_FILE")
  target_device=$(jq -r '.install.targetDevice // ""' "$CONFIG_FILE")
  unattended=$(jq -r '.install.unattended // false' "$CONFIG_FILE")
  overwrite=$(jq -r '.install.overwrite // "empty-only"' "$CONFIG_FILE")
  after_install=$(jq -r '.install.afterInstall // "reboot"' "$CONFIG_FILE")
  min_disk_mib=$(jq -r '.install.minDiskSizeMiB // ""' "$CONFIG_FILE")
  enrollment_pin=$(jq -r '.enrollmentPin // ""' "$CONFIG_FILE")
  mapfile -t guard_paths < <(jq -r '.guardPaths[]?' "$CONFIG_FILE")

  if [ -z "$image_id" ] || [ -z "$root_label" ] || [ -z "$esp_label" ] \
    || [ -z "$esp_size_mib" ] || [ -z "$min_disk_mib" ]; then
    printf 'nod-image-install: incomplete install configuration in %s\n' "$CONFIG_FILE" >&2
    exit 1
  fi
  case "$unattended" in
    true|false) ;;
    *)
      printf 'nod-image-install: install.unattended must be boolean\n' >&2
      exit 1
      ;;
  esac
  if [ "$PLAN_ONLY" = false ] && [ -z "$payload" ]; then
    printf 'nod-image-install: configuration is missing payload path\n' >&2
    exit 1
  fi
}

lsblk_collect() {
  local out="$1"
  local device="${2:-}"
  if [ -n "$device" ]; then
    lsblk -J -b -o name,path,type,rm,ro,size,model,serial,hotplug,mountpoints,fstype,label,pttype,partlabel "$device" > "$out"
  else
    lsblk -J -b -o name,path,type,rm,ro,size,model,serial,hotplug,mountpoints,fstype,label,pttype,partlabel > "$out"
  fi
}

load_disk_json() {
  local path="$1"
  local name
  name=$(basename "$path")
  DISK_JSON=$(jq -c --arg path "$path" --arg name "$name" '
    [
      (.blockdevices // []) | .. | objects
      | select((.path // ("/dev/" + (.name // ""))) == $path or (.name // "") == $name)
    ] | .[0] // empty
  ' "$LSBLK_FILE")
  if [ -z "$DISK_JSON" ]; then
    return 1
  fi
  DISK_JSON_PATH=$(jq -r '(.path // ("/dev/" + .name))' <<<"$DISK_JSON")
  DISK_NAME=$(jq -r '.name // ""' <<<"$DISK_JSON")
  DISK_SIZE=$(jq -r '.size // 0' <<<"$DISK_JSON")
  DISK_SERIAL=$(jq -r '.serial // ""' <<<"$DISK_JSON")
  DISK_MODEL=$(jq -r '.model // ""' <<<"$DISK_JSON")
  return 0
}

disk_is_true_field() {
  local short="$1"
  local long="$2"
  jq -e --arg short "$short" --arg long "$long" '
    (.[$short] // .[$long] // false)
    | (. == true or . == "1" or . == 1)
  ' <<<"$DISK_JSON" >/dev/null 2>&1
}

disk_is_whole_disk() {
  jq -e '.type == "disk"' <<<"$DISK_JSON" >/dev/null 2>&1
}

disk_is_readonly() {
  disk_is_true_field "ro" "read-only"
}

disk_is_removable() {
  disk_is_true_field "rm" "removable"
}

disk_is_hotplug() {
  disk_is_true_field "hotplug" "hotplug"
}

disk_children_count() {
  jq -r '[ (.children // []) | .. | objects | select(has("name")) ] | length' <<<"$DISK_JSON"
}

disk_is_busy_from_lsblk() {
  jq -e '
    def descendants: . , ((.children // [])[] | descendants);
    [ descendants ] | any(
      ((.mountpoints // []) | map(select(. != null and . != "")) | length) > 0
      or ((.mountpoint // "") != "")
      or ((.holders // []) | length) > 0
      or (((.type // "") as $t | ["lvm", "crypt", "dm", "raid0", "raid1", "raid4", "raid5", "raid6", "raid10", "mpath"] | index($t)) != null)
      or (((.fstype // "") as $f | ["LVM2_member", "linux_raid_member", "crypto_LUKS", "zfs_member"] | index($f)) != null)
    )
  ' <<<"$DISK_JSON" >/dev/null 2>&1
}

sysfs_has_holders() {
  local name holder_dir
  while IFS= read -r name; do
    if [ -z "$name" ]; then
      continue
    fi
    for holder_dir in "/sys/class/block/${name}/holders" "/sys/block/${name}/holders"; do
      if [ -d "$holder_dir" ] && [ -n "$(ls -A "$holder_dir" 2>/dev/null || true)" ]; then
        return 0
      fi
    done
  done < <(jq -r '
    def descendants: . , ((.children // [])[] | descendants);
    descendants | .name // empty
  ' <<<"$DISK_JSON")
  return 1
}

root_partition_path() {
  jq -r --arg root_label "$root_label" '
    def descendants: . , ((.children // [])[] | descendants);
    [ descendants
      | select((.label // "") == $root_label or (.partlabel // "") == "nod-root")
      | (.path // ("/dev/" + .name))
    ] | .[0] // empty
  ' <<<"$DISK_JSON"
}

read_real_markers() {
  local root_part="$1"
  local tmp
  REAL_INSTALLED_IMAGE=""
  REAL_INSTALLING_IMAGE=""
  if [ -z "$root_part" ]; then
    return 0
  fi
  tmp=$(mktemp -d /run/nod-image-probe.XXXXXX)
  if mount -o ro,noload "$root_part" "$tmp" 2>/dev/null; then
    if [ -f "$tmp/var/lib/nod-image/installed.json" ]; then
      REAL_INSTALLED_IMAGE=$(jq -r '.imageId // empty' "$tmp/var/lib/nod-image/installed.json" 2>/dev/null || true)
    fi
    if [ -f "$tmp/var/lib/nod-image/installing.json" ]; then
      REAL_INSTALLING_IMAGE=$(jq -r '.imageId // empty' "$tmp/var/lib/nod-image/installing.json" 2>/dev/null || true)
    fi
    if ! umount "$tmp" 2>/dev/null; then
      rmdir "$tmp" 2>/dev/null || true
      return 1
    fi
  fi
  rmdir "$tmp" 2>/dev/null || true
  return 0
}

disk_is_empty_plan() {
  local probe_sigs=""
  if [ -n "$PROBE_JSON_FILE" ] && [ -f "$PROBE_JSON_FILE" ]; then
    probe_sigs=$(jq -r --arg dev "$DISK_JSON_PATH" '
      if (.[$dev]? != null) and (.[$dev] | has("signatures"))
      then (.[$dev].signatures | length)
      else empty
      end
    ' "$PROBE_JSON_FILE" 2>/dev/null || true)
  fi
  if [ -n "$probe_sigs" ] && [ "$probe_sigs" -gt 0 ]; then
    return 1
  fi
  if [ "$(disk_children_count)" -ne 0 ]; then
    return 1
  fi
  if [ -n "$probe_sigs" ]; then
    return 0
  fi
  jq -e '
    ((.pttype // "") == "")
    and ((.fstype // "") == "")
    and ((.label // "") == "")
  ' <<<"$DISK_JSON" >/dev/null 2>&1
}

disk_is_empty_real() {
  local target="$1"
  if [ "$(disk_children_count)" -ne 0 ]; then
    return 1
  fi
  local wipes
  wipes=$(wipefs --no-act --json "$target" 2>/dev/null || true)
  if [ -n "$wipes" ]; then
    if printf '%s' "$wipes" | jq -e '(.signatures // []) | length == 0' >/dev/null 2>&1; then
      return 0
    fi
    return 1
  fi
  local plain
  plain=$(wipefs --no-act "$target" 2>/dev/null | tail -n +2 || true)
  if [ -z "$plain" ]; then
    return 0
  fi
  return 1
}

classify_target() {
  local target="$1"
  TARGET_STATE=""
  if ! load_disk_json "$target"; then
    return 1
  fi
  if disk_is_busy_from_lsblk; then
    TARGET_STATE="busy"
    return 0
  fi
  if [ "$PLAN_ONLY" = false ] && sysfs_has_holders; then
    TARGET_STATE="busy"
    return 0
  fi
  local root_part
  root_part=$(root_partition_path)
  local installed_image=""
  local installing_image=""
  if [ -n "$root_part" ]; then
    if [ "$PLAN_ONLY" = true ]; then
      if [ -n "$PROBE_JSON_FILE" ] && [ -f "$PROBE_JSON_FILE" ]; then
        installed_image=$(jq -r --arg dev "$DISK_JSON_PATH" '.[$dev].installed.imageId // empty' "$PROBE_JSON_FILE" 2>/dev/null || true)
        installing_image=$(jq -r --arg dev "$DISK_JSON_PATH" '.[$dev].installing.imageId // empty' "$PROBE_JSON_FILE" 2>/dev/null || true)
      fi
    else
      if ! read_real_markers "$root_part"; then
        TARGET_STATE="busy"
        return 0
      fi
      installed_image="$REAL_INSTALLED_IMAGE"
      installing_image="$REAL_INSTALLING_IMAGE"
    fi
  fi
  if [ -n "$root_part" ] && [ -n "$installed_image" ] && [ "$installed_image" = "$image_id" ]; then
    TARGET_STATE="installed-same"
    return 0
  fi
  if [ -n "$root_part" ] && [ -n "$installed_image" ]; then
    TARGET_STATE="non-empty"
    return 0
  fi
  if [ -n "$root_part" ] && [ -n "$installing_image" ] && [ "$installing_image" = "$image_id" ]; then
    TARGET_STATE="partial-same"
    return 0
  fi
  if [ -n "$root_part" ] && [ -n "$installing_image" ]; then
    TARGET_STATE="non-empty"
    return 0
  fi
  if [ "$PLAN_ONLY" = true ]; then
    if disk_is_empty_plan; then
      TARGET_STATE="empty"
    else
      TARGET_STATE="non-empty"
    fi
  else
    if disk_is_empty_real "$target"; then
      TARGET_STATE="empty"
    else
      TARGET_STATE="non-empty"
    fi
  fi
  return 0
}

find_medium() {
  local root_source
  local root_fs_label
  local pkname
  root_source=$(findmnt -n -o SOURCE / | head -n1)
  if [ -z "$root_source" ]; then
    refuse "medium-unknown" "medium" "cannot determine the root filesystem device"
  fi
  root_source=$(readlink -f "$root_source")
  if [ ! -b "$root_source" ]; then
    refuse "medium-unknown" "medium" "root filesystem source ${root_source} is not a block device"
  fi
  root_fs_label=$(lsblk -no LABEL "$root_source" | head -n1 || true)
  if [ "$root_fs_label" != "nod-installer" ]; then
    refuse "not-installer-medium" "medium" "root filesystem is not a nod installer medium (label nod-installer)"
  fi
  pkname=$(lsblk -no PKNAME "$root_source" | head -n1 || true)
  if [ -z "$pkname" ]; then
    refuse "medium-unknown" "medium" "cannot determine the whole disk of ${root_source}"
  fi
  printf '/dev/%s\n' "$pkname"
}

medium_esp_partition() {
  local listing
  listing=$(lsblk -J -b -o name,path,type,fstype,label,partlabel "$medium" 2>/dev/null || true)
  if [ -z "$listing" ]; then
    return 1
  fi
  local path
  path=$(jq -r '
    def descendants: . , ((.children // [])[] | descendants);
    [ .blockdevices[]
      | objects
      | descendants
      | objects
      | select(.type == "part")
      | select(
          ((.fstype // "") == "vfat")
          or ((.fstype // "") == "fat")
          or ((.label // "") == "ESP")
          or ((.partlabel // "") == "ESP")
          or ((.partlabel // "") == "nod-esp")
        )
      | (.path // ("/dev/" + (.name // "")))
    ] | .[0] // empty
  ' <<<"$listing")
  if [ -z "$path" ]; then
    return 1
  fi
  printf '%s\n' "$path"
}

prepare_seed_token() {
  local esp
  esp=$(medium_esp_partition || true)
  if [ -z "$esp" ] || [ ! -b "$esp" ]; then
    return 0
  fi
  local seed_root
  local mounted_at
  mounted_at=$(findmnt -rn -o TARGET --source "$esp" 2>/dev/null | head -n1 || true)
  if [ -n "$mounted_at" ]; then
    seed_root="$mounted_at"
  else
    local mount_point
    mount_point=$(mktemp -d /run/nod-image-seed.XXXXXX)
    if ! mount -o ro "$esp" "$mount_point" 2>/dev/null; then
      rmdir "$mount_point" 2>/dev/null || true
      return 0
    fi
    MEDIUM_ESP_MOUNT="$mount_point"
    seed_root="$mount_point"
  fi
  local seed="$seed_root/nod-seed/enrollment.token"
  if [ ! -e "$seed" ] && [ ! -L "$seed" ]; then
    unmount_medium_seed
    return 0
  fi
  if ! validate_seed_file "$seed" "$enrollment_pin" ""; then
    refuse "seed-invalid" "$CURRENT_STAGE" "enrollment seed token on the installer medium is invalid"
  fi
  MEDIUM_SEED_ROOT="$seed_root"
}

target_nod_owner() {
  local uid gid
  uid=$(awk -F: '$1 == "nod" { print $3; exit }' /mnt/etc/passwd 2>/dev/null || true)
  gid=$(awk -F: '$1 == "nod" { print $4; exit }' /mnt/etc/passwd 2>/dev/null || true)
  if [ -z "$uid" ] || [ -z "$gid" ]; then
    return 1
  fi
  printf '%s:%s\n' "$uid" "$gid"
}

install_seed_token() {
  if [ -z "$MEDIUM_SEED_ROOT" ]; then
    return 0
  fi
  local seed="$MEDIUM_SEED_ROOT/nod-seed/enrollment.token"
  if ! validate_seed_file "$seed" "$enrollment_pin" ""; then
    refuse "seed-invalid" "verify" "enrollment seed token on the installer medium is invalid"
  fi
  local owner uid gid
  if ! owner=$(target_nod_owner); then
    fail "verify-failed" "verify" "installed system has no nod service user for the enrollment seed"
  fi
  uid="${owner%%:*}"
  gid="${owner##*:}"
  install -d -m 0750 -o "$uid" -g "$gid" /mnt/var/lib/nod ||
    fail "verify-failed" "verify" "cannot create the target nod state directory"
  install -d -m 0700 -o "$uid" -g "$gid" /mnt/var/lib/nod/private ||
    fail "verify-failed" "verify" "cannot create the target nod private directory"
  install -m 0600 -o "$uid" -g "$gid" "$seed" /mnt/var/lib/nod/private/enrollment.token ||
    fail "verify-failed" "verify" "cannot copy the enrollment seed token to the target"
}

target_candidates_json() {
  if [ "${#candidates[@]}" -eq 0 ]; then
    printf '[]'
  else
    jq -n --args '$ARGS.positional' "${candidates[@]}"
  fi
}

auto_candidates() {
  local min_bytes
  min_bytes=$((min_disk_mib * 1048576))
  local path
  local -a raw_candidates=()
  mapfile -t raw_candidates < <(jq -r \
    --arg medium "$medium" \
    --argjson min_bytes "$min_bytes" '
    (.blockdevices // [])[]
    | select(.type == "disk")
    | select(((.ro // ."read-only" // false) | (. != true and . != "1" and . != 1)))
    | select(((.rm // .removable // false) | (. != true and . != "1" and . != 1)))
    | select(((.hotplug // false) | (. != true and . != "1" and . != 1)))
    | select((.path // ("/dev/" + .name)) != $medium)
    | select((.size // 0) >= $min_bytes)
    | (.path // ("/dev/" + .name))
  ' "$LSBLK_FILE")
  candidates=()
  for path in "${raw_candidates[@]}"; do
    case "$path" in
      /dev/loop*|/dev/ram*|/dev/zram*|/dev/sr*|/dev/mmcblk*boot*|/dev/*rpmb*)
        continue
        ;;
    esac
    candidates+=("$path")
  done
}

show_interactive_target() {
  local partitions
  partitions=$(jq -r '
    def descendants: . , ((.children // [])[] | descendants);
    [ descendants
      | select((.type // "") == "part")
      | "  " + (.name // "") + " size=" + ((.size // 0) | tostring)
        + " fstype=" + (.fstype // "-") + " label=" + (.label // "-")
    ] | join("\n")
  ' <<<"$DISK_JSON")
  write_all "Target disk: ${DISK_JSON_PATH} name=${DISK_NAME} model=${DISK_MODEL:-unknown} serial=${DISK_SERIAL:-unknown} size_bytes=${DISK_SIZE}"
  write_all "State: ${TARGET_STATE}"
  if [ -n "$partitions" ]; then
    write_all "Partitions:"
    local line
    while IFS= read -r line; do
      write_all "$line"
    done <<<"$partitions"
  else
    write_all "Partitions: none"
  fi
}

confirm_interactive() {
  local answer=""
  show_interactive_target
  write_all "Type 'erase ${DISK_NAME}' to continue:"
  if [ -r /dev/tty1 ] && [ -w /dev/tty1 ]; then
    IFS= read -r answer < /dev/tty1 || answer=""
  else
    IFS= read -r answer || answer=""
  fi
  if [ "$answer" != "erase ${DISK_NAME}" ]; then
    refuse "confirmation-mismatch" "confirm" "confirmation did not match; nothing was written"
  fi
}

select_target() {
  local min_bytes
  min_bytes=$((min_disk_mib * 1048576))
  if [ -n "$target_device" ]; then
    local target
    target=$(normalize_path "$target_device")
    if [ "$PLAN_ONLY" = false ] && [ ! -b "$target" ]; then
      refuse "target-not-found" "select" "target device ${target_device} is not a block device"
    fi
    if ! load_disk_json "$target"; then
      if [ "$PLAN_ONLY" = true ]; then
        plan_target="$target"
        plan_stop_refuse "target-not-found" "select"
      fi
      refuse "target-not-found" "select" "target device ${target_device} was not found"
    fi
    local canonical
    canonical="$DISK_JSON_PATH"
    selected_target="$canonical"
    if [ "$PLAN_ONLY" = true ]; then
      plan_target="$canonical"
    fi
    if ! disk_is_whole_disk; then
      if [ "$PLAN_ONLY" = true ]; then
        plan_stop_refuse "target-not-disk" "select"
      fi
      refuse "target-not-disk" "select" "target ${canonical} is not a whole disk"
    fi
    if disk_is_readonly; then
      if [ "$PLAN_ONLY" = true ]; then
        plan_stop_refuse "target-read-only" "select"
      fi
      refuse "target-read-only" "select" "target ${canonical} is read-only"
    fi
    if [ "$canonical" = "$medium" ] || [ "$DISK_NAME" = "$(basename "$medium")" ]; then
      if [ "$PLAN_ONLY" = true ]; then
        plan_stop_refuse "target-is-medium" "select"
      fi
      refuse "target-is-medium" "select" "target ${canonical} is the running boot medium"
    fi
    if [ "$DISK_SIZE" -lt "$min_bytes" ]; then
      if [ "$PLAN_ONLY" = true ]; then
        plan_stop_refuse "target-too-small" "select"
      fi
      refuse "target-too-small" "select" "target ${canonical} is smaller than the minimum ${min_disk_mib} MiB"
    fi
    return 0
  fi

  auto_candidates
  plan_candidates_json=$(target_candidates_json)
  if [ "${#candidates[@]}" -eq 0 ]; then
    if [ "$PLAN_ONLY" = true ]; then
      plan_stop_refuse "no-target" "select"
    fi
    refuse "no-target" "select" "no eligible whole target disk was found"
  fi
  if [ "${#candidates[@]}" -gt 1 ]; then
    local listing
    listing=$(printf '%s, ' "${candidates[@]}")
    listing=${listing%, }
    if [ "$PLAN_ONLY" = true ]; then
      plan_stop_refuse "ambiguous-target" "select"
    fi
    refuse "ambiguous-target" "select" "multiple eligible target disks found: ${listing}"
  fi
  selected_target="${candidates[0]}"
  if [ "$PLAN_ONLY" = true ]; then
    plan_target="$selected_target"
  fi
}

partition_target() {
  local target="$1"
  local esp_sectors
  esp_sectors=$((esp_size_mib * 2048))
  wipefs -a "$target"
  sgdisk --zap-all "$target"
  sgdisk --clear \
    --new=1:2048:"+${esp_sectors}" \
    --typecode=1:ef00 \
    --change-name=1:nod-esp \
    --new=2:0:0 \
    --typecode=2:8304 \
    --change-name=2:nod-root \
    "$target"
  partx -u "$target" || blockdev --rereadpt "$target"
  udevadm settle || true
}

resolve_partitions() {
  local target="$1"
  local attempt=0
  local listing
  local esp_part=""
  local root_part=""
  while [ "$attempt" -lt 10 ]; do
    attempt=$((attempt + 1))
    listing=$(mktemp "${WORK_DIR}/parts.XXXXXX")
    lsblk -J -b -o name,path,type,partlabel,label "$target" > "$listing"
    esp_part=$(jq -r '[.. | objects | select((.partlabel // "") == "nod-esp") | (.path // ("/dev/" + .name))] | .[0] // empty' "$listing")
    root_part=$(jq -r '[.. | objects | select((.partlabel // "") == "nod-root") | (.path // ("/dev/" + .name))] | .[0] // empty' "$listing")
    rm -f "$listing"
    if [ -n "$esp_part" ] && [ -n "$root_part" ]; then
      printf '%s\n%s\n' "$esp_part" "$root_part"
      return 0
    fi
    udevadm settle || true
    sleep 1
  done
  return 1
}

cleanup_install_activation_state() {
  # nixos-install runs the target activation/tmpfiles during nixos-enter,
  # which can create empty declared state directories (for example
  # /var/lib/nod and its private/shared subdirectories). Remove only
  # directories that contain nothing but directories so the installed image
  # starts without runtime state; non-empty guard paths stay and fail verify.
  local guard
  for guard in "${guard_paths[@]}"; do
    case "$guard" in
      ""|"/") continue ;;
    esac
    if [ -d "/mnt${guard}" ] && [ ! -L "/mnt${guard}" ]; then
      if [ -z "$(find "/mnt${guard}" -mindepth 1 ! -type d -print -quit 2>/dev/null || true)" ]; then
        rm -rf -- "/mnt${guard:?}"
      fi
    fi
  done
}

verify_installation() {
  local payload_path="$1"
  if ! nix path-info --store /mnt -r "$payload_path" >/dev/null; then
    fail "verify-failed" "verify" "installed store is missing the payload closure"
  fi
  if [ ! -f /mnt/boot/EFI/BOOT/BOOTX64.EFI ]; then
    fail "verify-failed" "verify" "installed ESP is missing EFI/BOOT/BOOTX64.EFI"
  fi
  local entry
  entry=$(find /mnt/boot/loader/entries -maxdepth 1 -name '*.conf' -print -quit 2>/dev/null || true)
  if [ -z "$entry" ]; then
    fail "verify-failed" "verify" "installed ESP is missing a systemd-boot loader entry"
  fi
  local guard
  for guard in "${guard_paths[@]}"; do
    if [ -e "/mnt${guard}" ]; then
      fail "secret-present" "verify" "unexpected runtime state present in the installed image: ${guard}"
    fi
  done
  if [ -e /mnt/var/lib/nod ]; then
    fail "secret-present" "verify" "unexpected /var/lib/nod present in the installed image"
  fi
  if [ -e /mnt/var/lib/nod/private/node.key ]; then
    fail "secret-present" "verify" "unexpected node.key present in the installed image"
  fi
}

real_install() {
  CURRENT_STAGE="partition"
  write_all "nod-image-install: image=${base_name} host=${host_name} imageId=${image_id} target=${selected_target} state=${target_state} serial=${DISK_SERIAL}"

  partition_target "$selected_target"

  CURRENT_STAGE="format"
  local partitions
  if ! partitions=$(resolve_partitions "$selected_target"); then
    fail "partition-missing" "partition" "could not resolve nod-esp/nod-root partitions"
  fi
  local -a partition_paths=()
  mapfile -t partition_paths <<<"$partitions"
  local part_esp_part="${partition_paths[0]:-}"
  local part_root_part="${partition_paths[1]:-}"
  if [ -z "$part_esp_part" ] || [ -z "$part_root_part" ] \
    || [ ! -b "$part_esp_part" ] || [ ! -b "$part_root_part" ]; then
    fail "partition-missing" "partition" "partition devices are not available"
  fi

  mkfs.vfat -F32 -n "$esp_label" "$part_esp_part"
  mkfs.ext4 -F -L "$root_label" "$part_root_part"

  mkdir -p /mnt
  mount "$part_root_part" /mnt
  MOUNTED_ROOT=true
  mkdir -p /mnt/boot
  mount "$part_esp_part" /mnt/boot
  MOUNTED_BOOT=true

  mkdir -p /mnt/var/lib/nod-image
  local started_at
  started_at=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
  jq -n \
    --arg schema "nod-image-install-state/v1" \
    --arg imageId "$image_id" \
    --arg payload "$payload" \
    --argjson layoutVersion "$layout_version" \
    --arg startedAt "$started_at" \
    --arg targetSerial "$DISK_SERIAL" \
    '{
      schema: $schema,
      imageId: $imageId,
      payload: $payload,
      layoutVersion: $layoutVersion,
      startedAt: $startedAt,
      targetSerial: $targetSerial
    }' > /mnt/var/lib/nod-image/installing.json
  sync

  CURRENT_STAGE="install"
  if ! "$NOD_NIXOS_INSTALL" --root /mnt --system "$payload" \
    --no-root-passwd --no-channel-copy --substituters ""; then
    fail "install-failed" "install" "nixos-install failed"
  fi

  cleanup_install_activation_state

  CURRENT_STAGE="verify"
  verify_installation "$payload"
  install_seed_token

  local installed_at
  installed_at=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
  jq -n \
    --arg schema "nod-image-install-state/v1" \
    --arg imageId "$image_id" \
    --arg payload "$payload" \
    --argjson layoutVersion "$layout_version" \
    --arg installedAt "$installed_at" \
    --arg targetSerial "$DISK_SERIAL" \
    '{
      schema: $schema,
      imageId: $imageId,
      payload: $payload,
      layoutVersion: $layoutVersion,
      installedAt: $installedAt,
      targetSerial: $targetSerial
    }' > /mnt/var/lib/nod-image/installing.json.new
  mv /mnt/var/lib/nod-image/installing.json.new /mnt/var/lib/nod-image/installing.json
  mv /mnt/var/lib/nod-image/installing.json /mnt/var/lib/nod-image/installed.json
  sync

  umount /mnt/boot
  MOUNTED_BOOT=false
  umount /mnt
  MOUNTED_ROOT=false
  unmount_medium_seed
  sync

  CURRENT_STAGE="finish"
  report_result installed "ok" "finish"
  if [ "$after_install" = "poweroff" ]; then
    systemctl --no-block poweroff || true
  else
    systemctl --no-block reboot || true
  fi
}

main() {
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --plan-only)
        PLAN_ONLY=true
        shift
        ;;
      --config)
        CONFIG_FILE="${2:?--config requires a path}"
        shift 2
        ;;
      --lsblk-json)
        LSBLK_FILE="${2:?--lsblk-json requires a path}"
        shift 2
        ;;
      --probe-json)
        PROBE_JSON_FILE="${2:?--probe-json requires a path}"
        shift 2
        ;;
      --medium)
        MEDIUM_OVERRIDE="${2:?--medium requires a device}"
        shift 2
        ;;
      --validate-seed)
        VALIDATE_SEED_FILE="${2:?--validate-seed requires a path}"
        shift 2
        ;;
      --enrollment-pin)
        VALIDATE_SEED_PIN="${2:?--enrollment-pin requires a hex node id}"
        shift 2
        ;;
      --now)
        VALIDATE_SEED_NOW="${2:?--now requires an epoch second}"
        shift 2
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        printf 'nod-image-install: unknown argument: %s\n' "$1" >&2
        exit 2
        ;;
    esac
  done

  if [ -n "$VALIDATE_SEED_FILE" ]; then
    if [ -z "$VALIDATE_SEED_PIN" ]; then
      printf 'nod-image-install: --validate-seed requires --enrollment-pin\n' >&2
      exit 2
    fi
    if validate_seed_file "$VALIDATE_SEED_FILE" "$VALIDATE_SEED_PIN" "$VALIDATE_SEED_NOW"; then
      printf 'seed-valid\n'
      exit 0
    fi
    printf 'seed-invalid\n'
    exit 1
  fi

  load_config

  if [ "$PLAN_ONLY" = true ]; then
    if [ -z "$LSBLK_FILE" ] || [ ! -r "$LSBLK_FILE" ]; then
      printf 'nod-image-install: --plan-only requires --lsblk-json FILE\n' >&2
      exit 2
    fi
    if [ -z "$MEDIUM_OVERRIDE" ]; then
      printf 'nod-image-install: --plan-only requires --medium PATH\n' >&2
      exit 2
    fi
    medium=$(normalize_path "$MEDIUM_OVERRIDE")
  else
    CURRENT_STAGE="medium"
    WORK_DIR=$(mktemp -d /run/nod-image.XXXXXX)
    LSBLK_FILE="${WORK_DIR}/lsblk.json"
    medium=$(find_medium)
    udevadm settle || true
    lsblk_collect "$LSBLK_FILE"
    prepare_seed_token
  fi

  CURRENT_STAGE="select"
  select_target

  CURRENT_STAGE="classify"
  if ! classify_target "$selected_target"; then
    if [ "$PLAN_ONLY" = true ]; then
      plan_stop_refuse "target-not-found" "select"
    fi
    refuse "target-not-found" "select" "target ${selected_target} disappeared"
  fi
  target_state="$TARGET_STATE"

  if [ "$PLAN_ONLY" = true ]; then
    plan_target="$DISK_JSON_PATH"
    plan_state="$target_state"
  fi

  case "$target_state" in
    installed-same)
      if [ "$PLAN_ONLY" = true ]; then
        plan_decision="already-installed"
        plan_reason="installed-same"
        plan_stage="classify"
        emit_plan
        exit 0
      fi
      write_all "already installed, remove medium"
      report_result "already-installed" "installed-same" "classify"
      sync || true
      systemctl --no-block poweroff || true
      exit 0
      ;;
    busy)
      if [ "$PLAN_ONLY" = true ]; then
        plan_stop_refuse "target-busy" "classify"
      fi
      refuse "target-busy" "classify" "target ${selected_target} is busy (mounted, swap, dm/md/LVM)"
      ;;
  esac

  if [ "$target_state" = "non-empty" ] && [ "$overwrite" != "allow" ]; then
    if [ "$PLAN_ONLY" = true ]; then
      plan_stop_refuse "target-not-empty" "confirm"
    fi
    refuse "target-not-empty" "confirm" "target ${selected_target} is not empty (overwrite = empty-only)"
  fi

  if [ "$PLAN_ONLY" = true ]; then
    plan_decision="install"
    plan_reason="ok"
    plan_stage="select"
    if [ "$unattended" = false ]; then
      plan_confirmation="required"
    fi
    emit_plan
    exit 0
  fi

  CURRENT_STAGE="confirm"
  if [ "$unattended" = false ]; then
    confirm_interactive
  fi

  real_install
}

main "$@"
