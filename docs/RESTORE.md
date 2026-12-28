# Restore And Recovery

## Recovery Material

For each host, keep these items separately from its Borg repository:

- The exact versioned Boxup profile, with secret values still represented only by paths.
- The Borg repokey export.
- The passphrase and, if used, separate maintenance SSH key.
- The SSH private key and pinned known-hosts entry.
- A list of source filesystem layouts and Docker application recovery steps.

`boxup recovery bundle create` collects most of this into one encrypted file; see
[Recovery Bundle](#recovery-bundle). Use a separate repository and key for every
host. Verify key export immediately after repository initialization and whenever
encryption settings change. Never print a passphrase, private key, webhook URL, or
decrypted recovery material in logs or tickets.

## Restore Modes

| Mode | Command | Result |
|---|---|---|
| Copy | `boxup restore SNAPSHOT PATH...` | New directory below `~/Restored/Boxup/HOST/`; nothing live changes. |
| Copy to a destination | `boxup --config PROFILE restore SNAPSHOT PATH... --to DEST` | New or empty `DEST`, archived metadata preserved. |
| In place | `boxup restore SNAPSHOT PATH... --in-place [--yes]` | Original paths replaced; previous versions kept for undo. |
| Item | `boxup items restore SNAPSHOT ITEM [--yes]` | In-place restore of a named group of paths, with suggested follow-up actions. |
| Emergency overwrite | `boxup --config PROFILE restore SNAPSHOT PATH... --to / --overwrite --sudo` | Non-transactional root merge for disaster recovery only. |

Every mode validates the selection against the live repository. The SQLite
browsing index is used only to find snapshots, paths, versions and items; it
never decides what is restored.

## Who May Restore What

Restores of your own files inside your own home never ask for a password.
Anything that could affect the system or other users still requires
administrator authentication. For an installed system profile
(`/etc/boxup/HOST.toml`) the CLI and the desktop panel pick the channel:

- **Session broker** (`/usr/lib/boxup/boxup-session`, Polkit action
  `org.boxup.session-broker`, allowed without authentication for the active
  local session). It serves only the profile's desktop user, the user named by
  `setup-profile` or `setup-backup-sudo`, and is bound to that user's passwd home:
  - selections must be strictly below the home;
  - every archived entry at or below a selection must belong to the caller;
  - foreign groups are mapped to the caller's group, setuid/setgid bits and file
    capabilities are removed;
  - every live path that is replaced, the directory it is published in and the
    directories of its kept version must belong to the caller, checked again
    right before each rename;
  - previous versions must be kept inside the home, so the targets must be on the
    home's filesystem and btrfs subvolume;
  - undo, redo and discard apply only to the caller's own restores whose targets
    and kept versions are inside the home; discard deletes nothing inside a
    directory of another user;
  - automation may be enabled, never disabled, and not enabled again after an
    administrator disabled it;
  - one restore, plan, preview or history change per user runs at a time; an
    overlapping one gets `busy`.
- **Administrator broker** (`/usr/lib/boxup/boxup-remote`, Polkit `auth_admin`
  locally or an SSH forced command). It may restore any permitted path, keeps the
  archived owner, mode and attributes of in-place restores, may restore other
  users' files and may remap another installation's home.

The CLI sends a restore whose paths are all inside `$HOME` to the session broker
first. Paths outside `$HOME`, `--from-home`, or an `admin_required` refusal switch
to the administrator broker, which asks for authentication. Root calls the
administrator broker directly. A user-owned profile (not under `/etc/boxup`) runs
the same logic in-process as the calling user, without any broker.

## Selection Rules And Live Validation

Selections may have one leading `/`, which is removed to obtain the exact
archive-relative path. The archive root, empty, `.` or `..` components, control
characters, protected config/credential/state paths, notification endpoint
files, excessive file counts or bytes (`restore.max_files`,
`restore.max_bytes`) and special files are rejected. Wildcards and Borg pattern
prefixes have no effect: extraction passes every selection as a literal `pp:`
path prefix. Overlapping selections are reduced to their top-level paths.

The selected archive name, the immutable Borg archive ID and all preflight items
come from live Borg, not SQLite. Boxup compares every extracted path, type,
regular-file size and symlink target with that live manifest, then revalidates
the archive ID before publication. Boxup does not follow extracted symlinks while
inspecting or publishing.

Before extraction, Boxup compares the uncompressed size of the validated
selection with the free space of the staging filesystem and keeps a 64 MiB
reserve. Concurrent writes, filesystem metadata and quotas can still exhaust
space. Temporary staging is removed on normal errors; an abrupt process or
machine failure can leave staging behind.

Staging always lives on the target filesystem so publication is one rename. The
configured `restore.staging_dir` (`/var/lib/boxup-restore/HOST` for system
profiles) is used when it shares that filesystem; otherwise Boxup creates
root-owned mode-0700 fallback staging at `.boxup-restore/HOST` on the root of the
target filesystem. One restore cannot span several target filesystems. Both
staging areas are excluded from later backups.

The configured Docker staging path is protected as a restore destination but is
not denied as an archive selection, so staged volume data can be copied to a
different safe destination. The generated `STATE/inventory/ARCHIVE.json` follows
the same rule for copies; the live Boxup state directory stays protected.

## Copy Restore

```sh
boxup restore HOST-ARCHIVE /home/alice/Documents/project
```

Without `--to`, Boxup publishes a new directory below
`~/Restored/Boxup/HOST/`, for example
`restore-20261024T101500Z-REQUEST/home/alice/Documents/project`; the
archive-relative layout is kept. With a system profile the copy is made by a
broker and handed to you before publication, while it is still in root-only
staging: inherited ACLs are cleared, every entry belongs to you, directories get
mode 0700 and files 0600 plus their executable bits. Changing the owner also
drops setuid/setgid bits and file capabilities. The containers
`Restored/Boxup/HOST` belong to you with mode 0700; earlier results are never
rewritten. The session broker refuses a copy that contains archived files of
another user; the administrator broker copies them and hands them to you as well.

`--to DEST` keeps the archived metadata. It runs in-process with the profile
itself and is not available through a discovered browse descriptor, so for an
installed system profile pass `--config` and run it as root:

```sh
pkexec /usr/bin/boxup --config /etc/boxup/HOST.toml restore \
  HOST-ARCHIVE /home/alice/Documents/project --to /var/lib/boxup-recovery/project
```

`DEST` must be absolute, not `/`, not protected, and absent or an empty
non-symlink directory. Every existing parent component is checked without
following symlinks. Publication uses `renameat2(RENAME_NOREPLACE)`.
`/var/lib/boxup-recovery` is excluded from backups. Completed copies are user
data and are never deleted automatically.

## In-Place Restore

```sh
boxup restore HOST-ARCHIVE /home/alice/.config/hypr --in-place
```

Boxup first prints a live plan, one line per published path:

- `create`: nothing exists at the target. When parents are missing, the highest
  missing parent is published as one tree with its archived metadata.
- `replace`: the current file, directory or symlink is replaced and kept.
- `unchanged`: the target is a symlink with the archived link target; it is
  skipped.

Files are not compared by content; an identical file is still replaced. You must
type `replace` on a terminal, or pass `--yes`. Archive paths map literally below
`/`: `home/alice/.config/hypr` becomes `/home/alice/.config/hypr`. Boxup does not
infer `~` from the caller; use `--from-home` to restore another installation's
home (see [Fresh System](#restoring-into-a-fresh-system)).

The selected path is replaced exactly, not merged: files that exist only in the
current version disappear from the live path and remain in the kept version.
Type changes are allowed, so an archived directory may replace a current file or
link and the other way round; the previous version is kept like any other.
Symlinks are restored and replaced as links and never followed. Target parents
must be real directories without symlink components, and a target that is a
FIFO, socket or device is refused. A target that is or contains a mount point is
refused when planning, again before publication, and before every undo, redo or
discard; unmount it first, because renaming the tree would carry the mount into
the kept version. A selection may not overlap `~/Restored/Boxup/HOST`, and one
restore publishes at most 1000 paths.

Staging must be renamed into place, so it has to be on the target's filesystem
and btrfs subvolume (see [staging](#selection-rules-and-live-validation)). When
that is not the configured staging directory, the top directory of the
target's filesystem or subvolume must be root-owned and not writable by others.
A subvolume or mount that a user owns inside a home, for example one created
with `btrfs subvolume create ~/vm`, therefore cannot be restored in place by
any scope; the plan says so, and a copy restore works instead.

Publication steps:

1. Live validation, plan and limit checks; stage on the target filesystem and
   record the restore as `prepared` in `STATE/restores/ID.json`.
2. Extract every selected path, verify it against the live manifest and apply
   the scope rules (session confinement or home remapping).
3. Revalidate the archive ID, assign the next publication sequence number and
   mark the record `publishing`.
4. For each published path, Boxup records what is live, then
   `renameat2(RENAME_EXCHANGE)` swaps the staged tree with the live path
   (`RENAME_NOREPLACE` when nothing exists), and the previous version is renamed
   into the kept directory. The directories involved are flushed to disk before
   the record marks the path published. Nothing is copied, so kept versions
   retain their exact metadata.

All paths are staged and verified before the first one is published. If a later
path fails, the paths already published are swapped back automatically and the
restore is recorded as `failed`. If a path cannot be swapped back, the restore
is recorded as `partial`; a previous version that could not be moved to its kept
location stays in the root-only staging directory and is never deleted. Each
path is atomic on its own; a power loss between two paths leaves a `partial`
restore (see [Crash Recovery](#crash-recovery)). Prefer one logical directory
per restore.

### Kept Versions

Previous versions are kept per restore ID and never deleted automatically:

- When every published path is inside the bound home and on the home's
  filesystem: `HOME/Restored/Boxup/HOST/before-ID/` plus the absolute target
  path, for example
  `~/Restored/Boxup/desktop/before-20261024T101500Z-x1/home/alice/.config/hypr`.
  These directories belong to the home owner with mode 0700. They are ordinary
  files in your home and are included in later backups when the home is a backup
  source.
- Otherwise, only for administrator restores: a private `before-ID` directory
  in the restore staging area of the target filesystem
  (`/var/lib/boxup-restore/HOST` or `.boxup-restore/HOST`), owned by root for
  system profiles. These are excluded from later backups.

`boxup restores` shows the size of the kept versions; `boxup restores discard ID`
deletes them. Deletion and size counting work through directory descriptors:
they never follow a symlink, at any level, and never enter another mount,
including a bind mount. Mounts are recognized by their mount ID, so btrfs
subvolumes inside a kept version are counted and deleted with it. Kept versions
nested more than 4096 directories deep, or with more than about a million names
pending at once, are refused rather than walked. Kept versions inside a home
must belong to the home owner throughout: discard deletes nothing inside a
directory of another user there, also for administrators.

## Restore History: Undo, Redo, Discard

```sh
boxup restores [--json]
boxup restores undo ID
boxup restores redo ID
boxup restores discard ID
```

| State | Meaning | Allowed |
|---|---|---|
| `applied` | The archived versions are live; previous versions are kept. | undo, discard |
| `undone` | The previous versions are live again; the archived versions are kept. | redo, discard |
| `partial` | An interrupted publication was reconciled, a failed one could not be fully reverted, or an undo or redo stopped halfway; some paths are live. | undo, redo (when some paths are `reverted`), discard |
| `failed` | Failed before or during publication and fully reverted. | discard |
| `discarded` | The kept versions were deleted. | none |
| `prepared`, `publishing` | Transient; seen only before crash reconciliation. | none |

Undo swaps every published path with its kept location again, in reverse order;
redo swaps them forward. Both are local renames that do not contact the
repository. Whatever is live at that moment is moved into the kept location, so
changes made after the restore are kept, not lost. A path that the restore
created disappears again on undo. A path whose kept version was deleted is
refused instead of being moved away. If one swap fails, the swaps already done
are reversed and the state stays unchanged. If a reversal fails as well, the
restore becomes `partial` and records for every path which version is live:
paths whose previous version is live again are `reverted`, the others stay
`published`. A later undo swaps only the `published` paths, a later redo only
the `reverted` ones.

Restores of the same path, or of a path inside another restored path, must be
undone and redone newest first: Boxup refuses to undo or redo a restore while a
newer overlapping restore is `applied` or `partial` ("undo the newer restore ID
first"). This keeps every kept version in the restore it belongs to. "Newer"
follows publication order: each restore gets a sequence number under the
journal lock when it starts publishing (`STATE/restores/ID.seq`), so a clock
change cannot reorder restores. Records from versions without sequence numbers
count as older than every numbered one and keep their order by creation time.

Discard deletes the restore's kept directory and leaves the live files as they
are. After an undo, the kept directory holds the archived versions instead;
with the newest-first order above this also holds for overlapping restores.
Discarded restores can no longer be undone or redone.

Records live in the root-only state directory (`/var/lib/boxup/HOST/restores`
for system profiles) and list the archive, archive ID, item, label, requesting
UID, targets and kept locations. A journal lock serializes record creation,
publication, undo, redo, discard and recovery. A restore holds it only while it
records itself and while it publishes, not while it validates against the
repository or extracts; meanwhile its record lock (`STATE/restores/ID.lock`)
marks it as running, so recovery leaves it alone and discard refuses it as
still in progress. History requests wait at most a few seconds for the journal
lock before failing with "another Boxup operation"; a staged restore waits up
to five minutes before it gives up publishing and removes its staging.
`boxup restores` lists at most the 500 newest records; the session scope lists
only the caller's. Crash recovery and the overlap check read every record.

### Crash Recovery

The next restore, history listing, undo, redo or discard reconciles interrupted
records first. Records whose restore is still running hold their record lock
and are skipped.

- `prepared` (nothing was published): staging and the empty kept directory are
  removed, the record becomes `failed`.
- `publishing`: each path is judged by its staged path in the root-only
  staging directory, never by the live target, whose parent may have been
  renamed or replaced since. If the staged path still holds the staged tree,
  nothing was published there. If it is gone, the staged tree went live and the
  path is marked published. If it holds anything else, that is the previous
  version: it is moved to the kept location, even if the target did not exist
  when the restore was planned, and the path is marked published. Staging is
  removed only when no previous version remains in it, and only from a staging
  area that belongs to Boxup's own user. The record becomes `partial` when at
  least one path is live or a previous version had to stay in staging,
  otherwise `failed`.

A `partial` restore mixes archived and previous versions. Inspect the listed
targets, then either undo it or restore the remaining paths with a new restore.
`boxup doctor` reports records that are still `prepared` or `publishing`; run
`boxup restores` to reconcile them.

## Restore Items

An item is a named group of literal archive paths below the bound home plus
optional suggested follow-up actions:

| ID | Kind | Paths |
|---|---|---|
| `path:ARCHIVE_PATH` | `path` | One archived file, folder or link. |
| `omarchy-plugin:ID` | `omarchy_plugin` | `~/.config/omarchy/plugins/ID`, plus an archived link target folder inside the home. |
| `omarchy-theme:NAME` | `omarchy_theme` | `~/.config/omarchy/themes/NAME` and `~/.config/omarchy/backgrounds/NAME`. |
| `omarchy:hyprland` | `omarchy_config` | `~/.config/hypr` |
| `omarchy:shell` | `omarchy_config` | `shell.json`, `shell.toml`, `bar.json` and `bar` below `~/.config/omarchy` |
| `omarchy:hooks`, `extensions`, `branding`, `themed`, `backgrounds` | `omarchy_config` | The folder of that name below `~/.config/omarchy`. |
| `app:NAME` | `app` | Built-in catalog: `alacritty`, `kitty`, `ghostty`, `foot`, `nvim`, `git`, `bash`, `zsh`, `fish`, `starship`, `tmux`, `btop`, `lazygit`, `yazi`, `mpv`, `code`, `zed`, `obsidian`, `chromium`, `brave`, `firefox`, `zen`, `ssh`, `gnupg`. |
| `custom:NAME` | `custom` | Your own definitions in `~/.config/boxup/items.toml`. |

```sh
boxup items list [SNAPSHOT] [--json]
boxup items plan SNAPSHOT ITEM [--json]
boxup items restore SNAPSHOT ITEM [--yes] [--json]
```

`items list` reads only the browsing cache, by default for the newest cached
snapshot. It lists Omarchy plugins and themes found there, catalog items with at
least one cached path and every custom item. Plain folders are not enumerated;
request them as `path:` items. `items plan` resolves the item against the live
archive and prints the in-place plan, missing paths and notes. `items restore`
resolves it again, prints the plan, asks for `replace` unless `--yes` is given and
performs a normal in-place restore with undo history; the record carries the
item ID and label. Item definitions never weaken validation: protected paths are
skipped with a note, and everything else passes the same live checks as a
manual selection.

Some items list applications that must be closed, for example browsers, editors
and `gpg-agent`. Boxup checks the bound user's processes by name and refuses
`items restore` while one runs (protocol code `apps_running`).

Omarchy specifics:

- A plugin item never contains `shell.json`, so other plugins and bar settings
  stay untouched. Boxup reads the archived `shell.json` (live-validated, at most
  256 KiB) only to suggest re-enabling the plugin at its former bar position.
- A plugin that is a link restores the link. When its target is an archived
  folder inside the home, that folder is restored too; targets outside the home,
  such as packaged plugins, are only reported. When the target belongs to a Git
  working tree with an executable `install` script at its root that exists on
  this system, running that script is suggested.
- `omarchy:shell` replaces the enabled plugins and bar layout of every plugin.

### Follow-Up Actions

Items may suggest `omarchy-shell shell rescanPlugins`, `omarchy plugin enable ID
SECTION --index N`, `omarchy theme set NAME`, `hyprctl reload`, a repository's
`install` script, or a hint without a command. The restore engine and the
brokers never run them. `boxup items restore` lists them afterwards and, when
stdin and stdout are terminals and you are not root, asks for each one separately
whether to run it as you, directly and without a shell. `--yes` confirms only the
replacement, never a follow-up action; `--json` only prints them. Commands
outside the fixed allowlist are shown but never run (see
[Protocol](PROTOCOL.md#post-actions)).

### Custom Items

`~/.config/boxup/items.toml` groups your own paths:

```toml
version = 1

[[item]]
name = "projects"
label = "Projects"
description = "Project folders and the app settings that belong to them"
paths = ["Documents/Projects", ".config/myapp"]
requires_closed = ["myapp"]
```

- `version` is optional and must be `1`. Unknown keys are rejected.
- `name`: ASCII letters, digits, `.`, `_` and `-`, starting with a letter or
  digit, without `..`, at most 128 bytes. The ID becomes `custom:NAME`.
- `label` (default: `name`, at most 80 characters) and `description` (at most
  300 characters) are display text without control characters.
- `paths`: 1 to 16 literal paths relative to the home folder, without a leading
  `/` or `~`, without `*`, `?` or `[`, and without empty, `.` or `..` components.
- `requires_closed`: at most 16 process names (letters, digits, `.`, `_`, `+`,
  `-`).
- At most 64 items. The file must be a regular UTF-8 file of at most 64 KiB, owned
  by the home owner, reachable without symlinks. Custom items cannot define
  follow-up actions.

An unreadable or invalid file hides only the custom items; the list then carries
the note `custom_items_unreadable`.

## Search, Versions And Comparison

These commands read only the browsing cache and never contact the repository:

```sh
boxup search QUERY [--all-snapshots] [--json]
boxup versions /home/alice/.bashrc [--json]
boxup ui browse SNAPSHOT home/alice/.config --compare
```

`search` matches file and folder names; a query containing `/` must also occur
in the archive path. `versions` collapses consecutive archives with an identical type, size, mtime,
mode and link target into one version and reports the first archive that no
longer contains the path. `ui browse --compare` adds a metadata-only comparison
with the live file below `$HOME` (`same`, `changed`, `missing`, `type_changed`,
`unknown` or `out_of_scope`); it never follows symlinks or reads file contents.
Restores still revalidate everything live.

## Restoring Into A Fresh System

Read the fresh-system runbook in [ADOPTION.md](ADOPTION.md) first. In short:

1. Install Borg 1.4 and Boxup; recover the credentials (for example from a
   verified recovery bundle) and provision the original profile with
   `setup-profile ... reconnect`. Never run `boxup init` for an existing
   repository.
2. Validate live: `boxup snapshots --live`, then `boxup index refresh`.
3. Pick items with `boxup items list` and restore them one at a time with
   `boxup items restore`. Restore documents and folders as copies or in place.
4. Compare packages with `boxup packages diff SNAPSHOT --write` and install what
   you need yourself.

Do not restore all of an old `.config` over a fresh desktop.

### Home Remapping

When the archived home differs from the new one, for example `home/olduser`
restored for `newuser`, an administrator restore can map it:

```sh
boxup restore HOST-ARCHIVE home/olduser/.config/hypr --in-place --from-home home/olduser
```

- `--from-home` takes `home/NAME`, `var/home/NAME` or `root` and requires
  `--in-place` and administrator authentication; the session broker refuses it.
- Every selection must be strictly below the archived home. Targets are the same
  relative paths below your current home.
- The snapshot must contain the archived home directory with a recorded owner,
  and every entry of a selection must have that owner and group; otherwise the
  restore is refused before extraction.
- Entries are handed to the owner of the new home without following links;
  setuid/setgid bits and file capabilities are not carried over.
- Kept versions and history records use the new targets, so undo works as usual.

### Package Lists

Every backup archives a best-effort system inventory: OS release, kernel,
explicit and foreign packages (pacman or apt-mark), Flatpak apps, the Omarchy
version and theme of the desktop user, and the persistent mount layout including
Btrfs subvolumes.

```sh
boxup packages diff HOST-ARCHIVE [--json] [--write]
```

`packages diff` compares the archived lists with this system. It uses the local
inventory copy (kept for 90 days) or a live-validated restore of the archived
inventory; system profiles use a fixed privileged operation for that.
`--write` creates `~/Restored/Boxup/HOST/packages-ARCHIVE.sh` with mode 0600 and
never replaces an existing file. It lists `pacman -S --needed` or
`apt-get install` commands for missing repository packages, AUR/foreign packages
and Flatpaks; package names of another package manager are listed only as
comments. Boxup installs nothing; review the script and run what you want
yourself.

## Recovery Bundle

```sh
boxup recovery bundle create --recipients-file FILE [--recipients-file FILE] --out PATH
boxup recovery bundle verify BUNDLE --identity IDENTITY_FILE [--json]
boxup recovery bundle status [--json]
```

`create` collects the exact profile, passphrase, routine SSH key, maintenance
SSH key (if configured), pinned `known_hosts`, a fresh repokey export and the
latest local inventory, plus a manifest with per-file SHA-256 hashes, and streams
them through `tar` into `age`. Notification endpoint files are not included.

- Recipients come only from files: public `age1...`, `ssh-ed25519` or `ssh-rsa`
  recipients, at least two distinct ones in total, for example a local Age key
  and an offline recovery key. Files containing private keys are rejected.
  Recipient files must belong to you or root and must not be writable by group
  or others.
- `--out` must be an absolute path that does not exist yet, in a directory that
  belongs to you (or root), is not writable by group or others and is reached
  without symlinks. Boxup state, cache, staging, index and Docker staging
  directories and `/etc/boxup` are refused; a path inside a backup source only
  produces a warning.
- Collection happens in a private work directory below the state directory
  while holding the exclusive Boxup lock; the directory is also excluded from
  backups. It is overwritten and removed afterwards.
- The bundle hash, time, recipient count and path are recorded in
  `STATE/recovery-bundle.json`. System profiles create the bundle through the
  fixed privileged helper and hand it to the requesting user.

`verify` works without any profile. It decrypts with the given identity file into
a private directory below `${XDG_CACHE_HOME:-~/.cache}/boxup`, checks the archive
structure and every manifest hash, compares the bundle hash with the local
record when one exists and wipes the directory. Contents are never printed.
Verify once with each recipient's identity. `status` shows the recorded bundle,
its age and whether the file still exists; `boxup doctor` warns when no recent
bundle is recorded.

Store copies away from both the machine and the repository and record the hash.

## Recovery On Another Machine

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
root filesystem. Protected paths, including the live state directory, are
refused as targets. Existing destination symlink components are refused; leaf
symlinks are unlinked rather than followed. Cross-filesystem publication is
refused instead of silently becoming a non-atomic copy.

The root merge pins destination directories with file descriptors and opens each
existing child directory with `O_NOFOLLOW`. Leaf replacement uses `renameat`, so
it replaces a symlink itself rather than traversing its target. It keeps no
previous versions and records no undo history.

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

`boxup rehearse` is an automatic restore probe:

```sh
boxup rehearse [--sample N] [--max-bytes BYTES] [--json]
```

It picks a deterministic sample of regular files (default 20 files, at most
256 MiB) from the newest live archive of the profile, restores them through the
normal live-validated copy restore into a private workspace next to the restore
staging directory, and compares every file that is unchanged since the backup
(same size and mtime) byte by byte with the live file, without following
symlinks. Files changed since the backup are counted, not treated as failures.
The workspace is always removed and nothing live is written. The result is
recorded as a `rehearsal` job, shown by `boxup status` and sent to configured
notifications; mismatches make the command fail. System profiles run it through
the fixed privileged helper.

`boxup-rehearse@HOST.timer` runs it weekly (Wednesday 07:00 UTC with up to one
hour of random delay, caught up after downtime). Packages install it disabled and
`boxup automation enable` never enables it:

```sh
sudo systemctl enable --now boxup-rehearse@HOST.timer
```

The probe does not replace a full rehearsal. At least quarterly and after
meaningful policy changes:

1. Restore representative files into a temporary empty directory.
2. Compare hashes, modes, ownership, times, and symlink targets.
3. Restore a PostgreSQL dump into a disposable matching major version.
4. Recreate one Compose project from restored configuration and data.
5. Verify repokey/passphrase recovery on a machine without the original cache,
   for example with `boxup recovery bundle verify`.
6. Record the archive, commands, duration, and outcome without secrets.

Metadata checks are suitable for routine scheduling. Run `boxup check
--verify-data` deliberately because a full data verification can take substantial
time and repository bandwidth.

## Browsing Index

The index is only usable after a transactional refresh records repository ID,
location, completion, and time. `snapshots` and `ls` fall back to live Borg when
it is incomplete or mismatched; a complete older cache remains a browsable
historical view. Use `--live` to force current repository validation. An
interrupted refresh retains each completely imported archive as a restart point;
the next refresh discards only a partial archive and continues with that archive
and the remaining work.

Local indexes store each entry name, path and distinct file metadata once with
the spans of consecutive archives that hold them. All indexed historical
versions remain searchable. The next index refresh converts an index of an
older format, and `boxup index compact` does so on demand, without contacting
the repository or deleting any backup. All currently indexed archive versions,
file metadata, completion state and job history are retained. The conversion
needs temporary space beside the index; backups and status calls never trigger
it. Conversion and compaction do not advance the refresh timestamp or make an
incomplete cache complete. An older complete cache remains a historical view; current repository
validation still requires live access. The default 2 GiB import budget can be
changed with `index.max_bytes`; journals and the replacement database require
additional temporary space. `boxup status` shows database size and reusable pages.
