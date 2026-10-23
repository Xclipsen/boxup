# Restore And Recovery

## Recovery Material

For each host, keep these items separately from its Borg repository:

- The exact versioned Boxup profile, with secret values still represented only by paths.
- The Borg repokey export.
- The passphrase and, if used, separate maintenance SSH key.
- The SSH private key and pinned known-hosts entry.
- A list of source filesystem layouts and Docker application recovery steps.

Use a separate repository and key for every host. Verify key export immediately
after repository initialization and whenever encryption settings change. Never
print a passphrase, private key, webhook URL, or decrypted recovery material in
logs or tickets.

## Normal Restore

1. Install Borg 1.4 and Boxup on an isolated recovery machine.
2. Restore the profile, `/etc/boxup/HOST.passphrase`, SSH keys, known-hosts file,
   and repokey export with mode 0600 where secret.
3. Verify the SSH host key out of band.
4. Run `boxup --config /etc/boxup/HOST.toml snapshots --live` against the live
   repository.
5. Refresh the browsing cache with
   `boxup --config /etc/boxup/HOST.toml index refresh`; treat it only as a cache.
6. Search or browse, then restore to a new absolute destination.

```sh
boxup search 'important-name' --all-snapshots
boxup --config /etc/boxup/HOST.toml ls HOST-ARCHIVE home/user/Documents --live
pkexec /usr/bin/boxup --config /etc/boxup/HOST.toml restore \
  HOST-ARCHIVE /home/user/Documents/project --to /recovery/project
```

Selections may have one leading `/`, which is removed to obtain the exact
archive-relative path. `..`, empty or dot components, archive root, Borg
selector prefixes, control characters, protected config/credential/state paths,
excessive file counts/bytes, and special files are rejected. Wildcards remain
literal because extraction uses explicit include `pp:` patterns. The
selected archive name, Borg ID, and all preflight items come from live Borg, not
SQLite. Boxup compares every extracted path/type, regular-file size, and symlink
target to that live manifest, then revalidates the Borg ID before publication.

The destination must be absent or an empty non-symlink directory. Every existing
parent component is checked with `symlink_metadata`. Extraction occurs under the
configured staging root, which must share a filesystem with the destination;
publication then uses Linux `renameat2(RENAME_NOREPLACE)`. Boxup does not follow
extracted symlinks while inspecting or publishing.

Before extraction, Boxup compares the validated manifest's uncompressed file
sizes with available space on the staging filesystem, retaining a 64 MiB reserve.
Concurrent writes, filesystem metadata and quotas can still cause an extraction
to run out of space. Temporary staging is removed on normal errors; an abrupt
process or machine failure can leave staging behind. Completed restore targets
are user data and are not automatically deleted. The reserved system restore
work area and filesystem-local `.boxup-restore` directories are excluded from
subsequent backups, including historical sibling restore targets.

The configured Docker staging path is protected as a restore destination but is
not denied as an archive selection. This permits restoring staged volume data to
a different safe recovery destination.

The generated `STATE/inventory/ARCHIVE.json` follows the same rule: it may be
selected from an archive and restored to a safe external destination, while the
live Boxup state directory remains protected as a restore destination.

The legacy fixed safe-copy helper
publishes only to a newly generated direct child of
`/var/lib/boxup-recovery/HOST`, such as `restore-20260728T201500Z`. The helper
derives `HOST` from the validated system profile, creates only root-owned
mode-0700 non-symlink parents, and refuses arbitrary or existing destinations.
Use the displayed path to inspect the result before copying selected files back.

## Original-Path Restore

The fixed helper provides an explicit exact-replacement workflow for selected
paths from a `/etc/boxup/*.toml` system profile. A compatible desktop integration
must keep the same live validation and confirmation boundary:

1. Select and review the exact archived path and absolute target.
2. Confirm the requested replacement explicitly.
3. Keep the machine powered on while validation, extraction, verification, and
   publication progress is displayed.

Existing regular files and directories are valid replacement targets. The
containing directory is checked separately from the selected target. Symlink
targets and symlinked parents remain refused.

Archive paths are mapped literally below `/`. Thus
`home/alice/.config/hypr` maps to `/home/alice/.config/hypr`; Boxup does not
infer `~` from the caller. The selected path is replaced exactly, not merged.
Files existing only in the current destination disappear. The low-level fixed
helper retains no rollback by itself. The Quickshell broker accepts only one
existing regular file and first retains a metadata-preserving rollback copy
below the configured `~/Restored/Boxup/HOST/before-replace-*` directory. In this
desktop flow, replacement files below the configured restore home are assigned
to its owner with owner read/write access; files outside that home retain their
archived metadata. Use the CLI recovery flow when exact archived user metadata
is required.

If a selected path has missing destination parents, Boxup publishes the highest
missing parent from the verified staged tree. Selecting children below a missing
`/home/alice/Documents/recovery` therefore creates that directory with archived
metadata and all selected children in one atomic publication.

The fixed root helper repeats live snapshot and manifest validation, applies all
protected-path and restore-limit checks, extracts into isolated staging, and
revalidates the immutable Borg archive ID before publication. Existing parent
symlinks are refused. Publication of each selected root uses
`renameat2(RENAME_EXCHANGE)` when the destination exists and
`RENAME_NOREPLACE` when it does not. If the configured staging directory is on
another filesystem, Boxup creates root-owned mode-0700 fallback staging under
`.boxup-restore/HOST` at the root of the target filesystem. One operation cannot
span multiple target filesystems.

Each selected root is replaced atomically, but a multi-path operation is not one
transaction: a failure or power loss can occur after an earlier path has already
been replaced. Prefer restoring one logical directory at a time. Use Normal
Restore when inspection or a retained copy of current data is required.

## Overwrite Restore

Overwrite is an emergency operation, not a normal recovery shortcut. It is only
available as:

```sh
boxup --config /etc/boxup/HOST.toml restore \
  HOST-ARCHIVE PATH... --to / --overwrite --sudo
```

It requires a `/etc/boxup/*.toml` system profile, the fixed `boxup-root` helper,
root, an attached TTY, live repository validation, a displayed dry-run count,
and the exact typed phrase `RESTORE HOST-ARCHIVE TO /`. Staging must be on the
root filesystem. Existing destination symlink components are refused; leaf
symlinks are unlinked rather than followed. Cross-filesystem publication is
refused instead of silently becoming a non-atomic copy.

The root merge pins destination directories with file descriptors and opens each
existing child directory with `O_NOFOLLOW`. Leaf replacement uses `renameat`, so
it replaces a symlink itself rather than traversing its target.

Prefer restoring into a new root filesystem and switching boot targets. Root
merge cannot be transactional and may leave a partially restored system after
power loss, disk failure, or a late permission error.

## Mount

Install `pyfuse3` or `llfuse` plus `fusermount`, then use an existing empty,
non-symlink directory:

```sh
mkdir /tmp/boxup-mount
pkexec /usr/bin/boxup --config /etc/boxup/HOST.toml mount \
  HOST-ARCHIVE /tmp/boxup-mount
pkexec /usr/bin/boxup --config /etc/boxup/HOST.toml umount /tmp/boxup-mount
```

Do not treat a successful mount or list as a restore test.

## Docker Recovery

The Docker staging archive contains `mounts/CONTAINER_ID/N`, configured service
data under `services/POSITION`, and PostgreSQL SQL dumps. Consult the inventory
JSON to map every original mount position back to container, destination, type,
source, and Compose project. Map service positions using the ordered
`docker.service_paths` in the archived profile. Restore Compose definitions and
secrets separately, stop the corresponding containers and services, restore
volume and service data, then use SQL dumps for PostgreSQL logical recovery where
possible.

Stopped selected containers receive one already-quiescent copy when no configured
service is active. Running selected containers and configured service paths
receive online and final `rsync -aHAXS` copies whenever the workflow quiesces an
active selected container or service. Only mount or service sources whose
staging completed are excluded from ordinary source backup; unlisted mounts
remain covered. The recovery journal records prior-active container IDs and
service names; recovery restarts only that set and retains the journal until all
are verified running/active. `pg_dumpall` adds logical consistency only when it
completed successfully with the configured role and was tested. No
application-consistency claim applies to other databases or to workloads
excluded from quiescing.

## Rehearsal

At least quarterly and after meaningful policy changes:

1. Restore representative files into a temporary empty directory.
2. Compare hashes, modes, ownership, times, and symlink targets.
3. Restore a PostgreSQL dump into a disposable matching major version.
4. Recreate one Compose project from restored configuration and data.
5. Verify repokey/passphrase recovery on a machine without the original cache.
6. Record the archive, commands, duration, and outcome without secrets.

Metadata checks are suitable for routine scheduling. Run `boxup check
--verify-data` deliberately because a full data verification can take substantial
time and repository bandwidth.

The index is only usable after a transactional refresh records repository ID,
location, completion, and time. `snapshots` and `ls` fall back to live Borg when
it is incomplete or mismatched; a complete older cache remains a browsable
historical view. Use `--live` to force current repository validation. An
interrupted refresh retains each completely imported archive as a restart point;
the next refresh discards only a partial archive and continues with that archive
and the remaining work.

New local indexes share path strings, search data, and identical file metadata
between archive versions. All indexed historical versions remain searchable.
For an older index, `boxup index compact` converts the local cache without
contacting the repository or deleting any backup. All currently indexed archive
versions, file metadata, completion state and job history are retained. This
explicit operation needs temporary space beside the index; regular writable
opens retain the supported older format instead of triggering a large automatic
migration. Compaction does not advance the refresh timestamp or make an incomplete cache
complete. An older complete cache remains a historical view; current repository
validation still requires live access. The default 2 GiB import budget can be
changed with `index.max_bytes`; journals and the replacement database require
additional temporary space. `boxup status` shows database size and reusable pages.
