#!/bin/sh
set -eu

usage() {
  printf '%s\n' 'Usage: setup-automation HOST enable [--unless-admin-disabled] | HOST disable' >&2
  exit 2
}

# Exit status of `enable --unless-admin-disabled` while an administrator's
# disable is recorded; the session broker reports it as admin_required.
admin_disabled_status=3
# Seconds to wait for a concurrent automation change.
automation_lock_wait=60
flock_path=/usr/bin/flock

fail() {
  printf '%s\n' "$1" >&2
  exit 1
}

test_marker=${BOXUP_AUTOMATION_TEST_ONLY:-}
case "$test_marker" in
  '')
    if [ "${BOXUP_AUTOMATION_SYSTEMCTL+x}${BOXUP_AUTOMATION_BOXUP_ROOT+x}${BOXUP_AUTOMATION_CONFIG_DIR+x}${BOXUP_AUTOMATION_STATE_ROOT+x}" ]; then
      fail 'Test path overrides require BOXUP_AUTOMATION_TEST_ONLY=1.'
    fi
    systemctl_path=/usr/bin/systemctl
    boxup_root_path=/usr/lib/boxup/boxup-root
    config_dir=/etc/boxup
    state_root=/var/lib/boxup
    required_owner=0
    [ "$(id -u)" -eq 0 ] || fail 'Run this helper as root, directly or explicitly through pkexec.'
    ;;
  1)
    script_path=$(realpath -e -- "$0") || fail 'Could not resolve the test helper path.'
    [ "$script_path" != /usr/lib/boxup/setup-automation ] || \
      fail 'Test overrides are disabled for the installed helper.'
    if [ -z "${BOXUP_AUTOMATION_SYSTEMCTL:-}" ] || \
       [ -z "${BOXUP_AUTOMATION_BOXUP_ROOT:-}" ] || \
       [ -z "${BOXUP_AUTOMATION_CONFIG_DIR:-}" ] || \
       [ -z "${BOXUP_AUTOMATION_STATE_ROOT:-}" ]; then
      fail 'Test mode requires fixed systemctl, boxup-root, and config paths.'
    fi
    systemctl_path=$(realpath -e -- "$BOXUP_AUTOMATION_SYSTEMCTL") || \
      fail 'Could not resolve the test systemctl path.'
    boxup_root_path=$(realpath -e -- "$BOXUP_AUTOMATION_BOXUP_ROOT") || \
      fail 'Could not resolve the test boxup-root path.'
    config_dir=$(realpath -e -- "$BOXUP_AUTOMATION_CONFIG_DIR") || \
      fail 'Could not resolve the test config directory.'
    state_root=$(realpath -e -- "$BOXUP_AUTOMATION_STATE_ROOT") || \
      fail 'Could not resolve the test state root.'
    if [ "$systemctl_path" = /usr/bin/systemctl ] || \
       [ "$boxup_root_path" = /usr/lib/boxup/boxup-root ] || \
       [ "$config_dir" = /etc/boxup ] || [ "$state_root" = /var/lib/boxup ]; then
      fail 'Test mode may not use installed system paths.'
    fi
    required_owner=$(id -u)
    ;;
  *) fail 'BOXUP_AUTOMATION_TEST_ONLY must be unset or 1.' ;;
esac

[ "$#" -eq 2 ] || [ "$#" -eq 3 ] || usage
profile=$1
action=$2
case "$profile" in
  ''|*[!A-Za-z0-9_-]*|[-_]*|*[-_]) fail 'Invalid profile name.' ;;
esac
case "$action" in
  enable|disable) ;;
  *) usage ;;
esac
# The passwordless session broker enables only with this flag, so the
# administrator's disable is checked under the same lock as every change.
unless_admin_disabled=false
if [ "$#" -eq 3 ]; then
  if [ "$action" != enable ] || [ "$3" != --unless-admin-disabled ]; then
    usage
  fi
  unless_admin_disabled=true
fi

[ -x "$systemctl_path" ] || fail 'Required systemctl executable is unavailable.'
[ -x "$boxup_root_path" ] || fail 'Required boxup-root executable is unavailable.'
[ -x "$flock_path" ] || fail 'Required flock executable is unavailable.'

config="$config_dir/$profile.toml"
state_dir="$state_root/$profile"
validation_marker="$state_dir/requires-live-validation"
success_stamp="$state_dir/last-success.json"
# Records that an administrator disabled automation; the passwordless session
# broker refuses to re-enable it while this file exists.
disabled_marker="$state_dir/automation-disabled"
if [ ! -f "$config" ] || [ -L "$config" ]; then
  fail 'The system profile must be a regular non-symlink file.'
fi
canonical_config=$(realpath -e -- "$config") || fail 'Could not canonicalize the system profile.'
[ "$canonical_config" = "$config" ] || fail 'The system profile path is not canonical.'
[ "$(stat -c %u "$config")" -eq "$required_owner" ] || \
  fail 'The system profile must be root-owned.'
profile_mode=$(stat -c %a "$config")
[ $((0$profile_mode & 0022)) -eq 0 ] || \
  fail 'The system profile must not be group or other writable.'

# Serialize whole runs: otherwise a session enable that already passed its
# marker check could remove a concurrent administrator disable's marker or
# roll its timers back. The lock is a root-only regular file in the
# root-only state directory; the descriptor is checked to be that file, so a
# link is never followed. Descriptor 9 stays open until the helper exits.
automation_lock="$state_dir/automation.lock"
acquire_automation_lock() {
  if [ -L "$state_dir" ] || { [ -e "$state_dir" ] && [ ! -d "$state_dir" ]; }; then
    return 1
  fi
  if [ ! -d "$state_dir" ]; then
    mkdir -m 0700 -- "$state_dir" || return 1
  fi
  if [ -L "$automation_lock" ]; then
    return 1
  fi
  if [ ! -e "$automation_lock" ]; then
    (umask 077 && : >>"$automation_lock") || return 1
  fi
  if [ ! -f "$automation_lock" ] || [ -L "$automation_lock" ]; then
    return 1
  fi
  exec 9<"$automation_lock"
  [ ! -L "$automation_lock" ] || return 1
  lock_identity=$(stat -c '%d:%i' -- "$automation_lock") || return 1
  [ "$(stat -L -c '%d:%i' -- "/proc/$$/fd/9")" = "$lock_identity" ] || return 1
  [ "$(stat -c %u -- "$automation_lock")" -eq "$required_owner" ] || return 1
  lock_mode=$(stat -c %a -- "$automation_lock") || return 1
  [ $((0$lock_mode & 0077)) -eq 0 ] || return 1
  "$flock_path" -x -w "$automation_lock_wait" 9
}
acquire_automation_lock || \
  fail 'Could not lock the automation state; another automation change may still be running.'

if [ "$unless_admin_disabled" = true ] && \
   { [ -e "$disabled_marker" ] || [ -L "$disabled_marker" ]; }; then
  printf '%s\n' 'An administrator disabled automation; only an administrator can enable it again.' >&2
  exit "$admin_disabled_status"
fi
if [ "$action" = enable ]; then
  if [ -L "$validation_marker" ] || [ -e "$validation_marker" ]; then
    fail 'Run a successful live snapshot validation before enabling automation.'
  fi
  if [ ! -f "$success_stamp" ] || [ -L "$success_stamp" ]; then
    fail 'Run one successful manual backup before enabling automation.'
  fi
fi

# Replace the marker atomically with a fresh root-only regular file. rename(2)
# never follows a link at the destination; -T refuses to move into a directory.
write_disabled_marker() {
  if [ -L "$state_dir" ] || { [ -e "$state_dir" ] && [ ! -d "$state_dir" ]; }; then
    return 1
  fi
  if [ ! -d "$state_dir" ]; then
    mkdir -m 0700 -- "$state_dir" || return 1
  fi
  marker_temporary=$(mktemp "$state_dir/.automation-disabled.XXXXXX") || return 1
  if ! chmod 0600 -- "$marker_temporary" ||
     ! mv -fT -- "$marker_temporary" "$disabled_marker"; then
    rm -f -- "$marker_temporary"
    return 1
  fi
}

remove_disabled_marker() {
  if [ -L "$disabled_marker" ] || [ -e "$disabled_marker" ]; then
    rm -f -- "$disabled_marker"
  fi
}

tab=$(printf '\t')
newline='
'
carriage=$(printf '\r')
schedule=$("$boxup_root_path" --config "$config" print-schedule)
case "$schedule" in
  *"$newline"*|*"$carriage"*) fail 'Unsupported schedule output from boxup-root.' ;;
  due)
    backup_timer="boxup-backup-desktop@$profile.timer"
    other_backup_timer="boxup-backup-server@$profile.timer"
    ;;
  calendar"$tab"*)
    calendar=${schedule#calendar"$tab"}
    case "$calendar" in
      ''|*"$tab"*) fail 'Unsupported schedule output from boxup-root.' ;;
    esac
    backup_timer="boxup-backup-server@$profile.timer"
    other_backup_timer="boxup-backup-desktop@$profile.timer"
    ;;
  *) fail 'Unsupported schedule output from boxup-root.' ;;
esac
desktop_timer="boxup-backup-desktop@$profile.timer"
server_timer="boxup-backup-server@$profile.timer"
index_timer="boxup-index@$profile.timer"

is_enabled() {
  status=0
  "$systemctl_path" is-enabled --quiet "$1" || status=$?
  case "$status" in
    0) printf '%s' true ;;
    1) printf '%s' false ;;
    *) return 2 ;;
  esac
}

is_active() {
  status=0
  "$systemctl_path" is-active --quiet "$1" || status=$?
  case "$status" in
    0) printf '%s' true ;;
    3) printf '%s' false ;;
    *) return 2 ;;
  esac
}

set_unit_state() {
  unit=$1
  enabled=$2
  active=$3
  result=0
  if [ "$enabled" = true ]; then
    "$systemctl_path" enable "$unit" >/dev/null || result=1
  else
    "$systemctl_path" disable "$unit" >/dev/null || result=1
  fi
  if [ "$active" = true ]; then
    "$systemctl_path" start "$unit" >/dev/null || result=1
  else
    "$systemctl_path" stop "$unit" >/dev/null || result=1
  fi
  return "$result"
}

desktop_before=$(is_enabled "$desktop_timer")
server_before=$(is_enabled "$server_timer")
index_before=$(is_enabled "$index_timer")
desktop_active_before=$(is_active "$desktop_timer")
server_active_before=$(is_active "$server_timer")
index_active_before=$(is_active "$index_timer")

rollback() {
  set +e
  rollback_result=0
  set_unit_state "$desktop_timer" "$desktop_before" "$desktop_active_before" || rollback_result=1
  set_unit_state "$server_timer" "$server_before" "$server_active_before" || rollback_result=1
  set_unit_state "$index_timer" "$index_before" "$index_active_before" || rollback_result=1
  [ "$(is_enabled "$desktop_timer")" = "$desktop_before" ] || rollback_result=1
  [ "$(is_enabled "$server_timer")" = "$server_before" ] || rollback_result=1
  [ "$(is_enabled "$index_timer")" = "$index_before" ] || rollback_result=1
  [ "$(is_active "$desktop_timer")" = "$desktop_active_before" ] || rollback_result=1
  [ "$(is_active "$server_timer")" = "$server_active_before" ] || rollback_result=1
  [ "$(is_active "$index_timer")" = "$index_active_before" ] || rollback_result=1
  set -e
  return "$rollback_result"
}

case "$action" in
  enable)
    "$systemctl_path" daemon-reload >/dev/null || fail 'Could not reload systemd.'
    if ! "$systemctl_path" disable --now "$other_backup_timer" >/dev/null ||
       ! "$systemctl_path" enable --now "$backup_timer" >/dev/null ||
       ! "$systemctl_path" enable --now "$index_timer" >/dev/null; then
      rollback || fail 'Could not enable Boxup automation and rollback was incomplete.'
      fail 'Could not enable Boxup automation; previous timer state was restored.'
    fi
    ;;
  disable)
    # Record the decision first, so a session cannot re-enable automation
    # while the timers are being stopped.
    write_disabled_marker || fail 'Could not record that automation was disabled.'
    if ! "$systemctl_path" disable --now "$desktop_timer" >/dev/null ||
       ! "$systemctl_path" disable --now "$server_timer" >/dev/null ||
       ! "$systemctl_path" disable --now "$index_timer" >/dev/null; then
      rollback || fail 'Could not disable Boxup automation and rollback was incomplete.'
      fail 'Could not disable Boxup automation; previous timer state was restored.'
    fi
    ;;
esac

desktop_enabled=$(is_enabled "$desktop_timer")
server_enabled=$(is_enabled "$server_timer")
index_enabled=$(is_enabled "$index_timer")
desktop_active=$(is_active "$desktop_timer")
server_active=$(is_active "$server_timer")
index_active=$(is_active "$index_timer")
printf 'host=%s\taction=%s\tbackup_unit=%s\tdesktop_enabled=%s\tserver_enabled=%s\tindex_enabled=%s\n' \
  "$profile" "$action" "$backup_timer" "$desktop_enabled" "$server_enabled" "$index_enabled"

if [ "$action" = enable ]; then
  if [ "$backup_timer" = "$desktop_timer" ]; then
    expected_desktop=true
    expected_server=false
  else
    expected_desktop=false
    expected_server=true
  fi
else
  expected_desktop=false
  expected_server=false
fi
if [ "$action" = enable ]; then
  expected_index=true
  expected_desktop_active=$expected_desktop
  expected_server_active=$expected_server
  expected_index_active=true
else
  expected_index=false
  expected_desktop_active=false
  expected_server_active=false
  expected_index_active=false
fi
if [ "$desktop_enabled" != "$expected_desktop" ] || \
   [ "$server_enabled" != "$expected_server" ] || \
   [ "$index_enabled" != "$expected_index" ] || \
   [ "$desktop_active" != "$expected_desktop_active" ] || \
   [ "$server_active" != "$expected_server_active" ] || \
   [ "$index_active" != "$expected_index_active" ]; then
    rollback || fail 'Automation verification failed and rollback was incomplete.'
    fail 'Automation verification failed; previous timer state was restored.'
fi

# Only a verified enable lifts an administrator's disable; a failed one keeps it.
if [ "$action" = enable ]; then
  remove_disabled_marker || \
    fail 'Automation was enabled, but the disabled marker could not be removed.'
fi
