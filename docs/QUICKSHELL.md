# Remote And Quickshell

Boxup remains the only backup and restore engine. The companion Omarchy plugin
is a presentation layer over two versioned interfaces:

- `boxup ui status|snapshots|browse` for local, cache-only reads;
- `/usr/lib/boxup/boxup-remote` for fixed privileged actions and SSH hosts.

The broker accepts one bounded JSON request on stdin and emits one protocol-v1
JSON response on stdout. It never accepts a command string, repository URI,
credential path, arbitrary destination, unit name or profile path from QML.
Repository credentials remain on the managed host.

## Local Host

Install a normal Boxup browse descriptor for the desktop user. Read-only panel
operations then need no privilege and never contact Borg. Backup and index
refresh triggers, automation changes and restores use the installed broker
through Polkit. Triggered jobs are queued as durable systemd units, so closing
or reloading Quickshell does not cancel them. The
broker binds restore results to the explicitly supplied canonical home; normal
copies are published under:

```text
$HOME/Restored/Boxup/HOST/restore-TIMESTAMP-REQUEST/
```

User copies remove inherited ACLs, set the configured home owner, retain useful
executable bits and guarantee owner access. This is intentionally different from
a metadata-faithful disaster-recovery restore. The three container directories
`Restored/Boxup/HOST` also belong to that user with mode 0700; preparing another
restore does not rewrite permissions on earlier results. Existing root-owned
containers from older builds are corrected on the next restore. Original-file
replacements below the configured restore home also receive that user and
owner read/write access. Replacements elsewhere retain their archived system
metadata. Permission normalization never follows restored symlinks.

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

`restrict` disables PTY, agent/X11/TCP forwarding and user commands. The forced
broker can report cached status, list cached snapshots/direct children, start the
fixed backup or index unit, change Boxup automation, create a safe copy, or replace one
regular file after an explicit `replace` confirmation. Boxup's protected profile,
credential, state, staging and virtual filesystem paths remain denied.

Create `~/.config/boxup-shell/hosts.json` on the Omarchy desktop with mode 0600:

```json
{
  "version": 1,
  "hosts": [
    { "id": "local", "label": "Desktop", "type": "local",
      "system_profile": "/etc/boxup/desktop.toml",
      "restore_home": "/home/alice" },
    { "id": "ionos", "label": "IONOS", "type": "ssh",
      "target": "root@example.invalid", "port": 22,
      "identity_file": "/home/alice/.ssh/boxup-ionos",
      "known_hosts": "/home/alice/.ssh/boxup-ionos-known-hosts",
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
allowlist. Do not add runtime, removable, FUSE, network or cloud mounts
automatically. Databases, containers and VMs require tested dump or quiesce
procedures before application consistency can be claimed.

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
a backup is active. Successful backup services queue `boxup-index-due@HOST`;
this automatic job skips already indexed backup IDs using local state. Explicit
refresh uses `boxup-index@HOST` and always checks the repository. Persistent
backup progress is updated every 15 seconds and on phase changes. Complete
older cache data remains browsable; its timestamp is not live remote validation.
Due-based backups recheck whether a backup is needed after that wait.

Directory listings can load additional pages, including directories with more
than 500 entries. Changing hosts ignores late responses from the previous host;
changing the restore selection clears the replacement confirmation. Long lists
scroll inside the panel; restore controls, action errors and results stay visible
below the list. Automatic status polling has no activity footer and does not
disable action buttons. Explicit actions show their current activity.

Broker failures also emit a redacted journal entry under `boxup-remote`, including
the request ID, action, failure stage and an OS error number where available.
Use `journalctl -t boxup-remote` on the affected host. Raw backend errors,
selected paths and credentials are never logged by this diagnostic. Restore
errors distinguish destination preparation, Borg preflight, live restore, user
permissions and rollback creation.
