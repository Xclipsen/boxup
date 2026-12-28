# Remote And Quickshell

Boxup remains the only backup and restore engine. The companion Omarchy plugin
is a presentation layer over versioned interfaces:

- `boxup ui status|snapshots|browse|search|versions|items` for local, cache-only
  reads without privileges;
- `/usr/lib/boxup/boxup-session`, the passwordless session broker confined to
  the desktop user's own home;
- `/usr/lib/boxup/boxup-remote`, the administrator broker for everything else
  and for SSH hosts.

The brokers accept one bounded JSON request on stdin and emit one protocol-v1
JSON response on stdout. They never accept a command string, repository URI,
credential path, arbitrary destination, unit name or profile path from QML.
Repository credentials remain on the managed host. Requests, responses, scopes
and error codes are specified in [UI Protocol](PROTOCOL.md).

## Local Host

Install a normal Boxup browse descriptor for the desktop user with
`setup-profile`; it also writes the desktop-user rule the session broker
requires. Read-only panel operations then use `boxup ui` and never contact Borg.
They never open the root-only repository lock either, so no desktop process
can stall backups or restores; `boxup ui status` reports `operation_active`
from the readable activity file instead (see [UI Protocol](PROTOCOL.md)).
Backup and index refresh triggers are queued as durable systemd units, so
closing or reloading Quickshell does not cancel them.

### Choosing A Broker

1. Send every privileged request to the session broker first:

   ```text
   pkexec /usr/lib/boxup/boxup-session --config /etc/boxup/HOST.toml
   ```

   Polkit allows it without a password for the active local session. It serves
   only the profile's desktop user and binds every request to that user's home.
2. When the response is `admin_required`, tell the user that the request needs
   administrator authentication and offer to repeat the identical request
   through the administrator broker:

   ```text
   pkexec /usr/lib/boxup/boxup-remote --config /etc/boxup/HOST.toml --restore-home HOME
   ```

   `HOME` is the canonical home of the desktop user; under pkexec the broker
   refuses any other directory with `invalid_request`. Do not escalate
   silently, and do not retry other error codes through the administrator
   broker.
3. When `pkexec` exits with 126 or 127 without a response, authentication was
   dismissed or not authorized, for example from an inactive session.

Restores inside the user's own home therefore never ask for a password. System
paths, other users' files, remapping another installation's home with
`from_home`, disabling automation, and enabling it again after an administrator
disabled it still require administrator authentication. The session broker
serves one repository request (restore, plan, preview, undo, redo, discard)
per user at a time; an overlapping one is answered with `busy`. Cached reads
may run concurrently. If the session broker
answers `admin_required` already for `hello`, the user is not the profile's
desktop user; use only the administrator broker for that host.

### Capability Gating

Call `hello` once per host and broker and keep its `scope`, `home` and
`capabilities`. Show an action only when its protocol action is listed:

| Feature | Required capabilities |
|---|---|
| Copy restore | `restore_copy` |
| In-place restore | `restore_plan`, `restore_replace` |
| Restore history with undo | `restores`, `restore_undo`, `restore_redo`, `restore_discard` |
| Item view | `items`, `item_plan`, `item_restore` |
| Search and version history | `search`, `versions` |
| File preview | `preview` |
| Pause background work | `pause_set` |

A broker from an older Boxup version omits newer actions; treat
`unsupported_action` like a missing capability. Use `can_undo`, `can_redo` and
`can_discard` of each restore summary to enable history buttons.

### Restore Flows

- **Copy**: `restore_copy` publishes a new directory
  `$HOME/Restored/Boxup/HOST/restore-TIMESTAMP-REQUEST/`. Copies remove
  inherited ACLs, set the home owner, retain useful executable bits and
  guarantee owner access. This is intentionally different from a
  metadata-faithful disaster-recovery restore. The containers
  `Restored/Boxup/HOST` also belong to that user with mode 0700; preparing another
  restore does not rewrite permissions on earlier results.
- **In place**: call `restore_plan`, show every entry with its `create`,
  `replace` or `unchanged` action and both types, require the user to type
  `replace`, then send `restore_replace` with that confirmation. Show the
  returned restore ID, the kept location and an undo button. Changing the
  selection clears the confirmation.
- **Items**: list `items` for a snapshot (cache data, mark it as such), call
  `item_plan` for the chosen item, show its notes, missing paths, running
  applications and plan, then send `item_restore` with `replace`. On
  `apps_running`, ask the user to close the listed applications.

In the session scope, in-place restores accept only files the user owns in the
archive; foreign groups become the user's group, and setuid/setgid bits and file
capabilities are removed. Administrator in-place restores keep the archived
owner, mode and attributes. Previous versions are kept below
`$HOME/Restored/Boxup/HOST/before-ID/` when every target is in the home, and are
never deleted automatically. Permission handling never follows restored symlinks.

### Post-Action Safety Rule

`item_restore` returns suggested follow-up actions. Boxup and its brokers never
run them. The plugin may run one only when all of the following hold:

- the user confirmed this single action explicitly; never batch-confirm;
- it runs as the desktop user, never through a broker, `pkexec` or `sudo`;
- it is started directly from `argv`, without a shell or string concatenation;
- its `type` is `omarchy_plugin_rescan` with `argv[0]` exactly `omarchy-shell`,
  `omarchy_plugin_enable` or `omarchy_theme_set` with `argv[0]` exactly
  `omarchy`, `hyprland_reload` with `argv[0]` exactly `hyprctl`, or
  `run_install_script` with a single absolute path inside the user's home whose
  last component is `install`.

Show `hint` actions and anything that fails these checks as text only.

## Restricted Root SSH Host

Use a dedicated Ed25519 management key, separate from normal login and Borg
routine/maintenance keys. Verify the VPS host-key fingerprint independently and
write it to a dedicated `known_hosts` file before connecting. Never use
`StrictHostKeyChecking=accept-new`.

On the VPS, install the reviewed Boxup `.deb`, its original host profile and
credentials first. Do not initialize an existing repository. For an explicitly
chosen root endpoint, place only the public management key in root's
`authorized_keys` with a fixed command:

```text
restrict,command="/usr/lib/boxup/boxup-remote --config /etc/boxup/HOST.toml --restore-home /root" ssh-ed25519 PUBLIC_MANAGEMENT_KEY
```

`restrict` disables PTY, agent/X11/TCP forwarding and user commands. Every SSH
request runs in the administrator scope, bound to `/root`; there is no session
broker over SSH, and the management key is the only authorization, so protect it
like an administrator password. The forced broker can report cached status, list
and search cached snapshots, show versions and items, start the fixed backup or
index unit, change Boxup automation, create a safe copy, preview a file, run
in-place and item restores with undo history, and manage that history. Boxup's
protected profile, credential, state, staging and virtual filesystem paths remain
denied. Follow-up actions of remote item restores refer to the remote host and
are not run by the desktop plugin.

Create `~/.config/boxup-shell/hosts.json` on the Omarchy desktop with mode 0600:

```json
{
  "version": 1,
  "hosts": [
    { "id": "local", "label": "Desktop", "type": "local",
      "system_profile": "/etc/boxup/desktop.toml",
      "restore_home": "/home/alice" },
    { "id": "server", "label": "Server", "type": "ssh",
      "target": "root@example.invalid", "port": 22,
      "identity_file": "/home/alice/.ssh/boxup-server",
      "known_hosts": "/home/alice/.ssh/boxup-server-known-hosts",
      "profile": "vps", "restore_home": "/root", "enabled": true }
  ]
}
```

The client invokes `/usr/bin/ssh` directly with argv, BatchMode, pinned host
keys, a connection timeout and forwarding disabled by the server key. Removing a
host entry removes no remote data, timer, profile, key or archive.

## Full-System-Oriented Profiles

`backup.sources = ["/"]` requires `one_file_system = true`. It is not a disk
image. Add every important separate mount and Btrfs subvolume as an explicit
source, and audit bind mounts because device-boundary filtering is not a mount
allowlist; `boxup audit sources` lists mounts that no source reaches. Do not add
runtime, removable, FUSE, network or cloud mounts automatically. Databases,
containers and VMs require tested dump or quiesce procedures before application
consistency can be claimed.

## Version And Failure Behavior

Clients must reject unknown protocol major versions. SSH exit 255 is a transport,
authentication or host-key failure; broker responses classify stale indexes,
busy operations, invalid confirmation and unsupported protocol separately.
Both local CLI UI failures (including failures before profile loading) and broker
failures use a protocol-v1 error envelope. `cache_busy` means a temporary SQLite
read lock, distinct from a busy repository operation or SSH transport failure.
The client also recognizes lock errors from older Boxup versions without
exposing raw stderr. The panel preserves the last successful status across
reopening and transient errors, labels it as previous status when needed, and
retries every five seconds while open. Refreshes do not accumulate in the queue
or clear errors from a user action. Remote key failures affect only that host.

The bar button remains a neutral launcher; status details appear in the panel.
The panel contacts hosts only when opened or when the user starts an action.
Backup and index services continue after it closes. They wait up to 23 hours for
exclusive access with bounded backoff instead of dropping an index request while
a backup is active. While such a job waits, new restores, plans and previews are
answered with `busy` instead of overtaking it. Successful backup services queue
`boxup-index-due@HOST`; this automatic job skips already indexed backup IDs
using local state. Explicit refresh uses `boxup-index@HOST` and always checks
the repository. Persistent backup progress is updated every 15 seconds and on
phase changes. Complete older cache data remains browsable; its timestamp is
not live remote validation. Due-based backups recheck whether a backup is
needed after that wait.

Directory listings can load additional pages, including directories with more
than 500 entries. Changing hosts ignores late responses from the previous host;
changing the restore selection clears the replacement confirmation. Long lists
scroll inside the panel; restore controls, action errors and results stay visible
below the list. Automatic status polling has no activity footer and does not
disable action buttons. Explicit actions show their current activity.

Broker failures also emit a redacted journal entry under `boxup-session` or
`boxup-remote`, including the request ID, action, error code, failure stage and
an OS error number where available. Use `journalctl -t boxup-session` or
`journalctl -t boxup-remote` on the affected host. Raw backend errors, selected
paths and credentials are never logged by this diagnostic. Restore errors
distinguish destination preparation (`restore_destination`), Borg preflight
(`restore_backend`), live restore (`restore_failed`), user permissions
(`restore_permissions`) and restore history (`restore_history`).
