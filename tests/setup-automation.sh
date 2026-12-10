#!/bin/sh
set -eu

project_dir=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
helper="$project_dir/scripts/setup-automation.sh"
work_dir=$(mktemp -d "${TMPDIR:-/tmp}/boxup-automation.XXXXXX")
trap 'rm -rf "$work_dir"' EXIT HUP INT TERM
config_dir="$work_dir/config"
state_dir="$work_dir/state"
active_dir="$work_dir/active"
boxup_state="$work_dir/boxup-state"
mkdir "$config_dir" "$state_dir" "$active_dir" "$boxup_state"
systemctl_log="$work_dir/systemctl.log"
root_log="$work_dir/boxup-root.log"
schedule_file="$work_dir/schedule"
fake_systemctl="$work_dir/systemctl"
fake_boxup_root="$work_dir/boxup-root"

cat >"$fake_systemctl" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' "$*" >>"$BOXUP_TEST_SYSTEMCTL_LOG"
if [ -n "${BOXUP_TEST_FAIL_ONCE:-}" ] && [ "$*" = "$BOXUP_TEST_FAIL_ONCE" ] &&
   [ ! -e "$BOXUP_TEST_FAIL_MARKER" ]; then
  : >"$BOXUP_TEST_FAIL_MARKER"
  exit 1
fi
# Start a concurrent administrator disable in the middle of this run.
if [ -n "${BOXUP_TEST_CONCURRENT_ON:-}" ] && [ "$*" = "$BOXUP_TEST_CONCURRENT_ON" ]; then
  env -u BOXUP_TEST_CONCURRENT_ON sh "$BOXUP_TEST_HELPER" "$BOXUP_TEST_PROFILE" disable \
    </dev/null >"$BOXUP_TEST_CONCURRENT_OUTPUT" 2>&1 &
  printf '%s\n' "$!" >"$BOXUP_TEST_CONCURRENT_PID"
  sleep 1
fi
case "${1:-}" in
  daemon-reload)
    [ "$#" -eq 1 ]
    ;;
  disable)
    if [ "${2:-}" = --now ]; then
      [ "$#" -eq 3 ]
      rm -f "$BOXUP_TEST_STATE/$3" "$BOXUP_TEST_ACTIVE/$3"
    else
      [ "$#" -eq 2 ]
      rm -f "$BOXUP_TEST_STATE/$2"
    fi
    ;;
  enable)
    if [ "${2:-}" = --now ]; then
      [ "$#" -eq 3 ]
      : >"$BOXUP_TEST_STATE/$3"
      : >"$BOXUP_TEST_ACTIVE/$3"
    else
      [ "$#" -eq 2 ]
      : >"$BOXUP_TEST_STATE/$2"
    fi
    ;;
  is-enabled)
    [ "$#" -eq 3 ] && [ "$2" = --quiet ]
    if [ -f "$BOXUP_TEST_STATE/$3" ]; then exit 0; else exit 1; fi
    ;;
  is-active)
    [ "$#" -eq 3 ] && [ "$2" = --quiet ]
    if [ -f "$BOXUP_TEST_ACTIVE/$3" ]; then exit 0; else exit 3; fi
    ;;
  start)
    [ "$#" -eq 2 ]
    : >"$BOXUP_TEST_ACTIVE/$2"
    ;;
  stop)
    [ "$#" -eq 2 ]
    rm -f "$BOXUP_TEST_ACTIVE/$2"
    ;;
  *) exit 64 ;;
esac
EOF
cat >"$fake_boxup_root" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' "$*" >>"$BOXUP_TEST_ROOT_LOG"
[ "$#" -eq 3 ]
[ "$1" = --config ]
[ "$2" = "$BOXUP_TEST_CONFIG" ]
[ "$3" = print-schedule ]
IFS= read -r schedule <"$BOXUP_TEST_SCHEDULE"
printf '%s\n' "$schedule"
EOF
chmod 0755 "$fake_systemctl" "$fake_boxup_root"

profile=safe-host
config="$config_dir/$profile.toml"
: >"$config"
chmod 0600 "$config"
export BOXUP_AUTOMATION_TEST_ONLY=1
export BOXUP_AUTOMATION_SYSTEMCTL="$fake_systemctl"
export BOXUP_AUTOMATION_BOXUP_ROOT="$fake_boxup_root"
export BOXUP_AUTOMATION_CONFIG_DIR="$config_dir"
export BOXUP_AUTOMATION_STATE_ROOT="$boxup_state"
export BOXUP_TEST_SYSTEMCTL_LOG="$systemctl_log"
export BOXUP_TEST_ROOT_LOG="$root_log"
export BOXUP_TEST_STATE="$state_dir"
export BOXUP_TEST_ACTIVE="$active_dir"
export BOXUP_TEST_SCHEDULE="$schedule_file"
export BOXUP_TEST_CONFIG="$config"
export BOXUP_TEST_FAIL_MARKER="$work_dir/fail-marker"
export BOXUP_TEST_HELPER="$helper"
export BOXUP_TEST_PROFILE=safe-host
export BOXUP_TEST_CONCURRENT_OUTPUT="$work_dir/concurrent.out"
export BOXUP_TEST_CONCURRENT_PID="$work_dir/concurrent.pid"

run_helper() {
  sh "$helper" "$@"
}

assert_output() {
  [ "$1" = "$2" ] || {
    printf 'Unexpected helper output:\n%s\n' "$1" >&2
    exit 1
  }
}

assert_log() {
  expected="$work_dir/expected.log"
  shift
  : >"$expected"
  for line in "$@"; do
    printf '%s\n' "$line" >>"$expected"
  done
  cmp -s "$expected" "$systemctl_log" || {
    printf '%s\n' 'Unexpected systemctl invocation sequence.' >&2
    exit 1
  }
}

desktop="boxup-backup-desktop@$profile.timer"
server="boxup-backup-server@$profile.timer"
index="boxup-index@$profile.timer"
mkdir -p "$boxup_state/$profile"
: >"$boxup_state/$profile/last-success.json"
disabled_marker="$boxup_state/$profile/automation-disabled"

assert_disabled_marker() {
  if [ ! -f "$disabled_marker" ] || [ -L "$disabled_marker" ] || \
     [ "$(stat -c %a "$disabled_marker")" != 600 ] || \
     [ "$(stat -c %u "$disabled_marker")" -ne "$(id -u)" ]; then
    printf '%s\n' "$1" >&2
    exit 1
  fi
}

assert_no_disabled_marker() {
  if [ -e "$disabled_marker" ] || [ -L "$disabled_marker" ]; then
    printf '%s\n' "$1" >&2
    exit 1
  fi
}

printf '%s\n' due >"$schedule_file"
: >"$state_dir/$server"
: >"$active_dir/$server"
: >"$systemctl_log"
: >"$root_log"
output=$(run_helper "$profile" enable)
assert_output "$output" \
  "host=$profile	action=enable	backup_unit=$desktop	desktop_enabled=true	server_enabled=false	index_enabled=true"
assert_log ignored \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index" \
  'daemon-reload' \
  "disable --now $server" \
  "enable --now $desktop" \
  "enable --now $index" \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index"
[ "$(wc -l <"$root_log")" -eq 1 ]

rm -f "$state_dir"/* "$active_dir"/*
: >"$state_dir/$desktop"
: >"$active_dir/$desktop"
printf 'calendar\t*-*-* 04:00:00 UTC\n' >"$schedule_file"
: >"$systemctl_log"
output=$(run_helper "$profile" enable)
assert_output "$output" \
  "host=$profile	action=enable	backup_unit=$server	desktop_enabled=false	server_enabled=true	index_enabled=true"
assert_log ignored \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index" \
  'daemon-reload' \
  "disable --now $desktop" \
  "enable --now $server" \
  "enable --now $index" \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index"

: >"$state_dir/$desktop"
: >"$state_dir/$server"
: >"$state_dir/$index"
: >"$active_dir/$desktop"
: >"$active_dir/$server"
: >"$active_dir/$index"
printf '%s\n' due >"$schedule_file"
: >"$systemctl_log"
assert_no_disabled_marker 'Enabling automation left a disabled marker.'
output=$(run_helper "$profile" disable)
assert_disabled_marker 'Disabling automation did not record a root-only marker.'
assert_output "$output" \
  "host=$profile	action=disable	backup_unit=$desktop	desktop_enabled=false	server_enabled=false	index_enabled=false"
assert_log ignored \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index" \
  "disable --now $desktop" \
  "disable --now $server" \
  "disable --now $index" \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index"

: >"$systemctl_log"
printf '%s\n' unexpected >"$schedule_file"
if run_helper "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'Malformed schedule output was accepted.' >&2
  exit 1
fi
[ ! -s "$systemctl_log" ]

mkdir -p "$boxup_state/$profile"
: >"$boxup_state/$profile/requires-live-validation"
if run_helper "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'Automation was enabled before live validation.' >&2
  exit 1
fi
rm -f "$boxup_state/$profile/requires-live-validation"

ln -s missing "$boxup_state/$profile/requires-live-validation"
if run_helper "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'Automation accepted a dangling validation-marker symlink.' >&2
  exit 1
fi
rm -f "$boxup_state/$profile/requires-live-validation"

rm -f "$boxup_state/$profile/last-success.json"
if run_helper "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'Automation was enabled before a successful manual backup.' >&2
  exit 1
fi
: >"$boxup_state/$profile/last-success.json"

printf '%s\n' due >"$schedule_file"
rm -f "$state_dir"/* "$active_dir"/* "$BOXUP_TEST_FAIL_MARKER"
: >"$state_dir/$server"
: >"$active_dir/$server"
export BOXUP_TEST_FAIL_ONCE="enable --now $index"
if run_helper "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'Injected enable failure was not reported.' >&2
  exit 1
fi
unset BOXUP_TEST_FAIL_ONCE
[ ! -e "$state_dir/$desktop" ]
[ -e "$state_dir/$server" ]
[ ! -e "$state_dir/$index" ]
[ ! -e "$active_dir/$desktop" ]
[ -e "$active_dir/$server" ]
[ ! -e "$active_dir/$index" ]
# Refused and failed enables keep the administrator's disable recorded.
assert_disabled_marker 'A failed enable removed the disabled marker.'

# Only a verified enable removes it.
rm -f "$state_dir"/* "$active_dir"/* "$BOXUP_TEST_FAIL_MARKER"
run_helper "$profile" enable >/dev/null
assert_no_disabled_marker 'A successful enable kept the disabled marker.'

# Disabling replaces a planted link instead of writing through it.
ln -s "$work_dir/marker-target" "$disabled_marker"
run_helper "$profile" disable >/dev/null
assert_disabled_marker 'Disabling did not replace a symlinked marker.'
if [ -e "$work_dir/marker-target" ] || [ -L "$work_dir/marker-target" ]; then
  printf '%s\n' 'Disabling wrote through a symlinked marker.' >&2
  exit 1
fi

# A marker that cannot be replaced stops the disable before any timer changes.
rm -f "$disabled_marker"
mkdir "$disabled_marker"
: >"$systemctl_log"
if run_helper "$profile" disable >/dev/null 2>&1; then
  printf '%s\n' 'Disabling succeeded without recording its marker.' >&2
  exit 1
fi
if grep -Eq '^(disable|enable|stop|start)' "$systemctl_log"; then
  printf '%s\n' 'Timers changed although the marker could not be recorded.' >&2
  exit 1
fi
rmdir "$disabled_marker"
for leftover in "$boxup_state/$profile"/.automation-disabled.*; do
  if [ -e "$leftover" ] || [ -L "$leftover" ]; then
    printf '%s\n' 'A temporary marker file was left behind.' >&2
    exit 1
  fi
done

# Every run holds a private, root-only lock file in the state directory.
automation_lock="$boxup_state/$profile/automation.lock"
if [ ! -f "$automation_lock" ] || [ -L "$automation_lock" ] || \
   [ "$(stat -c %a "$automation_lock")" != 600 ] || \
   [ "$(stat -c %u "$automation_lock")" -ne "$(id -u)" ]; then
  printf '%s\n' 'The automation lock is not a private regular file.' >&2
  exit 1
fi

# The session broker's mode refuses with status 3 while an administrator's
# disable is recorded, before any timer is queried; a link fails closed.
printf '%s\n' due >"$schedule_file"
rm -f "$state_dir"/* "$active_dir"/*
for planted in file link; do
  rm -f "$disabled_marker"
  if [ "$planted" = file ]; then
    : >"$disabled_marker"
  else
    ln -s "$work_dir/missing-marker" "$disabled_marker"
  fi
  : >"$systemctl_log"
  status=0
  run_helper "$profile" enable --unless-admin-disabled >/dev/null 2>&1 || status=$?
  if [ "$status" -ne 3 ]; then
    printf 'A session enable after an administrator disable exited with %s.\n' "$status" >&2
    exit 1
  fi
  if [ -s "$systemctl_log" ]; then
    printf '%s\n' 'A refused session enable queried or changed timers.' >&2
    exit 1
  fi
  if [ ! -e "$disabled_marker" ] && [ ! -L "$disabled_marker" ]; then
    printf '%s\n' 'A refused session enable removed the disabled marker.' >&2
    exit 1
  fi
done
rm -f "$disabled_marker"

# Without the marker the session mode enables like the administrator.
output=$(run_helper "$profile" enable --unless-admin-disabled)
assert_output "$output" \
  "host=$profile	action=enable	backup_unit=$desktop	desktop_enabled=true	server_enabled=false	index_enabled=true"
assert_no_disabled_marker 'The session enable created a disabled marker.'

for arguments in 'disable --unless-admin-disabled' 'enable --force' \
  'enable --unless-admin-disabled extra'; do
  status=0
  # Word splitting is intended: each entry is a fixed argument list.
  # shellcheck disable=SC2086
  run_helper "$profile" $arguments >/dev/null 2>&1 || status=$?
  if [ "$status" -ne 2 ]; then
    printf 'Invalid helper arguments were accepted: %s\n' "$arguments" >&2
    exit 1
  fi
done

# The marker is checked under the lock: a disable that holds the lock while
# a session enable waits for it wins, and the waiting run changes nothing.
exec 8<"$automation_lock"
/usr/bin/flock -x 8
: >"$systemctl_log"
# Run the helper directly: dash keeps a saved copy of descriptor 8 in a
# backgrounded function call, which would keep the lock held.
sh "$helper" "$profile" enable --unless-admin-disabled \
  </dev/null >"$work_dir/waiting.out" 2>&1 8<&- &
waiting=$!
sleep 1
if [ -s "$systemctl_log" ]; then
  printf '%s\n' 'A helper ran while another run held the automation lock.' >&2
  exit 1
fi
: >"$disabled_marker"
exec 8<&-
status=0
wait "$waiting" || status=$?
if [ "$status" -ne 3 ] || [ -s "$systemctl_log" ]; then
  printf '%s\n' 'A waiting session enable ignored a disable recorded meanwhile.' >&2
  printf 'status %s: %s\n' "$status" "$(cat "$work_dir/waiting.out")" >&2
  exit 1
fi
rm -f "$disabled_marker"

# An administrator disable that starts during an enable waits for it, so the
# enable can neither remove its marker nor roll its timers back.
rm -f "$state_dir"/* "$active_dir"/* "$BOXUP_TEST_CONCURRENT_PID"
: >"$state_dir/$server"
: >"$active_dir/$server"
: >"$systemctl_log"
env BOXUP_TEST_CONCURRENT_ON="enable --now $index" sh "$helper" "$profile" enable >/dev/null
[ -s "$BOXUP_TEST_CONCURRENT_PID" ] || {
  printf '%s\n' 'The concurrent disable was not started.' >&2
  exit 1
}
concurrent=$(cat "$BOXUP_TEST_CONCURRENT_PID")
tries=0
# The fake systemctl exits before the disable it started, so the disable is
# reparented. A container's PID 1 (`tail -f /dev/null` in CI) never reaps it,
# and kill -0 still finds the zombie: a zombie counts as finished.
running() {
  kill -0 "$1" 2>/dev/null || return 1
  [ "$(sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | cut -c1)" != Z ]
}
while running "$concurrent"; do
  tries=$((tries + 1))
  if [ "$tries" -gt 300 ]; then
    printf '%s\n' 'The concurrent disable did not finish.' >&2
    exit 1
  fi
  sleep 0.1
done
assert_output "$(cat "$BOXUP_TEST_CONCURRENT_OUTPUT")" \
  "host=$profile	action=disable	backup_unit=$desktop	desktop_enabled=false	server_enabled=false	index_enabled=false"
assert_disabled_marker 'A concurrent enable removed the disabled marker.'
assert_log ignored \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index" \
  'daemon-reload' \
  "disable --now $server" \
  "enable --now $desktop" \
  "enable --now $index" \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index" \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index" \
  "disable --now $desktop" \
  "disable --now $server" \
  "disable --now $index" \
  "is-enabled --quiet $desktop" \
  "is-enabled --quiet $server" \
  "is-enabled --quiet $index" \
  "is-active --quiet $desktop" \
  "is-active --quiet $server" \
  "is-active --quiet $index"
rm -f "$disabled_marker"

# A lock that is a link, or that others could open, stops the run before
# anything changes.
for planted in link shared; do
  rm -f "$automation_lock"
  if [ "$planted" = link ]; then
    ln -s "$work_dir/lock-target" "$automation_lock"
  else
    : >"$automation_lock"
    chmod 0644 "$automation_lock"
  fi
  : >"$systemctl_log"
  if run_helper "$profile" disable >/dev/null 2>&1; then
    printf 'The helper accepted a %s automation lock.\n' "$planted" >&2
    exit 1
  fi
  if [ -s "$systemctl_log" ] || [ -e "$work_dir/lock-target" ] || \
     [ -e "$disabled_marker" ] || [ -L "$disabled_marker" ]; then
    printf 'A %s automation lock did not stop the helper.\n' "$planted" >&2
    exit 1
  fi
done
rm -f "$automation_lock"

printf '%s\n' due >"$schedule_file"
chmod 0620 "$config"
if run_helper "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'Writable profile was accepted.' >&2
  exit 1
fi
chmod 0600 "$config"

if run_helper '../unsafe' enable >/dev/null 2>&1; then
  printf '%s\n' 'Unsafe profile name was accepted.' >&2
  exit 1
fi

ln -s "$config" "$config_dir/symlink.toml"
if run_helper symlink enable >/dev/null 2>&1; then
  printf '%s\n' 'Symlinked profile was accepted.' >&2
  exit 1
fi

if env -u BOXUP_AUTOMATION_TEST_ONLY \
  BOXUP_AUTOMATION_SYSTEMCTL="$fake_systemctl" \
  sh "$helper" "$profile" enable >/dev/null 2>&1; then
  printf '%s\n' 'A test override was accepted without the test marker.' >&2
  exit 1
fi

if grep -Eq 'boxup-(maintenance|check)@' "$systemctl_log"; then
  printf '%s\n' 'The helper invoked a maintenance or check unit.' >&2
  exit 1
fi
printf '%s\n' 'setup-automation tests passed'
