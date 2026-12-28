# Repository Safety Rules

- Keep build trees and isolated package-review copies on disk, not a tmpfs such
  as `/tmp`. Packaging and source-archive verification scripts default to
  `${XDG_CACHE_HOME:-$HOME/.cache}/boxup/build-tmp`; use `BOXUP_BUILD_TMPDIR` to
  override that directory. Remove only temporary trees created by your own run,
  and preserve uncommitted review changes before cleaning up older worktrees.
- Read `README.md`, `docs/RESTORE.md`, and the relevant implementation before
  changing behavior. Keep documentation aligned with user-visible changes.
- Never run Borg against a non-temporary repository while developing or testing.
- Never initialize, prune, compact, unlock, delete, or rewrite a real repository
  without explicit authorization for that exact target and operation.
- Never access remote hosts or reuse existing backup configuration, credentials,
  repositories, state, or recovery files during development tests.
- Tests must run without network and root. A real-Borg test may use only a fresh
  `tempfile` repository and must skip when Borg 1.4 is unavailable.
- Never place a passphrase, private key, webhook URL, or container environment in
  argv, config examples, fixtures, logs, snapshots, or assertion messages.
- Preserve the shell-free Borg/SSH/curl/docker/rsync execution model.
- The SQLite index is untrusted for restore, prune, compact, check, initialization,
  or any destructive decision.
- Keep restore default-deny: live snapshot validation, normalized literal paths,
  protected-path denial, limits, special-file checks, isolated staging, no
  overwrite by default, explicit confirmation for original-path replacement,
  and no symlink traversal.
- Root-helper operations must stay fixed and profiles must remain constrained to
  canonical, root-owned, non-writable `/etc/boxup/*.toml` files.
- Packaging may install immutable `/usr` files only. Setup, credentials, state,
  repositories, and timer enablement remain separate explicit actions.
- Source archives must contain only the reviewed tracked allowlist and vendored
  dependencies. Never package local profiles, operations notes, credentials,
  databases, recovery material, or unexpected worktree files.
- Do not claim application consistency without a tested application-aware dump or
  quiesce procedure and a successful restore rehearsal.

# Build And Test

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked                 # not as root, see Live Deployments
# after changes to packaging/, scripts/ or the list of shipped files:
sh scripts/prepare-arch-package.sh && sh scripts/verify-packaging.sh
sh scripts/verify-source-archive.sh
```

`prepare-arch-package.sh` rewrites the checksum in `packaging/arch/PKGBUILD`;
leave that change out of a pull request. Rust 1.85 is the oldest supported version
(`Cargo.toml`). CI repeats all of this and builds the Arch and Ubuntu packages. A
new shipped file goes into `scripts/make-source-archive.sh`,
`packaging/arch/PKGBUILD` and `packaging/debian/debian/rules`.

# Code Map

- `src/bin/boxup.rs`: the CLI. `boxup-root.rs`: the fixed root helper.
  `boxup-session.rs` and `boxup-remote.rs`: the brokers for the desktop plugin
  (`src/broker/`, protocol in `docs/PROTOCOL.md`).
- `src/config.rs`: the profile. `src/borg.rs` and `src/backend.rs`: running Borg.
  `src/jobs.rs`: backup, maintenance, checks and the lock.
- `src/restore/`: live-validated restores and undo. `src/items/`: restore items.
  `src/index/`: the SQLite browsing cache. `src/recovery.rs`, `src/rehearsal.rs`:
  recovery bundles and restore rehearsals.
- `packaging/`: Arch, Debian, systemd and polkit files. `scripts/setup-*.sh` are
  installed as root helpers in `/usr/lib/boxup`.

# New Machines And Recovery

Before installing Boxup on another machine, reconnecting an existing repository or
restoring into a fresh system, follow `docs/ADOPTION.md`, including its questions
to the user. Never run `boxup init` for an existing repository.

# Live Deployments

Boxup is used in production by its author on several hosts. Treat those
repositories and credentials as real: the development and test rules above apply
unchanged. Hosts, repository locations, schedules, recovery-bundle locations and
the manual prune procedure are documented only in the author's private
infrastructure repository, never in this public repository. Update that
documentation in the same change when a live profile, key or schedule changes.

- Live hosts keep only append-only routine keys; prune and compact are deliberate
  manual operations with a separately stored maintenance key.
- Deploy a new release only from merged `main`: build the package, install it
  with `apt-get install ./dist/boxup_VERSION-1_amd64.deb`, then run
  `boxup --config /etc/boxup/HOST.toml doctor` and check the next scheduled run.
- `dpkg-buildpackage` runs `cargo test`; two restore tests fail when executed as
  root. Build as root with `DEB_BUILD_OPTIONS=nocheck` only after running the
  test suite as an unprivileged user (for example `setpriv --reuid=nobody`) on an
  extracted copy of `dist/boxup-VERSION.tar.gz`.
- Do not list `/boot/efi` (or any mount point below another source) as a second
  source: Borg then stores the mount-point directory twice and Boxup refuses to
  index or restore that archive. Acknowledge such gaps with a literal exclude.
