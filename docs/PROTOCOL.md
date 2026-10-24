# Boxup UI Protocol v1

Desktop and remote clients talk to Boxup through one versioned JSON protocol.
Boxup remains the only backup and restore engine; clients never receive
repository URIs, credential paths or Borg output, and never choose commands,
destinations, unit names or profiles.

## Endpoints

| Endpoint | Privilege | Scope |
|---|---|---|
| `boxup ui status\|snapshots\|browse` | caller, cache only | read-only |
| `pkexec /usr/lib/boxup/boxup-session --config /etc/boxup/HOST.toml` | Polkit `org.boxup.session-broker`, no authentication for the active local session | `session` |
| `pkexec /usr/lib/boxup/boxup-remote --config /etc/boxup/HOST.toml --restore-home HOME` | Polkit `org.boxup.run-ui-broker`, `auth_admin` | `admin` |
| SSH forced command `boxup-remote --config /etc/boxup/HOST.toml --restore-home /root` | dedicated SSH key | `admin` |

A broker reads exactly one request of at most 64 KiB from stdin, writes exactly
one response line to stdout and exits. Both brokers accept only a canonical,
root-owned, non-writable `/etc/boxup/HOST.toml` system profile.

`boxup-session` serves only the profile's desktop user: `PKEXEC_UID` must be a
non-root UID, and the root-owned rule `/etc/sudoers.d/boxup-backup-HOST-UID`
written by `setup-backup-sudo` must exist. The bound home is that user's passwd
home, which must be a real, canonical directory owned by the user and not
writable by group or others. `boxup-remote` binds the `--restore-home` directory
under the same rules; with pkexec it records `PKEXEC_UID` as the requester,
otherwise root.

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
| `hello`, `status`, `snapshots`, `browse` | yes | yes |
| `backup_start`, `index_refresh_start` | yes | yes |
| `automation_set` `enabled: true` | yes | yes |
| `automation_set` `enabled: false` | yes | `admin_required` |
| `restore_copy`, `restore_plan`, `restore_replace` | any permitted path | paths strictly below the caller's home, otherwise `admin_required` |
| `restore_copy` of archived files owned by another UID | yes | `admin_required` |
| `restores` | all records | the caller's records |
| `restore_undo`, `restore_redo`, `restore_discard` | any record | own records whose targets and kept versions are inside the home, otherwise `admin_required` |
| `items`, `item_plan`, `item_restore`, `search`, `versions`, `preview` | `unsupported_action` | `unsupported_action` |

Session in-place restores additionally refuse archived entries of other users,
map foreign groups to the caller, and remove setuid/setgid bits and file
capabilities. Every restore in either scope is validated against the live
repository and applies the protected-path, limit and special-file rules of
[Restore And Recovery](RESTORE.md). The SQLite index is used only for `status`,
`snapshots` and `browse`.

A client that receives `admin_required` from the session broker may repeat the
same request through the administrator broker, which asks for authentication.

## Actions

### `hello`

```json
{"protocol": 1, "request_id": "h1", "action": "hello"}
```

```json
{"boxup_version": "0.2.0", "protocol": 1, "host": "desktop", "scope": "session",
 "home": "/home/alice",
 "capabilities": ["hello", "status", "snapshots", "browse", "backup_start",
   "index_refresh_start", "automation_set", "restore_copy", "restore_plan",
   "restore_replace", "restores", "restore_undo", "restore_redo", "restore_discard"]}
```

`capabilities` lists the actions this broker accepts in its scope; parameter
restrictions are described by the scope table above. Actions that are not yet
wired are never listed.

### `status`

Cached status without Borg access: `host`, `health` (`healthy`, `running`,
`failed`, `stale`, `unconfigured`), `last_backup`, `due`, `next_due`, `index`
(schema version, refresh time, completeness and database sizes; the repository
location is removed), `index_usable`, `operation_active`,
`estimated_backup_seconds`, `latest_backup_attempt`, `running_jobs`, `jobs`,
`automatic_backups` and `background_indexing`.

### `snapshots`

Cached snapshot list: `[{"id", "name", "start", "end", "hostname", "username"}]`.

### `browse`

```json
{"protocol": 1, "request_id": "b1", "action": "browse",
 "snapshot": "desktop-2026-10-24T03:00:00", "parent": "home/alice", "offset": 0, "limit": 200}
```

Returns one page of direct children from the cache:
`{"entries": [{"path", "type", "size", "mtime", "mode", "uid", "gid", "user", "group", "link_target", "health"}], "offset", "limit", "total", "truncated"}`.
`limit` is 1-500 (default 200).

### `backup_start`, `index_refresh_start`

Queue `boxup-backup-now@HOST.service` or `boxup-index@HOST.service` without
waiting. Response: `{"accepted": true}`.

### `automation_set`

```json
{"protocol": 1, "request_id": "a1", "action": "automation_set", "enabled": true}
```

Runs the fixed automation helper. Response: `{"enabled": true}`.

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

Same selection fields as `restore_copy`. Validates against the live archive and
the live filesystem without changing anything:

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
identical symlink). `current` is `absent`, `file`, `directory` or `symlink`.

### `restore_replace`

```json
{"protocol": 1, "request_id": "x1", "action": "restore_replace",
 "snapshot": "desktop-2026-10-24T03:00:00", "paths": ["home/alice/.config/hypr"],
 "confirmation": "replace", "label": "Hyprland"}
```

`confirmation` must be `replace` (case-insensitive); `label` is optional.
Responds with a restore summary.

### Restore summary

`restore_replace`, each element of `restores`, `restore_undo`, `restore_redo`
and `restore_discard` use this shape:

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
reconciled), `failed` (fully reverted), `discarded`, or the transient
`prepared`/`publishing`. When every target is inside the bound home and on its
filesystem, previous versions are kept below
`HOME/Restored/Boxup/HOST/before-ID`, owned by the home owner. Otherwise they
are kept in a root-only `before-ID` directory in the restore staging area on the
target filesystem (`/var/lib/boxup-restore/HOST`, or `.boxup-restore/HOST` at
that filesystem's root). Kept versions are never deleted automatically.

### `restores`

```json
{"protocol": 1, "request_id": "l1", "action": "restores"}
```

Response: `{"restores": [summary, ...]}`, newest first, at most 500 records.

### `restore_undo`, `restore_redo`, `restore_discard`

```json
{"protocol": 1, "request_id": "u1", "action": "restore_undo", "id": "20261024T101500Z-x1"}
```

Undo swaps the previous versions back; redo applies the restore again; discard
deletes the kept versions and leaves the live files unchanged. Each responds
with the updated summary.

## Not Yet Wired

These requests parse, but both brokers answer `unsupported_action` until their
implementations land. Intended parameters:

| Action | Parameters |
|---|---|
| `items` | `snapshot` |
| `item_plan` | `snapshot`, `item` |
| `item_restore` | `snapshot`, `item`, `confirmation` |
| `search` | `query`, `all_snapshots` (default false), `offset` (default 0), `limit` (default 200) |
| `versions` | `path` |
| `preview` | `snapshot`, `path` |

## Error Codes

| Code | Meaning |
|---|---|
| `invalid_request` | Unparseable or malformed request, invalid request or restore ID, missing or conflicting selection. |
| `unsupported_version` | Unknown protocol version. |
| `admin_required` | The session scope may not do this; the administrator broker can. Also returned when the caller is not the profile's desktop user. |
| `unsupported_action` | Known action that this broker does not implement yet. |
| `confirmation_required` | `restore_replace` without the `replace` confirmation. |
| `busy` | Another Boxup operation holds the repository lock. |
| `cache_busy` | The local index is temporarily locked; retry. |
| `stale_index` | The browsing cache is incomplete, stale or for another repository. |
| `restore_destination` | The restore container could not be prepared. |
| `restore_backend` | Borg could not start. |
| `restore_failed` | Live validation, extraction, verification or publication failed. |
| `restore_permissions` | A copy could not be handed to the restore user; nothing was published. |
| `restore_history` | A restore record is unknown or cannot change in its current state. |
| `operation_failed` | Any other failure; see the host journal. |
