# Boxup UI Protocol v1

Desktop and remote clients talk to Boxup through one versioned JSON protocol.
Boxup remains the only backup and restore engine; clients never receive
repository URIs, credential paths or Borg output, and never choose commands,
destinations, unit names or profiles.

## Endpoints

| Endpoint | Privilege | Scope |
|---|---|---|
| `boxup ui status\|snapshots\|browse\|search\|versions\|items` | caller, cache only | read-only |
| `pkexec /usr/lib/boxup/boxup-session --config /etc/boxup/HOST.toml` | Polkit `org.boxup.session-broker`, no authentication for the active local session | `session` |
| `pkexec /usr/lib/boxup/boxup-remote --config /etc/boxup/HOST.toml --restore-home HOME` | Polkit `org.boxup.run-ui-broker`, `auth_admin` | `admin` |
| SSH forced command `boxup-remote --config /etc/boxup/HOST.toml --restore-home /root` | dedicated SSH key | `admin` |

The local `boxup ui` commands print the same envelope with request ID `local`.
`boxup ui search` and `boxup ui versions` return the same `data` as the broker
actions; `boxup ui browse --compare` and `boxup ui items` use `$HOME` as the bound
home.

A broker reads exactly one request of at most 64 KiB from stdin, writes exactly
one response line to stdout and exits. Both brokers accept only a canonical,
root-owned, non-writable `/etc/boxup/HOST.toml` system profile.

`boxup-session` serves only the profile's desktop user: `PKEXEC_UID` must be a
non-root UID, and the root-owned rule `/etc/sudoers.d/boxup-backup-HOST-UID`
written by `setup-backup-sudo` must exist. The bound home is that user's passwd
home, which must be a real, canonical directory owned by the user and not
writable by group or others. It serves one repository request per user at a
time: while another restore, plan, preview or history change of the same user
runs (a root-only lock `/run/boxup-session/UID.lock`), such a request is
answered with `busy`. Cached reads (`hello`, `status`, `snapshots`, `browse`,
`search`, `versions`, `items`, `restores`) are never blocked by it. `boxup-remote` binds the
`--restore-home` directory as a real, canonical directory that is not writable by
group or others. With pkexec, the client chose that directory, so it must also be
the passwd home of `PKEXEC_UID` under the session rules; any other directory, or
a malformed `PKEXEC_UID`, fails every request (`invalid_request` for another
directory). It then records `PKEXEC_UID` as the requester. An SSH forced command
has no `PKEXEC_UID`, keeps its fixed `--restore-home` and records root.

## Envelope

Request:

```json
{"protocol": 1, "request_id": "r-42", "action": "status"}
```

Further fields depend on the action. Unknown actions, and unknown fields of
actions that take parameters, are rejected. The
`request_id` is 1-128 characters from `A-Z a-z 0-9 - _ .`; keep it under 40
characters, because restore actions embed it in directory names and restore
IDs.

Success:

```json
{"protocol": 1, "request_id": "r-42", "ok": true, "data": {}}
```

Failure:

```json
{"protocol": 1, "request_id": "r-42", "ok": false,
 "error": {"code": "admin_required", "message": "This action needs administrator authentication."}}
```

Input that cannot be parsed is answered with `request_id` `"invalid"`. Messages
are fixed public texts; details are written only as redacted journal entries
under `boxup-remote` or `boxup-session` (request ID, action, code, stage and
errno). Clients must reject responses with an unknown `protocol` major version.

## Scopes

| Action | `admin` | `session` |
|---|---|---|
| `hello`, `status`, `snapshots` | yes | yes |
| `browse`, `search`, `versions` (cache only) | yes | yes |
| `browse` with `compare: true` | compared below the bound restore home | compared below the caller's home |
| `backup_start`, `index_refresh_start` | yes | yes |
| `automation_set` `enabled: true` | yes | yes, unless an administrator disabled automation: `admin_required` |
| `automation_set` `enabled: false` | yes | `admin_required` |
| `pause_set` | yes | yes |
| `restore_copy`, `restore_plan`, `restore_replace` | any permitted path | paths strictly below the caller's home, otherwise `admin_required` |
| `restore_copy` of archived files owned by another UID | yes | `admin_required` |
| `restore_plan`, `restore_replace` with `from_home` | yes | `admin_required` |
| `restores` | all records | the caller's records |
| `restore_undo`, `restore_redo`, `restore_discard` | any record | own records whose targets and kept versions are inside the home, otherwise `admin_required` |
| `items`, `item_plan`, `item_restore` | items of the bound restore home | items of the caller's home; item paths outside it get `admin_required` |
| `preview` | any permitted path | path strictly below the caller's home and archived owner equal to the caller, otherwise `admin_required` |

Session in-place plans and restores, including item plans and restores,
additionally refuse archived entries of other users before extraction with
`admin_required`, map foreign groups to the caller, and remove setuid/setgid
bits and file capabilities. Every restore,
item resolution and preview in either scope is validated against the live
repository and applies the protected-path, limit and special-file rules of
[Restore And Recovery](RESTORE.md). The SQLite index is used only for `status`,
`snapshots`, `browse`, `search`, `versions` and `items`.

A client that receives `admin_required` from the session broker may offer to
repeat the same request through the administrator broker, which asks for
authentication.

## Actions

### `hello`

```json
{"protocol": 1, "request_id": "h1", "action": "hello"}
```

```json
{"boxup_version": "0.3.1", "protocol": 1, "host": "desktop", "scope": "session",
 "home": "/home/alice",
 "capabilities": ["hello", "status", "snapshots", "browse", "backup_start",
   "index_refresh_start", "automation_set", "pause_set", "restore_copy", "restore_plan",
   "restore_replace", "restores", "restore_undo", "restore_redo", "restore_discard",
   "items", "item_plan", "item_restore", "search", "versions", "preview"]}
```

`capabilities` lists the actions this broker accepts in its scope; parameter
restrictions are described by the scope table above. Actions that a broker
version does not implement are never listed; clients must hide them. A session
broker that does not serve the caller answers every request, including `hello`,
with `admin_required`.

### `status`

Cached status without Borg access: `host`, `health` (`healthy`, `running`,
`failed`, `stale`, `unconfigured`), `last_backup`, `due`, `next_due`, `index`
(schema version, refresh time, completeness and database sizes; the repository
location is removed), `index_usable`, `operation_active`,
`estimated_backup_seconds`, `latest_backup_attempt`, `running_jobs`, `jobs`,
`automatic_backups`, `background_indexing` and `paused_until` (the end of the
pause in effect, otherwise `null`; see `pause_set`).

`operation_active` is true while an exclusive operation, such as a backup,
index refresh, maintenance or repository check, holds the repository lock;
`running_jobs` is empty otherwise. The brokers test the root-only repository lock itself. The
local `boxup ui status` of the desktop user never opens that lock: it tests
whether the operation holds a record lock on the readable
`/var/lib/boxup/HOST/activity.lock`, without taking a lock.

### `snapshots`

Cached snapshot list, newest first: `[{"id", "name", "start", "end", "hostname", "username"}]`.

### `browse`

```json
{"protocol": 1, "request_id": "b1", "action": "browse",
 "snapshot": "desktop-2026-10-24T03:00:00", "parent": "home/alice", "offset": 0, "limit": 200,
 "compare": true}
```

Returns one page of direct children from the cache:
`{"entries": [{"path", "type", "size", "mtime", "mode", "uid", "gid", "user", "group", "link_target", "health"}], "offset", "limit", "total", "truncated"}`.
`limit` is 1-500 (default 200).

With `compare: true` (default `false`) every entry also gets a `live` object
from a metadata-only comparison with the live filesystem below the bound home.
It never follows symlinks and never reads file contents:

```json
"live": {"state": "changed", "kind": "file", "size": 812, "mtime": "2026-10-24T09:12:03Z"}
```

`state` is `same` (same type, size and mtime to the second; symlinks compare
their target), `changed`, `missing`, `type_changed`, `unknown` (unreadable,
symlinked ancestor or incomplete metadata) or `out_of_scope` (outside the bound
home). `kind`, `size` and `mtime` describe the live entry and are `null` when
there is none.

### `backup_start`, `index_refresh_start`

Queue `boxup-backup-now@HOST.service` or `boxup-index@HOST.service` without
waiting. Response: `{"accepted": true}`.

### `automation_set`

```json
{"protocol": 1, "request_id": "a1", "action": "automation_set", "enabled": true}
```

Runs the fixed automation helper. Response: `{"enabled": true}`. Disabling
records the administrator's decision as the root-owned marker
`/var/lib/boxup/HOST/automation-disabled`; only a successful administrator
enable removes it. The session broker runs
`setup-automation HOST enable --unless-admin-disabled`, which refuses while the
marker exists (exit status 3, answered with `admin_required`), so only an
administrator can turn automation back on. Every helper run holds the root-only
lock `/var/lib/boxup/HOST/automation.lock` from start to end and the session
check happens under it, so a session enable can neither remove the marker of a
concurrent disable nor roll its timers back.

### `pause_set`

```json
{"protocol": 1, "request_id": "p1", "action": "pause_set", "minutes": 60}
```

Defers background work for `minutes` (1-720), for example while a game runs,
and answers `{"paused_until": "2026-12-01T11:00:00Z"}`. A pause replaces any
earlier one and always ends by itself, so the session may set it; a client that
wants a longer pause renews it before it ends. While it lasts:

- scheduled `boxup-backup-due@HOST` and `boxup-index-due@HOST` runs skip
  quietly and exit successfully;
- backup and index jobs that were already running when it began notice it
  within a few seconds and stop cleanly: Borg is interrupted as on cancellation,
  and the attempt is removed from the job history instead of being reported as
  a failure;
- a backup or index refresh started explicitly during the pause, with
  `backup_start`, `index_refresh_start` or the CLI, runs, and renewing the pause
  does not stop it.

`"minutes": 0` ends the pause and answers
`{"paused_until": null, "catch_up": true}`. When automatic backups are enabled,
it queues `boxup-backup-due@HOST.service` at once (`catch_up`), which backs up
only if a backup is due and then refreshes the index. A pause that simply
expires is caught up by the next timer run.

The pause is the mode-0644 file `/var/lib/boxup/HOST/paused-until`, holding
only the RFC 3339 deadline, so the desktop user's `boxup ui status` reports it
too. A marker that is unreadable, malformed or more than 720 minutes away
counts as no pause.

### `restore_copy`

```json
{"protocol": 1, "request_id": "c1", "action": "restore_copy",
 "snapshot": "desktop-2026-10-24T03:00:00", "paths": ["/home/alice/Documents/project"]}
```

Selections use either `path` (one string) or `paths` (up to 1000), never both.
A leading `/` is removed to obtain the archive path. The copy is published as a
new directory `HOME/Restored/Boxup/HOST/restore-TIMESTAMP-REQUEST` that keeps
the archive-relative layout. Before publication, while still in root-only
staging, inherited ACLs are cleared and every entry is assigned to the home
owner (directories 0700, files 0600 plus executable bits). The containers
`Restored/Boxup/HOST` belong to the home owner with mode 0700.

```json
{"destination": "/home/alice/Restored/Boxup/desktop/restore-20261024T101500Z-c1",
 "files": 42, "bytes": 1048576, "snapshot_id": "0123...64 hex characters"}
```

### `restore_plan`

Same selection fields as `restore_copy`, plus the optional `from_home`.
Validates against the live archive and the live filesystem without changing
anything:

```json
{"snapshot": "desktop-2026-10-24T03:00:00", "snapshot_id": "0123...",
 "files": 13, "bytes": 3481,
 "entries": [
   {"archive_path": "home/alice/.config/hypr", "target": "/home/alice/.config/hypr",
    "archived": "directory", "current": "directory", "action": "replace",
    "files": 12, "bytes": 3481},
   {"archive_path": "home/alice/.config/omarchy/plugins/la.clock",
    "target": "/home/alice/.config/omarchy/plugins/la.clock",
    "archived": "symlink", "current": "symlink", "action": "unchanged",
    "files": 1, "bytes": 0, "link_target": "/home/alice/workspace/la.clock"}
 ]}
```

`action` is `create` (nothing exists; a missing parent is published as one
tree), `replace` (the current version is kept for undo) or `unchanged` (an
identical symlink). `current` is `absent`, `file`, `directory` or `symlink`. The
archived and current types may differ; the previous version is kept either way.
A plan refuses live targets that are or contain a mount point
(`restore_failed`) and selections that would publish more than 1000 paths. In
the session scope every replaced live target and the directory it is published
in must belong to the caller, and the previous versions must be able to stay in
the home (same filesystem and Btrfs subvolume); otherwise the answer is
`admin_required`. Targets inside a subvolume or mount whose top directory is
not root-owned cannot be replaced in place in either scope (`restore_failed`);
restore a copy instead.

`from_home` (`home/NAME`, `var/home/NAME` or `root`) maps archive paths strictly
below that archived home into the bound home, for migrating to a new system:
`home/olduser/.config/hypr` with the bound home `/home/newuser` targets
`/home/newuser/.config/hypr`. Only the administrator scope may remap; the session
broker answers `admin_required`, and other values are `invalid_request`. The
snapshot must contain the archived home directory with a recorded owner. Entries
of another owner or group are refused before extraction; the rest are handed to
the bound home's owner without setuid/setgid bits or file capabilities.

### `restore_replace`

```json
{"protocol": 1, "request_id": "x1", "action": "restore_replace",
 "snapshot": "desktop-2026-10-24T03:00:00", "paths": ["home/alice/.config/hypr"],
 "confirmation": "replace", "label": "Hyprland"}
```

`confirmation` must be `replace` (case-insensitive); `label` and `from_home` are
optional. Responds with a restore summary.

### Restore summary

`restore_replace`, `item_restore` (as `restore`), each element of `restores`,
`restore_undo`, `restore_redo` and `restore_discard` use this shape:

```json
{"id": "20261024T101500Z-x1", "state": "applied",
 "snapshot": "desktop-2026-10-24T03:00:00", "snapshot_id": "0123...",
 "item": null, "label": "Hyprland", "requested_by": 1000,
 "created_at": "2026-10-24T10:15:00Z", "updated_at": "2026-10-24T10:15:02Z",
 "files": 13, "bytes": 3481,
 "kept_root": "/home/alice/Restored/Boxup/desktop/before-20261024T101500Z-x1",
 "kept_bytes": 3120, "can_undo": true, "can_redo": false, "can_discard": true,
 "entries": [{"archive_path": "home/alice/.config/hypr",
   "target": "/home/alice/.config/hypr",
   "kept": "/home/alice/Restored/Boxup/desktop/before-20261024T101500Z-x1/home/alice/.config/hypr",
   "previous": "directory", "state": "published"}]}
```

`state` is `applied`, `undone`, `partial` (an interrupted publication was
reconciled, a failed publication could not be fully reverted, or an undo or
redo stopped halfway; undo or redo continues from there), `failed` (fully
reverted), `discarded`, or `prepared`/`publishing` while a restore runs. Entry
`state` is `pending`, `published` or `reverted` (taken back by an undo or redo
that stopped halfway). `item` is the item ID of an `item_restore`. When every
target is inside the bound home and on its filesystem, previous versions are
kept below `HOME/Restored/Boxup/HOST/before-ID`, owned by the home owner.
Otherwise they are kept in a root-only `before-ID` directory in the restore
staging area on the target filesystem (`/var/lib/boxup-restore/HOST`, or
`.boxup-restore/HOST` at that filesystem's root). Kept versions are never
deleted automatically.

### `restores`

```json
{"protocol": 1, "request_id": "l1", "action": "restores"}
```

Response: `{"restores": [summary, ...]}`, newest first, at most 500 records.
Interrupted records are reconciled before they are listed; a restore that is
still running is shown as `prepared` or `publishing`.

### `restore_undo`, `restore_redo`, `restore_discard`

```json
{"protocol": 1, "request_id": "u1", "action": "restore_undo", "id": "20261024T101500Z-x1"}
```

Undo swaps the previous versions back; redo applies the restore again; discard
deletes the kept versions and leaves the live files unchanged. Each responds
with the updated summary. Use `can_undo`, `can_redo` and `can_discard` to offer
only valid changes.

Restores that touch the same path, or a path inside another one, are undone
and redone newest first in publication order: while a newer overlapping restore
is applied, undo or redo of an older one is refused with `restore_history`
("undo the newer restore ID first"). Undo and redo are also refused when a kept
version was deleted, except for paths the restore created, and undo, redo and
discard are refused when a target or kept version is or contains a mount point.
Discard refuses a restore that is still running. In the session scope, undo,
redo and discard answer `admin_required` when a kept or live directory involved
belongs to another user. Discard never deletes inside a directory of another
user when the kept versions are inside a home, in either scope.

### `items`

```json
{"protocol": 1, "request_id": "i1", "action": "items", "snapshot": "desktop-2026-10-24T03:00:00"}
```

Cache-only suggestions for the bound home (session: the caller's home). Nothing
in the response is live-validated:

```json
{"source": "cache", "snapshot": "desktop-2026-10-24T03:00:00",
 "items": [{"id": "omarchy-plugin:la.clock", "kind": "omarchy_plugin", "label": "la.clock",
   "description": "Omarchy shell plugin",
   "paths": ["home/alice/.config/omarchy/plugins/la.clock"], "present_paths": 1,
   "notes": [], "requires_closed": []}],
 "notes": []}
```

`kind` is `path`, `omarchy_plugin`, `omarchy_theme`, `omarchy_config`, `app` or
`custom`. Item IDs are `path:ARCHIVE_PATH`, `omarchy-plugin:ID`,
`omarchy-theme:NAME`,
`omarchy:hyprland|shell|hooks|extensions|branding|themed|backgrounds`,
`app:NAME` and `custom:NAME` (from `~/.config/boxup/items.toml`).
`present_paths` counts the candidate `paths` found in the cached snapshot.
Top-level `notes` holds, for example, `custom_items_unreadable` when the custom
item file is invalid.

An item note is
`{"level": "info|warning", "code": "stable_code", "message": "English text", "path": "..."}`;
`path` is optional. Clients should key behavior on `code`, not on `message`.

### `item_plan`

```json
{"protocol": 1, "request_id": "p1", "action": "item_plan",
 "snapshot": "desktop-2026-10-24T03:00:00", "item": "omarchy-plugin:la.clock"}
```

Resolves the item against the live archive and plans its in-place restore;
nothing changes:

```json
{"item": {"id": "omarchy-plugin:la.clock", "kind": "omarchy_plugin", "label": "la.clock",
   "description": "Omarchy shell plugin", "snapshot": "desktop-2026-10-24T03:00:00",
   "snapshot_id": "0123...", "paths": ["home/alice/.config/omarchy/plugins/la.clock"],
   "missing_paths": [], "notes": [], "post_actions": [PostAction],
   "requires_closed": [], "running_apps": []},
 "plan": InPlacePlan}
```

`plan` has the shape of the `restore_plan` response. `paths` are the literal
archive paths that will be restored, `missing_paths` candidates the snapshot
lacks, and `running_apps` the subset of `requires_closed` that currently runs for
the bound user. When the snapshot does not contain the item, the request fails
with `not_in_snapshot`.

### `item_restore`

```json
{"protocol": 1, "request_id": "r1", "action": "item_restore",
 "snapshot": "desktop-2026-10-24T03:00:00", "item": "omarchy-plugin:la.clock",
 "confirmation": "replace"}
```

Resolves the item live again and performs an in-place restore with undo
history; the record stores the item ID and label. It is refused with
`apps_running` while an application listed in `requires_closed` runs for the
bound user, with `not_in_snapshot` when the snapshot lacks the item, and with
`confirmation_required` without `replace`. Response:

```json
{"restore": RestoreSummary, "post_actions": [PostAction], "notes": [ItemNote]}
```

### Post actions

Follow-up actions are suggestions tagged by `type`. Boxup and its brokers never
run them:

```json
{"type": "run_install_script", "description": "...", "argv": ["/home/alice/workspace/omarchy-plugins/install"],
 "path": "/home/alice/workspace/omarchy-plugins/install", "repository": "/home/alice/workspace/omarchy-plugins"}
{"type": "omarchy_plugin_rescan", "description": "...", "argv": ["omarchy-shell", "shell", "rescanPlugins"]}
{"type": "omarchy_plugin_enable", "description": "...", "argv": ["omarchy", "plugin", "enable", "la.clock", "right", "--index", "2"],
 "plugin": "la.clock", "section": "right", "index": 2}
{"type": "omarchy_theme_set", "description": "...", "argv": ["omarchy", "theme", "set", "aether"], "theme": "aether"}
{"type": "hyprland_reload", "description": "...", "argv": ["hyprctl", "reload"]}
{"type": "hint", "description": "..."}
```

`section` and `index` are omitted when the plugin was not placed in a bar
section. A `hint` has no `argv`.

Client safety rule: a client may run an action only as the desktop user, never
through a broker, `pkexec` or `sudo`; directly from `argv` without a shell; and
only after an explicit confirmation of that single action. It executes only the
types above, and only when `argv[0]` is exactly `omarchy-shell`
(`omarchy_plugin_rescan`), `omarchy` (`omarchy_plugin_enable`,
`omarchy_theme_set`) or `hyprctl` (`hyprland_reload`), or, for
`run_install_script`, a single-element `argv` holding an absolute path inside the
user's home whose last component is `install`. Anything else is displayed at most.

### `search`

```json
{"protocol": 1, "request_id": "s1", "action": "search",
 "query": "bashrc", "all_snapshots": false, "offset": 0, "limit": 200}
```

Cache-only search of the newest cached snapshot, or of all snapshots with
`all_snapshots: true`. The query matches file and folder names; a query
containing `/` must also occur in the archive path:

```json
{"source": "cache",
 "entries": [{"snapshot": "desktop-2026-10-24T03:00:00", "path": "home/alice/.bashrc",
   "kind": "file", "size": 3771, "mtime": "2026-10-20T08:01:44Z"}],
 "offset": 0, "limit": 200, "total": 1, "truncated": false, "total_capped": false}
```

`limit` is 1-500 (default 200) and the query at most 1 KiB. `total_capped: true`
means `total` is only a lower bound (counting stops at 10000 matches or at the
end of the requested page, whichever is later); `truncated` is then also true. Invalid input returns `invalid_request`.

### `versions`

```json
{"protocol": 1, "request_id": "v1", "action": "versions", "path": "/home/alice/.bashrc"}
```

Cache-only version history of one path, oldest first. Consecutive archives with
the same type, size, mtime, mode and link target form one version:

```json
{"source": "cache", "path": "home/alice/.bashrc",
 "versions": [{"type": "file", "size": 3771, "mtime": "2026-10-20T08:01:44Z",
   "mode": "-rw-r--r--", "link_target": null,
   "first_snapshot": "desktop-2026-10-21T03:00:00", "last_snapshot": "desktop-2026-10-24T03:00:00",
   "first_seen": "2026-10-21T03:00:00Z", "last_seen": "2026-10-24T03:00:00Z", "snapshots": 4,
   "deleted_after": null, "deleted_seen": null}]}
```

`deleted_after` names the first later archive that no longer contains the path.
An invalid path returns `invalid_request`.

### `preview`

```json
{"protocol": 1, "request_id": "w1", "action": "preview",
 "snapshot": "desktop-2026-10-24T03:00:00", "path": "home/alice/.bashrc"}
```

Live-validated read of one archived regular file of at most 256 KiB. The file is
extracted into private staging, verified and removed again:

```json
{"snapshot": "desktop-2026-10-24T03:00:00", "snapshot_id": "0123...",
 "path": "home/alice/.bashrc", "state": "text", "size": 3771, "text": "..."}
```

`state` is `text`, `binary`, `absent`, `not_regular_file` or `too_large`.
`text` is set only for valid UTF-8 without NUL bytes; clients must still treat
it as untrusted and strip control characters before display. `size` is the
archived size, `null` when absent. In the session scope the path must be strictly
below the caller's home and owned by the caller in the archive, otherwise
`admin_required`. An invalid path returns `invalid_request`.

## Error Codes

| Code | Meaning |
|---|---|
| `invalid_request` | Unparseable or malformed request, invalid request or restore ID, missing or conflicting selection, invalid search, path or `from_home` input, malformed or unknown item ID; also an administrator broker started through pkexec whose `--restore-home` is not the caller's home. |
| `unsupported_version` | Unknown protocol version. |
| `admin_required` | The session scope may not do this, for example re-enabling automation that an administrator disabled, replacing a path whose live target or parent directory belongs to another user, or keeping previous versions outside the home; the administrator broker can. Also returned when the caller is not the profile's desktop user. |
| `unsupported_action` | Known action that this broker version does not implement; check `hello` capabilities. |
| `confirmation_required` | `restore_replace` or `item_restore` without the `replace` confirmation. |
| `apps_running` | `item_restore` refused because an application listed in the item's `requires_closed` is running; close it and retry. |
| `not_in_snapshot` | `item_plan` or `item_restore`: the snapshot does not contain the item. |
| `busy` | Another Boxup operation holds the repository lock, a backup or another exclusive job is waiting for it (new restores, plans and previews yield to waiting writers), another restore, plan, preview or history change of the same user is still running in the session broker, or the restore journal stays locked for more than about 5 seconds (while another restore records or publishes, or another history change runs). Retry later. |
| `cache_busy` | The local index is temporarily locked; retry. |
| `stale_index` | The browsing cache is incomplete, stale or for another repository. |
| `restore_destination` | The restore container could not be prepared. |
| `restore_backend` | Borg could not start. |
| `restore_failed` | Live validation, item resolution, extraction, verification or publication failed. |
| `restore_permissions` | A copy could not be handed to the restore user; nothing was published. |
| `restore_history` | A restore record is unknown or cannot change in its current state. |
| `operation_failed` | Any other failure; see the host journal. |
