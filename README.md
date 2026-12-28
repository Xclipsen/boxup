# Boxup

Boxup is a safe Linux frontend for Borg 1.4 backups. It provides:

- encrypted, compressed Borg backups;
- a searchable local file index with version history and stable JSON commands;
- live-validated restores as a safe copy or in place, with undo history;
- restore items for Omarchy plugins, themes, app settings and your own groups;
- passwordless restores of your own files inside your home;
- restore rehearsals, health checks, encrypted recovery bundles and
  notifications;
- systemd timers for desktops and servers;
- optional Docker, PostgreSQL, and systemd-service quiescing;
- native packages for Arch Linux and Debian/Ubuntu.

Boxup does not provide cloud storage. You bring an existing Borg-compatible SSH
server, such as a Hetzner Storage Box, or use a local Borg repository.

## Important Rule

An existing repository must never be initialized again.

- Use `boxup init` only for a verified new and empty repository path.
- To reconnect an existing backup, install its original profile, passphrase, SSH
  key, and pinned `known_hosts` entry, then start with `boxup snapshots --live`.
- Keep one repository and one set of SSH keys per host.

See [Restore And Recovery](docs/RESTORE.md) before reinstalling a machine or
moving an existing profile.

## Everyday Use

Boxup is CLI-only. Run an explicit command such as `boxup status`, `boxup backup`,
or `boxup snapshots --live`; `boxup` without a subcommand prints CLI help. The
guided `boxup setup` wizard remains available for reconnecting an existing
repository from its exact recovered profile. It asks only for profile and
credential file paths, never secret contents, and never initializes a repository.

Desktop integrations use `boxup ui status|snapshots|browse|search|versions|items`,
a versioned, cache-only JSON interface, plus the fixed restore brokers described
in [UI Protocol](docs/PROTOCOL.md). The optional `xclipsen.boxup` Omarchy plugin
is only a Quickshell wrapper around these interfaces. It never reads Borg
credentials or implements backup and restore logic in QML.

## Install

Boxup requires Rust 1.85 or newer when building from source. Installed packages
do not require Rust.

```sh
git clone https://github.com/Xclipsen/boxup.git
cd boxup
sh scripts/bootstrap.sh
```

The bootstrap script builds and installs the native package for Arch or
Debian/Ubuntu. It does not create a profile, initialize a repository, install
credentials, or enable timers.

Manual build:

```sh
cargo build --locked --release
cargo test --locked
```

Source-archive checks, packaging checks, and Debian package builds keep their
temporary source trees and build artifacts under
`${XDG_CACHE_HOME:-$HOME/.cache}/boxup/build-tmp` and remove them when the script
exits. This avoids consuming RAM on systems where `/tmp` is a tmpfs. Set
`BOXUP_BUILD_TMPDIR` to use another disk-backed directory; these large work trees
do not use `TMPDIR`. Arch builds use `packaging/arch/src` in the checkout, so keep
the checkout and any isolated package-review copies on disk as well.

## What You Need

Prepare these files before configuring a host:

- a profile based on `examples/desktop.toml` or
  `examples/ubuntu-docker-vps.toml`;
- a Borg repository passphrase file;
- a private SSH key authorized for that repository;
- a pinned `known_hosts` file with a separately verified server fingerprint;
- optionally, a separate maintenance SSH key with delete access.

The profile contains paths to secrets, never the secret values themselves.
Review its repository URI, host ID, sources, exclusions, filesystem boundaries,
retention, restore limits, and schedule before installation.

For a Storage Box, confirm all of the following instead of assuming that a local
SSH alias will exist elsewhere:

- SSH hostname, username, and port;
- repository path relative to the SSH account;
- remote Borg executable, commonly `borg-1.4`;
- routine and maintenance key roles;
- independently verified SSH host-key fingerprint.

A routine key can be restricted to append-only access in the server's
`authorized_keys` file. Adapt the account home and repository path to your
provider:

```text
restrict,command="borg-1.4 serve --append-only --restrict-to-repository /home/BACKUP_USER/boxup/desktop/repository" ssh-ed25519 ROUTINE_PUBLIC_KEY
```

## Create A Profile

For the guided existing-repository flow, run `boxup setup`. The manual expert
flow remains available below.

Choose a short host ID such as `desktop`. The filename and `host.id` must match.

```sh
cp examples/desktop.toml desktop.toml
```

After editing and reviewing the profile, install it with the fixed setup helper:

```sh
pkexec /usr/lib/boxup/setup-profile \
  desktop desktop.toml desktop.passphrase desktop_ed25519 \
  known_hosts desktop_maintenance_ed25519 YOUR_USER reconnect
```

When automatic prune is not wanted, remove `maintenance_ssh_key` from the TOML
profile and use `-` instead of the maintenance-key argument. The helper creates
root-only credentials and a secret-free browse descriptor for the selected user.
It still does not initialize anything or enable timers.

The browse user may read the browsing index and search, but not list, the
profile's state directory `/var/lib/boxup/HOST`. The repository lock
`repository.lock` there stays root-only: `flock` also works on read-only
descriptors, so a user who could open it could hold it and stall every backup
and restore. Unprivileged `boxup status` and `boxup ui status` instead test
`activity.lock` (mode 0644), on which a running backup, index refresh or other
exclusive operation holds a record read lock; the test only asks whether such
a lock exists and takes none itself. Cached reads of the browse user
(`boxup snapshots`, `ls`, `search`, `versions`) use SQLite read transactions
only, so they no longer report a busy repository while a backup runs.

Profiles created by Boxup 0.2.0 or earlier gave the browse user a read ACL on
the old lock file `/var/lib/boxup/HOST/boxup.lock`. Newer versions no longer use
that file, so the ACL is harmless and re-running `setup-profile` is not needed.
Upgrade while no Boxup operation runs, because an operation still running from
the old version uses the old lock file. Afterwards the old file may be removed:

```sh
sudo rm /var/lib/boxup/HOST/boxup.lock
```

The setup also installs one exact sudoers rule for that user and profile. It
permits only this passwordless command:

```text
/usr/lib/boxup/boxup-root --config /etc/boxup/HOST.toml backup --progress-json
```

It does not grant passwordless access to `boxup`, restore, initialization,
maintenance, checks, key export, or arbitrary root commands. Existing profiles
created before this feature need one explicit administrative migration:

```sh
sudo /usr/lib/boxup/setup-backup-sudo HOST BROWSE_USER
```

That migration can require authentication once. Afterwards, `boxup backup` uses
`sudo -n` and never displays a password prompt.

## New Repository

Only continue here when the configured repository path is known to be new and
empty:

```sh
boxup --config /etc/boxup/desktop.toml init
boxup --config /etc/boxup/desktop.toml key export
```

Immediately store the exported repokey, passphrase, SSH key, pinned host key, and
exact profile outside both the source machine and the repository. Test that the
recovery copy can be decrypted before relying on the backup.

Skip this entire section when reconnecting an existing repository.
For a separately verified new deployment, install its profile with `new` instead
of `reconnect`; only that explicit setup mode permits the later `boxup init`.

## First Backup

Keep timers disabled for the first run:

```sh
boxup backup
boxup status
boxup snapshots --live
```

Manual `boxup backup` runs in the foreground and reports its current phase,
elapsed time, processed files and bytes, throughput, and newly deduplicated data.
After three successful runs it also shows a clearly approximate progress bar and
ETA based on the median duration of recent successful backups. Borg does not
provide a total input size while creating an archive, so Boxup does not claim an
exact percentage and does not pre-scan every source. Current source paths are
never included in progress output.

For an installed system profile, the foreground command uses the fixed
privileged helper. Scheduled backups continue to use the sandboxed systemd
services. A manual foreground run is terminal-coupled and does not inherit the
service unit's resource limits or sandbox. Pressing Ctrl-C requests cancellation;
Boxup defers it while configured
containers or services are quiesced and records the interrupted run as failed
after application data is safely resumed.

After the independent browsing index has refreshed, confirm its freshness and
perform a real restore test:

```sh
boxup status
boxup ls desktop-ARCHIVE home/YOUR_USER/Documents --live
```

Backups do not wait for the file browsing index to refresh. The independent
`boxup-index@HOST.timer` updates that cache in the background when enabled. You
can also run `boxup index refresh` explicitly. When a single installed browse
descriptor is discovered, it automatically delegates to its matching system
profile.

The browsing index stores every entry name, every path and every distinct file
metadata once and records which consecutive archives hold each version. A file
that did not change between backups therefore costs nothing per archive, and
browsing, searching and version history still cover every indexed archive. A
desktop index of about 90 million archive entries shrinks from roughly 10 GB in
the previous format to well under 1 GB.

Indexes of older formats are converted by the next index refresh. Until then
cached browsing is unavailable and commands fall back to live listings;
ordinary backups and status calls never rewrite the index. To convert on demand
and reclaim unused database pages, run:

```sh
boxup index compact
```

Both are offline, local operations: they do not contact Borg or change any
backup archive or retention policy. They take the profile's exclusive lock,
create a replacement beside the existing database, copy all indexed archives,
file metadata and job history, and preserve ownership, mode and browse ACLs.
Only a completed, synced replacement is published. Errors before publication or
Ctrl-C retain the original and remove the temporary replacement. A power
failure or SIGKILL can leave a `.boxup-index-compact-*` temporary file, which
the next conversion or compaction removes. A conversion needs free space for
the replacement and takes about 10 µs per archive entry, so a large desktop
index converts once in about a quarter of an hour; backups wait for it. Sizes
are database file sizes, not physical Btrfs savings. For system profiles
`boxup index compact` uses the fixed privileged helper and may authenticate.

Restore work areas under `/var/lib/boxup-restore`, including old sibling target
directories, and filesystem-local `.boxup-restore` directories are automatically
excluded from new backups. Existing restored copies and historical archives are
not deleted. Restores check staging capacity against the validated live manifest
before extracting; this is a free-space check, not a storage reservation.

On Btrfs, local caches inside the root subvolume are also retained by system
snapshots. Consider a separate subvolume for the index when provisioning a host;
Boxup does not automatically modify mounts, move an existing index, or delete
system snapshots. Moving a cache later does not remove it from older snapshots.

Do not retire an older backup system until a complete Boxup backup, repository
check, and representative restore have all succeeded.

## Restore Files

Find what you need in the local cache, then restore it. Every restore validates
the selection against the live repository; the cache only helps you search.

```sh
boxup search bashrc --all-snapshots
boxup versions /home/YOUR_USER/.bashrc
boxup ui browse desktop-ARCHIVE home/YOUR_USER/.config --compare
```

**Copy** (the default) publishes a new directory below
`~/Restored/Boxup/HOST/` and changes nothing else. Inspect it, then copy what you
need:

```sh
boxup restore desktop-ARCHIVE /home/YOUR_USER/Documents/project
```

**In place** replaces the original paths after showing a live plan and asking you
to type `replace` (or `--yes`). The previous version of every replaced path is
moved, not copied, to `~/Restored/Boxup/HOST/before-ID/` for paths in your home
(administrator restores elsewhere keep it in root-only restore staging) and is
never deleted automatically. Folders, files and links can be replaced, also by
another type.

```sh
boxup restore desktop-ARCHIVE /home/YOUR_USER/.config/hypr --in-place
boxup restores                     # history with IDs and kept sizes
boxup restores undo ID             # put the previous versions back
boxup restores redo ID             # apply the restore again
boxup restores discard ID          # delete the kept versions
```

**Items** restore named groups in place: Omarchy plugins (with their former bar
position as a suggestion), themes, the Hyprland and shell configuration, settings
of common apps, and your own groups from `~/.config/boxup/items.toml`. Suggested
follow-up actions such as `omarchy plugin enable` or `hyprctl reload` are never
run by Boxup; on a terminal the CLI asks for each one separately.

```sh
boxup items list
boxup items plan desktop-ARCHIVE omarchy-plugin:PLUGIN_ID
boxup items restore desktop-ARCHIVE omarchy-plugin:PLUGIN_ID
```

**Who needs a password**: restores of your own files inside your own home use the
passwordless session broker and never ask for a password. Restores of system
paths, of files that belong to other users, `--from-home` remapping and disabling
automation still require administrator authentication; Boxup asks for it only
when a request needs it. A user-owned profile restores in-process as you.

`--to DESTINATION` publishes a metadata-faithful copy into a new or empty
directory; for an installed system profile run it as root:

```sh
pkexec /usr/bin/boxup --config /etc/boxup/desktop.toml restore \
  desktop-ARCHIVE /home/YOUR_USER/Documents/project \
  --to /var/lib/boxup-recovery/project
```

Avoid restoring an entire old `.config` over a fresh desktop installation. Root
overwrite exists only for disaster recovery and is intentionally difficult. See
[Restore And Recovery](docs/RESTORE.md) for kept versions, crash recovery, items,
custom item files, home remapping, mounts, Docker data and emergency restores.

## Health Checks And Rehearsals

```sh
boxup doctor [--json]          # read-only checks; exits non-zero on errors
boxup audit sources [--json]   # sources, excludes and one_file_system vs. mounts
boxup rehearse [--json]        # restore a sample and compare it with live files
```

`boxup doctor` never contacts the repository. It checks timers, backup age and
failures, repository checks, restore rehearsals, index freshness, interrupted
restores, the recovery bundle record, the source audit and credential metadata.
Through a discovered browse descriptor it runs unprivileged and skips the checks
that need the root-only profile; `boxup --config /etc/boxup/HOST.toml doctor`
runs the full report through the fixed helper. `boxup audit sources` reports
absent or symlinked sources, mounts skipped by `one_file_system` and persistent
mounts no source reaches.

`boxup rehearse` restores a deterministic sample (default 20 files, at most
256 MiB) of the newest live archive into a private workspace, compares the files
that did not change since the backup byte by byte with the live files and removes
the workspace. Nothing live is written. Every backup also archives a system
inventory: packages, Flatpaks, Omarchy version and theme, and the mount layout.

## Notifications

Notifications are off by default. Each channel reads its HTTPS endpoint from a
separate file that is not accessible by group or others; the URL is passed to
curl only through a private config file, never in argv or logs.

```toml
[notifications]
enabled = true
webhook_file = "/etc/boxup/HOST.webhook"          # generic JSON events, e.g. ntfy or Gotify
healthcheck_file = "/etc/boxup/HOST.healthcheck"  # dead-man's-switch ping
discord_webhook_file = "/etc/boxup/HOST.discord-webhook"
notify_success = false                            # also send successes to webhook_file
```

- `enabled` is the master switch; at least one file is required.
- `webhook_file` receives failed backup, index, maintenance, check and rehearsal
  jobs as JSON (`host`, `event`, `status`, `message`, `timestamp`, `archive`),
  and successful ones too with `notify_success = true`.
- `healthcheck_file` is pinged after every backup: the URL on success, `URL/fail`
  on failure. It may not contain a query or fragment. A missing ping tells the
  monitoring service that the machine stopped backing up.
- `discord_webhook_file` receives a short message for every job.
- System profiles must use exactly these `/etc/boxup/HOST.*` paths. Failed
  deliveries are logged without the URL and never change a job result.

`setup-profile` does not install endpoint files and refuses a profile with
notifications enabled. Provision the profile first, then, as root, create the
endpoint file with mode 0600, enable `notifications` in the installed profile and
validate it with `boxup --config /etc/boxup/HOST.toml config validate
--system-profile /etc/boxup/HOST.toml`. Desktop pop-ups belong to the optional
desktop integration.

## Recovery Bundle And New Systems

```sh
boxup recovery bundle create --recipients-file LOCAL_RECIPIENTS \
  --recipients-file OFFLINE_RECIPIENTS --out /PATH/HOST-recovery.age
boxup recovery bundle verify /PATH/HOST-recovery.age --identity IDENTITY_FILE
boxup recovery bundle status
```

A bundle contains the profile, passphrase, SSH keys, pinned `known_hosts`, a fresh
repokey export and the latest inventory, encrypted with `age` for at least two
public recipients read from files. Boxup records its SHA-256 locally; `verify`
works on a fresh system without a profile, checks every hash and wipes its work
directory. Store copies away from the machine and the repository and verify each
recipient.

On a reinstalled machine, reconnect the existing repository as described in the
runbook in [docs/ADOPTION.md](docs/ADOPTION.md) and [Restore And Recovery](docs/RESTORE.md),
then restore items one at a time. `boxup packages diff ARCHIVE --write` writes a
reviewable package script to `~/Restored/Boxup/HOST/`; Boxup installs nothing.
When your user name changed, an administrator restore maps the old home:

```sh
boxup restore desktop-ARCHIVE home/OLD_USER/.config/hypr --in-place --from-home home/OLD_USER
```

## Enable Scheduling

After a successful first backup and restore rehearsal, enable daily backups and
six-hour background indexing together:

```sh
boxup automation enable
boxup automation status
```

Use `boxup automation disable` to stop unattended repository writes and
background index reads. Both CLI commands authenticate through Polkit; the
desktop panel may enable automation without a password but never disable it,
and after `boxup automation disable` only an administrator can enable it again.
Automation changes run one at a time under the root-only lock
`/var/lib/boxup/HOST/automation.lock`, and the panel's enable checks the
administrator's decision under that lock, so a disable that runs at the same
time always wins.
Desktop profiles use a due-based timer, suitable for machines that are not always online;
with the friendly default, one backup becomes due every 24 hours and is started
after the computer is next available. Server profiles use a calendar timer.

The equivalent expert-level units are:

```sh
# Desktop profile
sudo systemctl enable --now boxup-backup-desktop@desktop.timer

# Calendar/server profile
sudo systemctl enable --now boxup-backup-server@HOST.timer

# Optional after successful recovery verification
sudo systemctl enable --now boxup-maintenance@HOST.timer
sudo systemctl enable --now boxup-check@HOST.timer

# Optional independent background index refresh
sudo systemctl enable --now boxup-index@HOST.timer

# Optional weekly restore rehearsal
sudo systemctl enable --now boxup-rehearse@HOST.timer
```

Enable only the backup timer matching the profile schedule. Maintenance requires
a configured key with delete access and therefore weakens append-only protection.
Successful backup services and interactive system-profile backups queue a separate
low-priority index job. The index
timer checks after boot and every six hours with a randomized delay as a retry
mechanism. Automatic index jobs use local completion state and the last backup
archive ID to skip unchanged work without starting Borg or contacting the repository.
Explicit `boxup index refresh` and panel refresh requests always perform live refreshes. Packages install all timers disabled. `boxup automation enable` selects
exactly the backup timer matching the profile and enables the index timer; it
never enables maintenance, repository checks or restore rehearsals. The rehearsal
timer runs weekly on Wednesday at 07:00 UTC with up to one hour of random delay
and catches up after downtime.

Backup and index service jobs wait for an active Boxup operation to finish.
A queued index refresh is no longer discarded when a backup is running, and
due-based backups recheck the schedule after acquiring exclusive access. The
wait is bounded to 23 hours; service deadlines include time for waiting and work.
While a job waits, new restores, plans and previews report a busy repository
instead of overtaking it. Manual foreground backups still report a busy
repository immediately.

### Pause Background Work

Pause Boxup while a game or another demanding task runs, and resume it
afterwards:

```sh
boxup pause --minutes 120
boxup resume
```

Neither needs a password: the desktop session may defer backups, but never
switch them off. A pause lasts at most 720 minutes and then ends by itself;
renew it for longer. While it lasts, scheduled backups and index refreshes skip
quietly, and a backup or index refresh that was already running stops cleanly
within a few seconds, without being reported as failed. Backups started
explicitly during the pause still run. `boxup resume` starts a backup at once
if one became due; a pause that simply expires is caught up by the next timer
run. The desktop panel and scripts use the same `pause_set` request (see
[UI Protocol](docs/PROTOCOL.md)).

## Common Commands

```text
boxup setup
boxup automation enable|disable|status
boxup backup
boxup status [--json]
boxup ui status|snapshots|browse|search|versions|items
boxup snapshots [--json] [--live]
boxup ls SNAPSHOT [PATH] [--json] [--live]
boxup search QUERY [--all-snapshots] [--json]
boxup versions PATH [--json]
boxup restore SNAPSHOT PATH...
boxup restore SNAPSHOT PATH... --in-place [--yes] [--from-home ARCHIVED_HOME]
boxup restore SNAPSHOT PATH... --to DESTINATION
boxup restores [--json] [undo|redo|discard ID]
boxup items list [SNAPSHOT] | plan SNAPSHOT ITEM | restore SNAPSHOT ITEM [--yes]
boxup mount SNAPSHOT TARGET
boxup umount TARGET
boxup diff SNAPSHOT_A SNAPSHOT_B [PATH]
boxup check [--verify-data]
boxup prune [--dry-run]
boxup rehearse [--sample N] [--max-bytes BYTES] [--json]
boxup doctor [--json]
boxup audit sources|docker [--json]
boxup recovery bundle create|verify|status
boxup packages diff SNAPSHOT [--json] [--write]
boxup index refresh|compact
```

`boxup status` reports the last fully successful Boxup workflow, its archive,
duration and final Borg statistics, the next due time, the latest attempt,
active or stale jobs, recent job history, historical duration estimate, and
local index freshness. This command reads local cached state and does not contact
the repository; use `boxup snapshots --live` for live validation.

Installed packages provide Bash, Zsh, and Fish completions. Start a new shell
after package installation, then commands and nested commands such as
`boxup index refresh`, `boxup config validate`, and `boxup key export` complete
with Tab. Bash completion is installed as a runtime dependency.

The SQLite index is an untrusted browsing cache. Index jobs run independently
from backup completion; an index failure does not turn a successful backup into
a failed one. An index refresh performs read-only
repository access aside from writes to local cache and index state. Restore,
retention, initialization, and repository checks use live Borg data rather than
trusting SQLite. If a refresh is interrupted, the next run keeps archives that
were indexed completely and retries only the archive that was in progress and
any remaining archives.

Search matches file and folder names; a query containing `/` must also occur in
the archive path, so `hypr/hyprland` finds `hyprland.lua` only below a `hypr`
folder. Queries of three or more characters use the trigram index of the
distinct names, shorter ones scan the names.

`index.max_bytes` defaults to 2147483648 (2 GiB) and bounds file-index imports.
A full index aborts the partial archive import, retains completed archives and
reports an index error; increase the budget or compact the cache before retrying.
With the current format the default budget covers several hundred million
archive entries of a typical desktop.
Existing larger indices are not automatically deleted or rewritten. SQLite journals,
compaction work files, and small job/status bookkeeping need additional space;
the import also checks for a 256 MiB free-space reserve between batches.
`boxup status` reports database size and reusable pages, also available as
`index.database_bytes` and `index.reusable_bytes` in JSON. Reusable pages stay in
the file until compaction and can be used by later imports.

Complete matching cached snapshots remain browsable after 24 hours. Their
`refreshed_at` timestamp describes the cached historical state, not proof of the
current remote archive set. Use `snapshots --live` or explicit index refresh to
see remote changes. Restore always revalidates the live archive and manifest.

During backups, persistent progress is updated every 15 seconds and immediately
on phase changes and completion. CLI `ls` streams output; consumers must check
its exit status because an interrupted JSON stream is incomplete. Local inventory
copies older than 90 days are removed after successful backups; their archived
copies remain available. Index refresh trims old completed job history while
keeping the newest 1000 records, one year of history, running jobs, and each job
kind's last success. No Borg archives or credentials are removed by this housekeeping.

The UI protocol reports normalized health states, bounded direct-child listings,
pagination metadata, job progress and automation state without contacting the
repository. The passwordless `boxup-session` broker serves the desktop user
inside their own home; `boxup-remote` serves administrators through Polkit and
remote hosts through an SSH forced command. Both redact the repository URI,
accept bounded JSON on stdin, start durable backups through the fixed systemd
unit and keep every live restore behind Boxup's normal validation and
protected-path rules.

Status reads use one SQLite read transaction. A temporarily locked index returns
a structured `cache_busy` response; the panel retains its last known status and
retries while open. It does not label a local cache lock as an offline host or
display terminal escape sequences. Closing the panel leaves scheduled and
queued backup/index services running; status details appear only when opened.

`backup.sources = ["/"]` is supported only with `one_file_system = true`. This
captures one filesystem, not a disk image: every important partition, mount or
Btrfs subvolume must still be an explicit source. Runtime filesystems, Boxup
state/staging and recursive recovery paths remain excluded. See
[Remote And Quickshell](docs/QUICKSHELL.md) for multi-host setup.

## Docker Hosts

Docker support is disabled by default. When enabled, Boxup can stage selected
bind mounts and volumes, create PostgreSQL logical dumps, and stop configured
containers or services for a final `rsync -aHAXS` copy.

Audit every persistent mount and database before enabling it. Boxup excludes a
mount from the ordinary backup only after that exact source was staged
successfully. Other databases need their own tested consistency procedure.

Start with `examples/ubuntu-docker-vps.toml` and verify the result with:

```sh
pkexec /usr/bin/boxup --config /etc/boxup/HOST.toml audit docker --json
```

## Safety Model

- Secrets stay in root-only files and are not passed in command arguments.
- Borg, SSH, rsync, Docker, curl, and systemctl run without a shell.
- Restore paths are validated against live repository data and protected paths.
- Copy restores refuse non-empty destinations and symlink traversal.
- In-place restores keep every previous version for undo and never delete it
  automatically.
- Passwordless restores are confined to the caller's own home and own files and
  never grant setuid/setgid bits or file capabilities.
- Suggested follow-up actions are never run by Boxup or its privileged helpers.
- Repository initialization refuses existing or ambiguous targets.
- Routine backup keys can be append-only; maintenance keys are separate.
- Packages install immutable files only and never enable services automatically.

Detailed operational constraints are in [AGENTS.md](AGENTS.md), adopting or
recovering a machine is in [docs/ADOPTION.md](docs/ADOPTION.md), recovery behavior
is documented in [docs/RESTORE.md](docs/RESTORE.md), and security reports follow
[SECURITY.md](SECURITY.md).

Project: `https://github.com/Xclipsen/boxup`.
