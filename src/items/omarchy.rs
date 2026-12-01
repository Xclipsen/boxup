//! Omarchy plugins and themes.
//!
//! A plugin item restores `~/.config/omarchy/plugins/ID`. A linked plugin
//! also restores its link target when that target is an archived folder in
//! the home folder; targets elsewhere belong to a package and only the link
//! is restored. The archived `shell.json` is read (bounded, live-validated)
//! only to suggest re-enabling the plugin where it was; it is never part of
//! a plugin item, so other plugins and bar settings stay untouched.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, SFlag, fstatat};
use serde_json::Value;

use super::{
    CachedTree, ItemContext, ItemKind, ItemNote, ItemSummary, NotInSnapshot, PostAction,
    Resolution, argv, check_protected, child_name, validate_item_name,
};
use crate::backend::Backend;
use crate::config::Config;
use crate::domain::{ArchiveItem, FileType, Snapshot};
use crate::restore::archived::list_selected;
use crate::restore::replace::parse_mode;
use crate::restore::{
    ArchivedFile, archive_path_matches, ensure_not_denied, read_archived_files,
    validate_archive_path,
};

/// Read limit of the archived `shell.json`.
pub const SHELL_JSON_MAX_BYTES: u64 = 256 * 1024;
const MANIFEST_MAX_BYTES: u64 = 64 * 1024;
const PLUGINS_DIR: &str = ".config/omarchy/plugins";
const THEMES_DIR: &str = ".config/omarchy/themes";
const BACKGROUNDS_DIR: &str = ".config/omarchy/backgrounds";
const SHELL_JSON: &str = ".config/omarchy/shell.json";
/// Bar sections in the order Omarchy draws them.
const BAR_SECTIONS: [&str; 6] = [
    "left",
    "centerBegin",
    "center",
    "centerEnd",
    "right",
    "tray",
];
const MAX_LAYOUT_ENTRIES: usize = 1_000;
const MAX_REPOSITORY_DEPTH: usize = 32;
const MAX_MANIFEST_NAME_CHARS: usize = 80;

pub(super) fn discover_plugins(
    cache: &mut CachedTree<'_>,
    context: &ItemContext,
) -> Result<Vec<ItemSummary>> {
    let directory = context.home_path(PLUGINS_DIR);
    let mut items = Vec::new();
    for entry in cache.children(&directory)? {
        let Some(name) = cached_item_name(&directory, entry) else {
            continue;
        };
        items.push(ItemSummary {
            id: format!("omarchy-plugin:{name}"),
            kind: ItemKind::OmarchyPlugin,
            label: name.to_owned(),
            description: "Omarchy shell plugin".into(),
            paths: vec![entry.path.clone()],
            present_paths: 1,
            notes: cached_link_notes(entry, context.home_prefix()),
            requires_closed: Vec::new(),
        });
    }
    items.sort_by(|left, right| left.label.cmp(&right.label));
    Ok(items)
}

pub(super) fn discover_themes(
    cache: &mut CachedTree<'_>,
    context: &ItemContext,
) -> Result<Vec<ItemSummary>> {
    let directory = context.home_path(THEMES_DIR);
    let themes: Vec<ArchiveItem> = cache
        .children(&directory)?
        .iter()
        .filter(|entry| cached_item_name(&directory, entry).is_some())
        .cloned()
        .collect();
    let mut items = Vec::with_capacity(themes.len());
    for entry in themes {
        let Some(name) = cached_item_name(&directory, &entry) else {
            continue;
        };
        let backgrounds = context.home_path(&format!("{BACKGROUNDS_DIR}/{name}"));
        let mut paths = vec![entry.path.clone()];
        if cache.get(&backgrounds)?.is_some() {
            paths.push(backgrounds);
        }
        items.push(ItemSummary {
            id: format!("omarchy-theme:{name}"),
            kind: ItemKind::OmarchyTheme,
            label: name.to_owned(),
            description: "Omarchy theme".into(),
            present_paths: paths.len(),
            paths,
            notes: cached_link_notes(&entry, context.home_prefix()),
            requires_closed: Vec::new(),
        });
    }
    items.sort_by(|left, right| left.label.cmp(&right.label));
    Ok(items)
}

/// A folder or link directly below `directory` with a valid item name.
fn cached_item_name<'e>(directory: &str, entry: &'e ArchiveItem) -> Option<&'e str> {
    let name = child_name(directory, &entry.path)?;
    (matches!(entry.kind, FileType::Directory | FileType::Symlink)
        && validate_item_name("item", name).is_ok())
    .then_some(name)
}

fn cached_link_notes(entry: &ArchiveItem, home_prefix: &str) -> Vec<ItemNote> {
    if entry.kind != FileType::Symlink {
        return Vec::new();
    }
    let target = entry.link_target.as_deref().unwrap_or_default();
    let note = match classify_link(&entry.path, target, home_prefix) {
        LinkTarget::Home(resolved) => ItemNote::info(
            "link_target",
            format!(
                "Links to /{resolved}; that folder is restored too when the snapshot contains it."
            ),
        ),
        LinkTarget::Outside(resolved) => ItemNote::info(
            "link_target_outside_home",
            format!("Links to /{resolved} outside the home folder; only the link is restored."),
        ),
        LinkTarget::Invalid => ItemNote::warning(
            "link_target_unresolvable",
            "The link target cannot be resolved safely; only the link is restored.",
        ),
    };
    vec![note.at(&entry.path)]
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LinkTarget {
    /// Archive path strictly inside the home folder.
    Home(String),
    /// Archive path outside the home folder, e.g. below `/opt`.
    Outside(String),
    /// Empty, escaping, self-referential or otherwise unusable.
    Invalid,
}

/// Resolve a symlink target lexically relative to the archived link.
pub(super) fn classify_link(link: &str, target: &str, home_prefix: &str) -> LinkTarget {
    let Some(resolved) = resolve_lexically(link, target) else {
        return LinkTarget::Invalid;
    };
    if archive_path_matches(link, &resolved) {
        // The target is the link itself or one of its ancestors.
        return LinkTarget::Invalid;
    }
    if resolved != home_prefix && archive_path_matches(&resolved, home_prefix) {
        LinkTarget::Home(resolved)
    } else {
        LinkTarget::Outside(resolved)
    }
}

fn resolve_lexically(link: &str, target: &str) -> Option<String> {
    if target.is_empty()
        || target.len() > super::catalog::MAX_ITEM_PATH_BYTES
        || target.chars().any(char::is_control)
    {
        return None;
    }
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        let mut parts: Vec<&str> = link.split('/').collect();
        parts.pop();
        parts
    };
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    let resolved = parts.join("/");
    validate_archive_path(&resolved).ok()?;
    Some(resolved)
}

/// The target and its ancestors strictly below the home folder.
fn repository_chain(target: &str, home_prefix: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = target;
    while current != home_prefix
        && archive_path_matches(current, home_prefix)
        && chain.len() < MAX_REPOSITORY_DEPTH
    {
        chain.push(current.to_owned());
        match current.rsplit_once('/') {
            Some((parent, _)) => current = parent,
            None => break,
        }
    }
    chain
}

enum ManifestSource {
    None,
    /// An archived `manifest.json`.
    Archived(String),
    /// A manifest of an installed package outside the home folder.
    Live(String),
}

#[derive(Default)]
struct FollowedLink {
    include: Option<String>,
    notes: Vec<ItemNote>,
    manifest: Option<ManifestSource>,
    install: Option<PostAction>,
}

/// Inspect the target of an archived item link. Folders inside the home
/// folder are added when archived; anything else only gets notes.
/// Live checks run as root but disclose only what the bound home's owner
/// could inspect itself (see [`visible_entry`]).
async fn follow_link<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &Snapshot,
    link: &str,
    target: &str,
    context: &ItemContext,
    detect_repository: bool,
) -> Result<FollowedLink> {
    let home_prefix = context.home_prefix();
    let viewer = context.viewer();
    let mut followed = FollowedLink::default();
    match classify_link(link, target, home_prefix) {
        LinkTarget::Invalid => followed.notes.push(
            ItemNote::warning(
                "link_target_unresolvable",
                "The link target cannot be resolved safely; only the link is restored.",
            )
            .at(link),
        ),
        LinkTarget::Outside(resolved) => {
            let absolute = format!("/{resolved}");
            followed.notes.push(
                ItemNote::info(
                    "link_target_outside_home",
                    format!(
                        "Links to {absolute} outside the home folder, which usually belongs to \
                         an installed package. Only the link is restored."
                    ),
                )
                .at(link),
            );
            // Hidden targets get neither a note nor a guess; the manifest
            // reader discloses only public files itself.
            if visible_entry(Path::new(&absolute), viewer) != LiveEntry::Absent {
                followed.manifest = Some(ManifestSource::Live(format!("{absolute}/manifest.json")));
            } else {
                followed.notes.push(
                    ItemNote::warning(
                        "link_target_missing",
                        format!(
                            "{absolute} does not exist on this system. Install the package that \
                             provides it; until then the restored link is broken."
                        ),
                    )
                    .at(link),
                );
            }
        }
        LinkTarget::Home(resolved) => {
            if check_protected(config, &resolved).is_err() {
                followed.notes.push(
                    ItemNote::warning(
                        "protected_path",
                        "The link target is protected by the Boxup profile; only the link is restored.",
                    )
                    .at(&resolved),
                );
                return Ok(followed);
            }
            let chain = if detect_repository {
                repository_chain(&resolved, home_prefix)
            } else {
                Vec::new()
            };
            let mut probes = vec![format!("{resolved}/manifest.json")];
            for candidate in &chain {
                probes.push(format!("{candidate}/.git/HEAD"));
                probes.push(format!("{candidate}/install"));
            }
            probes.retain(|probe| {
                validate_archive_path(probe).is_ok()
                    && ensure_not_denied(config, probe, true).is_ok()
            });
            let listed = list_selected(backend, &snapshot.name, &probes).await?;
            let Some(entry) = listed.get(&resolved) else {
                followed.notes.push(
                    ItemNote::warning(
                        "link_target_not_archived",
                        format!(
                            "The link target /{resolved} is not in the snapshot; only the link is restored."
                        ),
                    )
                    .at(link),
                );
                if visible_entry(Path::new(&format!("/{resolved}")), viewer) == LiveEntry::Absent {
                    followed.notes.push(
                        ItemNote::warning(
                            "link_target_missing",
                            format!("/{resolved} does not exist on this system either."),
                        )
                        .at(link),
                    );
                }
                return Ok(followed);
            };
            followed.include = Some(resolved.clone());
            followed.notes.push(
                ItemNote::info(
                    "link_target_included",
                    format!("The linked /{resolved} is restored as well."),
                )
                .at(&resolved),
            );
            match entry.kind {
                FileType::Directory => {
                    followed.manifest =
                        Some(ManifestSource::Archived(format!("{resolved}/manifest.json")));
                }
                FileType::Symlink => followed.notes.push(
                    ItemNote::info(
                        "link_chain",
                        "The link target is itself a link; it is restored as a link and not followed further.",
                    )
                    .at(&resolved),
                ),
                _ => {}
            }
            if let Some(repository) = chain
                .iter()
                .find(|candidate| listed.contains_key(&format!("{candidate}/.git")))
            {
                followed.notes.push(
                    ItemNote::info(
                        "git_working_tree",
                        format!(
                            "/{resolved} belongs to the Git repository /{repository}; restoring it \
                             changes that working tree, not the repository history."
                        ),
                    )
                    .at(&resolved),
                );
                let install = format!("{repository}/install");
                if listed.get(&install).is_some_and(archived_executable) {
                    let absolute = format!("/{install}");
                    if live_executable(Path::new(&absolute), viewer) {
                        followed.install = Some(PostAction::RunInstallScript {
                            description: format!(
                                "Run the install script of /{repository}. It sets up the plugins \
                                 of that repository and may also link and enable other plugins."
                            ),
                            argv: vec![absolute.clone()],
                            path: absolute,
                            repository: format!("/{repository}"),
                        });
                    } else {
                        followed.notes.push(
                            ItemNote::info(
                                "install_script_unavailable",
                                format!(
                                    "The repository's install script is in the snapshot but not on \
                                     this system. Restore the item path:{repository} first to run it."
                                ),
                            )
                            .at(&install),
                        );
                    }
                }
            }
        }
    }
    Ok(followed)
}

fn archived_executable(item: &ArchiveItem) -> bool {
    item.kind == FileType::File
        && item
            .mode
            .as_deref()
            .and_then(parse_mode)
            .is_some_and(|mode| mode & 0o100 != 0)
}

fn live_executable(path: &Path, viewer: Option<Viewer<'_>>) -> bool {
    matches!(
        visible_entry(path, viewer),
        LiveEntry::Present { regular: true, mode } if mode & 0o100 != 0
    )
}

/// What a live lookup may disclose to the bound user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LiveEntry {
    /// Nothing exists at the path.
    Absent,
    /// A non-link entry exists; `mode` holds its permission bits.
    Present { regular: bool, mode: u32 },
    /// Behind a link, a directory the viewer may not search, or not
    /// inspectable: existence is not disclosed.
    Unknown,
}

/// The user on whose behalf a live lookup discloses existence.
#[derive(Debug, Clone, Copy)]
pub(super) struct Viewer<'a> {
    pub uid: u32,
    /// Primary and supplementary group IDs; `None` when unknown.
    pub groups: Option<&'a [u32]>,
}

/// Look up an absolute `path` without following links, on behalf of
/// `viewer`. Every directory on the way must be a real directory that
/// `viewer`, or without one everyone, may search (see [`searchable_by`]).
/// Otherwise the result is [`LiveEntry::Unknown`], so a root broker does not
/// reveal whether, for example, a path below `/root` exists. A link as the
/// last component is also `Unknown`, because whether it resolves would need
/// following it.
pub(super) fn visible_entry(path: &Path, viewer: Option<Viewer<'_>>) -> LiveEntry {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => names.push(name),
            _ => return LiveEntry::Unknown,
        }
    }
    let Some((last, parents)) = names.split_last() else {
        return LiveEntry::Unknown;
    };
    if !path.is_absolute() {
        return LiveEntry::Unknown;
    }
    let Ok(mut directory) = File::open("/") else {
        return LiveEntry::Unknown;
    };
    for name in parents {
        if !searchable_by(&directory, viewer) {
            return LiveEntry::Unknown;
        }
        match fstatat(&directory, *name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => match SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT {
                SFlag::S_IFDIR => {}
                SFlag::S_IFLNK => return LiveEntry::Unknown,
                // Below a non-directory nothing can exist.
                _ => return LiveEntry::Absent,
            },
            Err(Errno::ENOENT) => return LiveEntry::Absent,
            Err(_) => return LiveEntry::Unknown,
        }
        directory = match openat(
            &directory,
            *name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(child) => File::from(child),
            Err(_) => return LiveEntry::Unknown,
        };
    }
    if !searchable_by(&directory, viewer) {
        return LiveEntry::Unknown;
    }
    match fstatat(&directory, *last, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => match SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT {
            SFlag::S_IFLNK => LiveEntry::Unknown,
            kind => LiveEntry::Present {
                regular: kind == SFlag::S_IFREG,
                mode: stat.st_mode & 0o7777,
            },
        },
        Err(Errno::ENOENT | Errno::ENOTDIR) => LiveEntry::Absent,
        Err(_) => LiveEntry::Unknown,
    }
}

/// Whether `viewer` (or, without one, everyone) may search `directory`, from
/// the permission class the kernel would apply: owner bits for its owner,
/// group bits when the directory's group is one of the viewer's groups,
/// other bits otherwise. When the viewer's groups are unknown, or for
/// everyone, both the group and the other class must allow it. An access
/// ACL can grant or deny named users and groups individually, so any
/// directory with one is not searchable for anyone but its owner (whose
/// class an ACL never changes); this fails closed.
pub(super) fn searchable_by(directory: &File, viewer: Option<Viewer<'_>>) -> bool {
    let Ok(metadata) = directory.metadata() else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }
    let mode = metadata.mode();
    if viewer.is_some_and(|viewer| viewer.uid == metadata.uid()) {
        return mode & 0o100 != 0;
    }
    if has_access_acl(directory) {
        return false;
    }
    match viewer.and_then(|viewer| viewer.groups) {
        Some(groups) if groups.contains(&metadata.gid()) => mode & 0o010 != 0,
        Some(_) => mode & 0o001 != 0,
        None => mode & 0o011 == 0o011,
    }
}

/// Whether `file` has a POSIX access ACL. Errors other than "no ACL" or
/// "not supported" count as an ACL, so callers fail closed.
pub(super) fn has_access_acl(file: &File) -> bool {
    // SAFETY: a size query with a null buffer of length zero only reads the
    // valid descriptor and the NUL-terminated name.
    let size = unsafe {
        libc::fgetxattr(
            std::os::fd::AsRawFd::as_raw_fd(file),
            c"system.posix_acl_access".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    size >= 0 || !matches!(Errno::last(), Errno::ENODATA | Errno::EOPNOTSUPP)
}

struct PluginManifest {
    id: Option<String>,
    name: Option<String>,
}

fn parse_manifest(bytes: &[u8]) -> Option<PluginManifest> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let object = value.as_object()?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| validate_item_name("plugin ID", id).is_ok())
        .map(str::to_owned);
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && name.chars().count() <= MAX_MANIFEST_NAME_CHARS
                && !name.chars().any(char::is_control)
        })
        .map(str::to_owned);
    Some(PluginManifest { id, name })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Placement {
    /// A bar widget at `index` within `section`, with `settings` extra keys.
    Bar {
        id: String,
        section: &'static str,
        index: usize,
        settings: usize,
    },
    /// A non-widget plugin listed under `plugins[]`.
    Plugin { id: String },
    /// A full bar replacement selected by `bar.id`.
    FullBar { id: String },
}

/// Find where the archived shell configuration enables any of `ids`.
/// `Err` means the document is not usable; `Ok(None)` means not enabled.
fn shell_placement(bytes: &[u8], ids: &[&str]) -> Result<Option<Placement>, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "it is not valid JSON")?;
    let root = value
        .as_object()
        .ok_or("it does not contain a settings object")?;
    let entry_id = |entry: &Value| -> Option<String> {
        let id = match entry {
            Value::String(id) => id.as_str(),
            Value::Object(object) => object.get("id")?.as_str()?,
            _ => return None,
        };
        ids.contains(&id).then(|| id.to_owned())
    };
    let bar = root.get("bar").and_then(Value::as_object);
    if let Some(layout) = bar
        .and_then(|bar| bar.get("layout"))
        .and_then(Value::as_object)
    {
        for section in BAR_SECTIONS {
            let Some(entries) = layout.get(section).and_then(Value::as_array) else {
                continue;
            };
            for (index, entry) in entries.iter().take(MAX_LAYOUT_ENTRIES).enumerate() {
                if let Some(id) = entry_id(entry) {
                    let settings = entry
                        .as_object()
                        .map_or(0, |object| object.keys().filter(|key| *key != "id").count());
                    return Ok(Some(Placement::Bar {
                        id,
                        section,
                        index,
                        settings,
                    }));
                }
            }
        }
    }
    if let Some(plugins) = root.get("plugins").and_then(Value::as_array) {
        if let Some(id) = plugins
            .iter()
            .take(MAX_LAYOUT_ENTRIES)
            .find_map(|entry| entry.as_object().and(entry_id(entry)))
        {
            return Ok(Some(Placement::Plugin { id }));
        }
    }
    if let Some(id) = bar
        .and_then(|bar| bar.get("id"))
        .and_then(Value::as_str)
        .filter(|id| ids.contains(id))
    {
        return Ok(Some(Placement::FullBar { id: id.to_owned() }));
    }
    Ok(None)
}

fn enable_action(placement: &Placement) -> Option<PostAction> {
    let (id, section, index) = match placement {
        Placement::Bar {
            id, section, index, ..
        } => (id, Some(*section), Some(*index)),
        Placement::Plugin { id } | Placement::FullBar { id } => (id, None, None),
    };
    validate_item_name("plugin ID", id).ok()?;
    let mut command = argv(&["omarchy", "plugin", "enable", id]);
    let description = match (section, index) {
        (Some(section), Some(index)) => {
            command.extend([section.to_owned(), "--index".to_owned(), index.to_string()]);
            format!(
                "Enable {id} in the {section} bar section at position {index}, as in the snapshot."
            )
        }
        _ => format!("Enable {id}, as in the snapshot."),
    };
    Some(PostAction::OmarchyPluginEnable {
        description,
        argv: command,
        plugin: id.clone(),
        section: section.map(str::to_owned),
        index,
    })
}

pub(super) async fn resolve_plugin<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &Snapshot,
    name: &str,
    context: &ItemContext,
) -> Result<Resolution> {
    let plugin = context.home_path(&format!("{PLUGINS_DIR}/{name}"));
    check_protected(config, &plugin)?;
    let listed = list_selected(backend, &snapshot.name, std::slice::from_ref(&plugin)).await?;
    let entry = listed
        .get(&plugin)
        .context(NotInSnapshot("this Omarchy plugin"))?;
    let mut paths = vec![plugin.clone()];
    let mut notes = Vec::new();
    let mut post_actions = Vec::new();
    let mut manifest = ManifestSource::None;
    match entry.kind {
        FileType::Directory => {
            manifest = ManifestSource::Archived(format!("{plugin}/manifest.json"))
        }
        FileType::Symlink => {
            let target = entry.link_target.as_deref().unwrap_or_default();
            let followed =
                follow_link(backend, config, snapshot, &plugin, target, context, true).await?;
            paths.extend(followed.include);
            notes.extend(followed.notes);
            post_actions.extend(followed.install);
            if let Some(source) = followed.manifest {
                manifest = source;
            }
        }
        _ => notes.push(
            ItemNote::warning(
                "unexpected_type",
                "The archived plugin is neither a folder nor a link; it is restored as archived.",
            )
            .at(&plugin),
        ),
    }

    let shell = context.home_path(SHELL_JSON);
    let mut reads = vec![shell.clone()];
    if let ManifestSource::Archived(path) = &manifest {
        reads.push(path.clone());
    }
    let files = match read_archived_files(
        backend,
        config,
        &snapshot.name,
        &reads,
        SHELL_JSON_MAX_BYTES,
    )
    .await
    {
        Ok(files) => Some(files),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "could not read archived Omarchy settings");
            None
        }
    };
    let shell_file = files.as_ref().and_then(|files| files.first());
    let parsed_manifest = match &manifest {
        ManifestSource::Archived(_) => match files.as_ref().and_then(|files| files.get(1)) {
            Some(ArchivedFile::Content(bytes)) => parse_manifest(bytes),
            _ => None,
        },
        ManifestSource::Live(path) => read_public_file(Path::new(path), MANIFEST_MAX_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| parse_manifest(&bytes)),
        ManifestSource::None => None,
    };
    let manifest_id = parsed_manifest
        .as_ref()
        .and_then(|manifest| manifest.id.clone());
    match &manifest_id {
        Some(id) if id != name => notes.push(ItemNote::info(
            "plugin_id",
            format!("The plugin's manifest ID is {id}."),
        )),
        Some(_) => {}
        None => notes.push(ItemNote::info(
            "plugin_id_unverified",
            "The plugin manifest is unavailable, so the folder name is used as the plugin ID.",
        )),
    }
    let mut ids = vec![name];
    if let Some(id) = manifest_id.as_deref().filter(|id| *id != name) {
        ids.insert(0, id);
    }

    post_actions.push(PostAction::OmarchyPluginRescan {
        description: "Rescan Omarchy shell plugins so the restored plugin code is loaded.".into(),
        argv: argv(&["omarchy-shell", "shell", "rescanPlugins"]),
    });
    let unreadable = |reason: &str| {
        ItemNote::warning(
            "shell_config_unreadable",
            format!(
                "The archived shell.json could not be used because {reason}; enable the plugin \
                 manually if needed."
            ),
        )
        .at(&shell)
    };
    match shell_file {
        None => notes.push(unreadable("reading it from the snapshot failed")),
        Some(ArchivedFile::Absent) => notes.push(ItemNote::info(
            "shell_config_missing",
            "The snapshot has no shell.json, so the plugin's enabled state is unknown.",
        )),
        Some(ArchivedFile::Refused(_)) => {
            notes.push(unreadable("it is not a regular file within the size limit"))
        }
        Some(ArchivedFile::Content(bytes)) => match shell_placement(bytes, &ids) {
            Err(reason) => notes.push(unreadable(reason)),
            Ok(None) => notes.push(ItemNote::info(
                "plugin_not_enabled",
                "The plugin was not enabled in the snapshot.",
            )),
            Ok(Some(placement)) => {
                if let Placement::Bar {
                    settings: settings @ 1..,
                    ..
                } = &placement
                {
                    notes.push(ItemNote::info(
                        "widget_settings",
                        format!(
                            "The archived bar entry has {settings} widget setting(s) that are \
                             not reapplied; shell.json is never replaced by a plugin item."
                        ),
                    ));
                }
                post_actions.extend(enable_action(&placement));
            }
        },
    }

    let description = match parsed_manifest.and_then(|manifest| manifest.name) {
        Some(display) => format!("Omarchy shell plugin \u{201c}{display}\u{201d}"),
        None => "Omarchy shell plugin".to_owned(),
    };
    Ok(Resolution {
        kind: ItemKind::OmarchyPlugin,
        label: name.to_owned(),
        description,
        paths,
        missing_paths: Vec::new(),
        notes,
        post_actions,
        requires_closed: Vec::new(),
    })
}

pub(super) async fn resolve_theme<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &Snapshot,
    name: &str,
    context: &ItemContext,
) -> Result<Resolution> {
    let theme = context.home_path(&format!("{THEMES_DIR}/{name}"));
    let backgrounds = context.home_path(&format!("{BACKGROUNDS_DIR}/{name}"));
    check_protected(config, &theme)?;
    let mut selection = vec![theme.clone()];
    if check_protected(config, &backgrounds).is_ok() {
        selection.push(backgrounds.clone());
    }
    let listed = list_selected(backend, &snapshot.name, &selection).await?;
    let entry = listed
        .get(&theme)
        .context(NotInSnapshot("this Omarchy theme"))?;
    let mut paths = vec![theme.clone()];
    let mut notes = Vec::new();
    if entry.kind == FileType::Symlink {
        let target = entry.link_target.as_deref().unwrap_or_default();
        let followed =
            follow_link(backend, config, snapshot, &theme, target, context, false).await?;
        paths.extend(followed.include);
        notes.extend(followed.notes);
    }
    let mut missing_paths = Vec::new();
    if listed.contains_key(&backgrounds) {
        paths.push(backgrounds);
    } else {
        missing_paths.push(backgrounds);
    }
    let mut post_actions = Vec::new();
    if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        notes.push(ItemNote::info(
            "theme_name",
            "Omarchy selects themes by lower-case name; apply this theme from the theme menu.",
        ));
    } else {
        post_actions.push(PostAction::OmarchyThemeSet {
            description: format!("Optionally switch the desktop to the restored theme {name}."),
            argv: argv(&["omarchy", "theme", "set", name]),
            theme: name.to_owned(),
        });
    }
    Ok(Resolution {
        kind: ItemKind::OmarchyTheme,
        label: name.to_owned(),
        description: "Omarchy theme".into(),
        paths,
        missing_paths,
        notes,
        post_actions,
        requires_closed: Vec::new(),
    })
}

/// Read a small regular file that every local user may read, such as the
/// manifest of a plugin installed by a package. Each directory is opened
/// relative to its parent without following links and must be searchable by
/// everyone ([`searchable_by`] without a viewer); the file must be readable
/// by its group and others and carry no ACL. This keeps a privileged caller
/// from disclosing data an unprivileged user could not read. Returns `None`
/// when the file is absent or not public.
pub(super) fn read_public_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    let canonical = match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let parent = canonical.parent().context("public file has no parent")?;
    let name = canonical.file_name().context("public file has no name")?;
    let mut directory = File::open("/")?;
    if !searchable_by(&directory, None) {
        return Ok(None);
    }
    for component in parent.components() {
        let Component::Normal(component) = component else {
            continue;
        };
        let child = match openat(
            &directory,
            component,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(child) => File::from(child),
            Err(Errno::ENOENT | Errno::ELOOP | Errno::ENOTDIR | Errno::EACCES) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !searchable_by(&child, None) {
            return Ok(None);
        }
        directory = child;
    }
    let stat = match fstatat(&directory, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
        return Ok(None);
    }
    let file = match openat(
        &directory,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(Errno::ENOENT | Errno::ELOOP | Errno::EACCES) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o044 != 0o044
        || has_access_acl(&file)
        || metadata.len() > max_bytes
    {
        return Ok(None);
    }
    let mut content = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut content)?;
    Ok((content.len() as u64 <= max_bytes).then_some(content))
}
