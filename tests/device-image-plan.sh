#!/usr/bin/env bash
# Pure disk-selection/classification tests for nod-image-install --plan-only.
set -euo pipefail

NOD_INSTALL="${1:?usage: device-image-plan.sh PATH-TO-nod-image-install}"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

mk_config() {
  local out="$1"
  local image="$2"
  local target="$3"
  local unattended="$4"
  local overwrite="$5"
  local min="${6:-2048}"
  jq -n \
    --arg imageId "$image" \
    --arg target "$target" \
    --argjson unattended "$unattended" \
    --arg overwrite "$overwrite" \
    --argjson min "$min" \
    '{
      schema: "nod-image-install/v1",
      layoutVersion: 1,
      payload: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nixos-system-device",
      imageId: $imageId,
      baseName: "nod-device",
      hostName: "device",
      layout: { espSizeMiB: 512, espLabel: "NOD-ESP", rootLabel: "nod-root" },
      install: {
        targetDevice: (if $target == "" then null else $target end),
        unattended: $unattended,
        overwrite: $overwrite,
        afterInstall: "reboot",
        minDiskSizeMiB: $min
      },
      guardPaths: [ "/var/lib/nod" ]
    }' > "$out"
}

plan() {
  local lsblk="$1"
  local cfg="$2"
  local medium="$3"
  local probe="${4:-}"
  local -a args=(--plan-only --lsblk-json "$lsblk" --config "$cfg" --medium "$medium")
  if [ -n "$probe" ]; then
    args+=(--probe-json "$probe")
  fi
  "$NOD_INSTALL" "${args[@]}"
}

assert_field() {
  local json="$1"
  local field="$2"
  local expected="$3"
  local label="$4"
  local actual
  actual=$(jq -r --arg f "$field" '.[$f]' <<<"$json")
  if [ "$actual" != "$expected" ]; then
    echo "FAIL ${label}: ${field}=${actual} expected=${expected}" >&2
    exit 1
  fi
}

assert_contains() {
  local json="$1"
  local jq_filter="$2"
  local label="$3"
  if ! jq -e "$jq_filter" <<<"$json" >/dev/null; then
    echo "FAIL ${label}: filter ${jq_filter} failed on ${json}" >&2
    exit 1
  fi
}

cfg_auto_empty="$WORK/auto-empty.json"
mk_config "$cfg_auto_empty" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" true "empty-only"
cfg_auto_allow="$WORK/auto-allow.json"
mk_config "$cfg_auto_allow" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" true "allow"
cfg_auto_interactive="$WORK/auto-interactive.json"
mk_config "$cfg_auto_interactive" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" false "empty-only"
cfg_auto_interactive_allow="$WORK/auto-interactive-allow.json"
mk_config "$cfg_auto_interactive_allow" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" false "allow"
cfg_target_medium="$WORK/target-medium.json"
mk_config "$cfg_target_medium" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/sda" true "empty-only"
cfg_target_removable="$WORK/target-removable.json"
mk_config "$cfg_target_removable" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/sdb" true "empty-only"
cfg_target_small="$WORK/target-small.json"
mk_config "$cfg_target_small" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdsmall" true "empty-only"
cfg_target_part="$WORK/target-part.json"
mk_config "$cfg_target_part" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdb1" true "empty-only"
cfg_target_ro="$WORK/target-ro.json"
mk_config "$cfg_target_ro" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdro" true "empty-only"
cfg_target_busy="$WORK/target-busy.json"
mk_config "$cfg_target_busy" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdbusy" true "empty-only"
cfg_target_lvm="$WORK/target-lvm.json"
mk_config "$cfg_target_lvm" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdlvm" true "empty-only"
cfg_target_gpt="$WORK/target-gpt.json"
mk_config "$cfg_target_gpt" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdgpt" true "empty-only"
cfg_target_gpt_allow="$WORK/target-gpt-allow.json"
mk_config "$cfg_target_gpt_allow" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdgpt" true "allow"
cfg_target_gpt_interactive_allow="$WORK/target-gpt-interactive-allow.json"
mk_config "$cfg_target_gpt_interactive_allow" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "/dev/vdgpt" false "allow"
cfg_installed="$WORK/installed.json"
mk_config "$cfg_installed" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" true "empty-only"
cfg_installed_other="$WORK/installed-other.json"
mk_config "$cfg_installed_other" "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" "" true "empty-only"
cfg_partial="$WORK/partial.json"
mk_config "$cfg_partial" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" true "empty-only"
cfg_two="$WORK/two.json"
mk_config "$cfg_two" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "" true "empty-only"

# lsblk fixtures.
cat > "$WORK/medium-target.json" <<'EOF'
{"blockdevices":[
 {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"ro":false,"size":4294967296,"model":"MEDIUM","serial":"MED01","hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null,
  "children":[
   {"name":"sda1","path":"/dev/sda1","type":"part","size":268435456,"mountpoints":[],"fstype":"vfat","label":"ESP","partlabel":null},
   {"name":"sda2","path":"/dev/sda2","type":"part","size":4026531840,"mountpoints":[],"fstype":"ext4","label":"nod-installer","partlabel":null}
  ]},
 {"name":"vdb","path":"/dev/vdb","type":"disk","rm":false,"ro":false,"size":4294967296,"model":"TARGET","serial":"TGT01","hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null}
]}
EOF

cat > "$WORK/medium-only.json" <<'EOF'
{"blockdevices":[
 {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null,
  "children":[{"name":"sda2","path":"/dev/sda2","type":"part","size":4026531840,"mountpoints":[],"fstype":"ext4","label":"nod-installer","partlabel":null}]}
]}
EOF

cat > "$WORK/removable.json" <<'EOF'
{"blockdevices":[
 {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null},
 {"name":"sdb","path":"/dev/sdb","type":"disk","rm":true,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null},
 {"name":"sdc","path":"/dev/sdc","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":true,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null},
 {"name":"sdd","path":"/dev/sdd","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null},
 {"name":"loop0","path":"/dev/loop0","type":"loop","rm":false,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null}
]}
EOF

cat > "$WORK/targets.json" <<'EOF'
{"blockdevices":[
 {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null},
 {"name":"vdb","path":"/dev/vdb","type":"disk","rm":false,"ro":false,"size":4294967296,"model":"TARGET","serial":"TGT01","hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null,
  "children":[{"name":"vdb1","path":"/dev/vdb1","type":"part","size":4294967296,"mountpoints":[],"fstype":null,"label":null,"partlabel":null}]},
 {"name":"vdsmall","path":"/dev/vdsmall","type":"disk","rm":false,"ro":false,"size":1073741824,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null},
 {"name":"vdro","path":"/dev/vdro","type":"disk","rm":false,"ro":true,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null},
 {"name":"vdbusy","path":"/dev/vdbusy","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null,
  "children":[{"name":"vdbusy1","path":"/dev/vdbusy1","type":"part","size":4294967296,"mountpoints":["/mnt"],"fstype":"ext4","label":"data","partlabel":null}]},
 {"name":"vdlvm","path":"/dev/vdlvm","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null,
  "children":[{"name":"vdlvm1","path":"/dev/vdlvm1","type":"part","size":4294967296,"mountpoints":[],"fstype":"LVM2_member","label":null,"partlabel":null}]},
 {"name":"vdgpt","path":"/dev/vdgpt","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null}
]}
EOF

cat > "$WORK/two-disks.json" <<'EOF'
{"blockdevices":[
 {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null},
 {"name":"vdb","path":"/dev/vdb","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null},
 {"name":"vdc","path":"/dev/vdc","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":null,"partlabel":null}
]}
EOF

cat > "$WORK/lsblk-installed.json" <<'EOF'
{"blockdevices":[
 {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"ro":false,"size":4294967296,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null},
 {"name":"vdb","path":"/dev/vdb","type":"disk","rm":false,"ro":false,"size":4294967296,"hotplug":false,"mountpoints":[],"fstype":null,"label":null,"pttype":"gpt","partlabel":null,
  "children":[
   {"name":"vdb1","path":"/dev/vdb1","type":"part","size":268435456,"mountpoints":[],"fstype":"vfat","label":"NOD-ESP","partlabel":"nod-esp"},
   {"name":"vdb2","path":"/dev/vdb2","type":"part","size":4026531840,"mountpoints":[],"fstype":"ext4","label":"nod-root","partlabel":"nod-root"}
  ]}
]}
EOF

cat > "$WORK/probe-installed.json" <<'EOF'
{"/dev/vdb": {"installed": {"imageId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}, "signatures": ["gpt"]}}
EOF
cat > "$WORK/probe-partial.json" <<'EOF'
{"/dev/vdb": {"installing": {"imageId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}, "signatures": ["gpt"]}}
EOF
cat > "$WORK/probe-other.json" <<'EOF'
{"/dev/vdb": {"installed": {"imageId": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}, "signatures": ["gpt"]}}
EOF
cat > "$WORK/probe-signed-gpt.json" <<'EOF'
{"/dev/vdgpt": {"signatures": ["gpt"]}}
EOF

# Auto selection excludes the medium and picks the sole eligible disk.
out=$(plan "$WORK/medium-target.json" "$cfg_auto_empty" /dev/sda)
assert_field "$out" decision install "auto install"
assert_field "$out" target /dev/vdb "auto target"
assert_field "$out" targetState empty "auto state"
assert_contains "$out" '.candidates == ["/dev/vdb"]' "auto candidates"

# No other disk: no-target; explicit medium: target-is-medium.
out=$(plan "$WORK/medium-only.json" "$cfg_auto_empty" /dev/sda)
assert_field "$out" decision refuse "no target"
assert_field "$out" reason no-target "no target reason"
out=$(plan "$WORK/medium-target.json" "$cfg_target_medium" /dev/sda)
assert_field "$out" decision refuse "explicit medium"
assert_field "$out" reason target-is-medium "explicit medium reason"

# Removable/hotplug/loop excluded from auto; explicit removable allowed.
out=$(plan "$WORK/removable.json" "$cfg_auto_empty" /dev/sda)
assert_field "$out" decision install "auto excludes removable"
assert_field "$out" target /dev/sdd "auto excludes removable target"
out=$(plan "$WORK/removable.json" "$cfg_target_removable" /dev/sda)
assert_field "$out" decision install "explicit removable"
assert_field "$out" target /dev/sdb "explicit removable target"

# Invalid explicit targets.
out=$(plan "$WORK/targets.json" "$cfg_target_small" /dev/sda)
assert_field "$out" decision refuse "too small"
assert_field "$out" reason target-too-small "too small reason"
out=$(plan "$WORK/targets.json" "$cfg_target_part" /dev/sda)
assert_field "$out" decision refuse "partition target"
assert_field "$out" reason target-not-disk "partition target reason"
out=$(plan "$WORK/targets.json" "$cfg_target_ro" /dev/sda)
assert_field "$out" decision refuse "read-only target"
assert_field "$out" reason target-read-only "read-only reason"

# Busy states.
out=$(plan "$WORK/targets.json" "$cfg_target_busy" /dev/sda)
assert_field "$out" decision refuse "busy mounted"
assert_field "$out" reason target-busy "busy mounted reason"
assert_field "$out" targetState busy "busy mounted state"
out=$(plan "$WORK/targets.json" "$cfg_target_lvm" /dev/sda)
assert_field "$out" decision refuse "busy lvm"
assert_field "$out" reason target-busy "busy lvm reason"

# Multiple candidates.
out=$(plan "$WORK/two-disks.json" "$cfg_two" /dev/sda)
assert_field "$out" decision refuse "ambiguous"
assert_field "$out" reason ambiguous-target "ambiguous reason"
assert_contains "$out" '.candidates == ["/dev/vdb","/dev/vdc"]' "ambiguous candidates"

# Non-empty policy and interactive confirmation requirement.
out=$(plan "$WORK/targets.json" "$cfg_target_gpt" /dev/sda)
assert_field "$out" decision refuse "gpt non-empty"
assert_field "$out" reason target-not-empty "gpt non-empty reason"
assert_field "$out" targetState non-empty "gpt non-empty state"
out=$(plan "$WORK/targets.json" "$cfg_target_gpt_allow" /dev/sda)
assert_field "$out" decision install "overwrite allow unattended"
assert_field "$out" confirmation null "allow unattended confirmation"
out=$(plan "$WORK/medium-target.json" "$cfg_auto_interactive" /dev/sda)
assert_field "$out" decision install "interactive empty"
assert_field "$out" confirmation required "interactive confirmation"
out=$(plan "$WORK/targets.json" "$cfg_target_gpt_interactive_allow" /dev/sda)
assert_field "$out" decision install "interactive allow"
assert_field "$out" confirmation required "interactive allow confirmation"

# Probe-only GPT signatures classify as non-empty even without partitions.
out=$(plan "$WORK/targets.json" "$cfg_target_gpt_allow" /dev/sda "$WORK/probe-signed-gpt.json")
assert_field "$out" targetState non-empty "gpt signatures"
assert_field "$out" decision install "gpt allow install"

# Installed/partial/other image markers.
out=$(plan "$WORK/lsblk-installed.json" "$cfg_installed" /dev/sda "$WORK/probe-installed.json")
assert_field "$out" decision already-installed "installed same"
assert_field "$out" reason installed-same "installed same reason"
assert_field "$out" targetState installed-same "installed same state"
out=$(plan "$WORK/lsblk-installed.json" "$cfg_partial" /dev/sda "$WORK/probe-partial.json")
assert_field "$out" decision install "partial same"
assert_field "$out" targetState partial-same "partial same state"
out=$(plan "$WORK/lsblk-installed.json" "$cfg_installed" /dev/sda "$WORK/probe-other.json")
assert_field "$out" decision refuse "other image non-empty"
assert_field "$out" reason target-not-empty "other image reason"
assert_field "$out" targetState non-empty "other image state"

# Enrollment seed token validation (pure --validate-seed mode).
seed_pin="ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c"
other_pin="8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
seed_now=1700000000

mk_seed() {
  local out="$1"
  local schema="$2"
  local kind="$3"
  local pin="$4"
  local issued="$5"
  local expires="$6"
  local extra="${7:-}"
  jq -n \
    --argjson schema "$schema" \
    --arg kind "$kind" \
    --arg pin "$pin" \
    --arg issued "$issued" \
    --arg expires "$expires" \
    --argjson extra "$extra" \
    '{
      schema_version: $schema,
      token_id: "0123456789abcdef0123456789abcdef",
      kind: $kind,
      tenant: "acme",
      trust_domain: "default",
      coordinator_node_id: $pin,
      issued_by: "user:operator",
      issued_at: $issued,
      expires_at: $expires,
      max_uses: 2,
      nonce: ("11" * 32),
      signature: ("22" * 64)
    } + $extra' > "$out"
}

seed_valid="$WORK/seed-valid.json"
mk_seed "$seed_valid" 1 "batch" "$seed_pin" "2023-11-14T21:13:20Z" "2023-11-14T23:13:20Z" '{}'
seed_out=$("$NOD_INSTALL" --validate-seed "$seed_valid" --enrollment-pin "$seed_pin" --now "$seed_now")
[ "$seed_out" = "seed-valid" ] || { echo "FAIL seed valid: $seed_out" >&2; exit 1; }

check_seed_invalid() {
  local label="$1"
  local file="$2"
  local pin="$3"
  set +e
  local output
  output=$("$NOD_INSTALL" --validate-seed "$file" --enrollment-pin "$pin" --now "$seed_now" 2>&1)
  local rc=$?
  set -e
  if [ "$rc" -eq 0 ] || [ "$output" != "seed-invalid" ]; then
    echo "FAIL seed invalid (${label}): rc=${rc} output=${output}" >&2
    exit 1
  fi
}

mk_seed "$WORK/seed-schema2.json" 2 "batch" "$seed_pin" "2023-11-14T21:13:20Z" "2023-11-14T23:13:20Z" '{}'
check_seed_invalid "schema" "$WORK/seed-schema2.json" "$seed_pin"
mk_seed "$WORK/seed-single.json" 1 "single_device" "$seed_pin" "2023-11-14T21:13:20Z" "2023-11-14T23:13:20Z" '{}'
check_seed_invalid "single-device" "$WORK/seed-single.json" "$seed_pin"
mk_seed "$WORK/seed-pin.json" 1 "batch" "$other_pin" "2023-11-14T21:13:20Z" "2023-11-14T23:13:20Z" '{}'
check_seed_invalid "pin" "$WORK/seed-pin.json" "$seed_pin"
mk_seed "$WORK/seed-expired.json" 1 "batch" "$seed_pin" "2023-11-14T20:13:20Z" "2023-11-14T22:13:20Z" '{}'
check_seed_invalid "expired" "$WORK/seed-expired.json" "$seed_pin"
mk_seed "$WORK/seed-uses.json" 1 "batch" "$seed_pin" "2023-11-14T21:13:20Z" "2023-11-14T23:13:20Z" '{"max_uses": 0}'
check_seed_invalid "max-uses" "$WORK/seed-uses.json" "$seed_pin"
mk_seed "$WORK/seed-bound.json" 1 "batch" "$seed_pin" "2023-11-14T21:13:20Z" "2023-11-14T23:13:20Z" '{"host_binding": "bound-host"}'
check_seed_invalid "host-binding" "$WORK/seed-bound.json" "$seed_pin"
printf '{"token_id":"legacy","tenant":"acme","trust_domain":"default","coordinator_node_id":"%s","issued_at":"2023-11-14T21:13:20Z","expires_at":"2023-11-14T23:13:20Z","nonce":"%s","signature":"%s"}\n' \
  "$seed_pin" "$(printf '11%.0s' $(seq 1 32))" "$(printf '22%.0s' $(seq 1 64))" > "$WORK/seed-legacy.json"
check_seed_invalid "legacy" "$WORK/seed-legacy.json" "$seed_pin"
printf 'not-json\n' > "$WORK/seed-bad.json"
check_seed_invalid "bad-json" "$WORK/seed-bad.json" "$seed_pin"
check_seed_invalid "missing" "$WORK/seed-missing.json" "$seed_pin"
set +e
output=$("$NOD_INSTALL" --validate-seed "$seed_valid" --now "$seed_now" 2>&1)
rc=$?
set -e
if [ "$rc" -ne 2 ] || ! grep -q -- "--enrollment-pin" <<<"$output"; then
  echo "FAIL seed no-pin: rc=${rc} output=${output}" >&2
  exit 1
fi

echo "device-image-plan: all checks passed"
