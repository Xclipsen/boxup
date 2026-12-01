//! Restore items: named groups of literal archive paths plus typed follow-up
//! actions, for example one Omarchy plugin, a theme, the Hyprland
//! configuration, an application's settings or a single folder.
//!
//! Items never weaken restore validation:
//!
//! - Discovery ([`discover_cached`]) reads only the untrusted SQLite browse
//!   cache and produces suggestions for display.
//! - Resolution ([`resolve_live`]) lists the live archive and returns literal,
//!   normalized archive paths (no leading `/`, no patterns). Those paths must
//!   still pass the normal live-validated restore, for example
//!   [`crate::restore::restore_in_place`] via
//!   [`ResolvedItem::in_place_request`] or a copy restore.
//! - Follow-up actions are fixed argv suggestions. A desktop client may run
//!   them as the user after explicit confirmation; Boxup never runs them.
//!
//! Item IDs:
//!
//! - `path:ARCHIVE_PATH` — one literal archived file or folder;
//! - `omarchy-plugin:ID` — `~/.config/omarchy/plugins/ID`, plus a linked
//!   folder inside the home folder;
//! - `omarchy-theme:NAME` — `~/.config/omarchy/themes/NAME` and its
//!   user backgrounds;
//! - `omarchy:PART` — `hyprland`, `shell`, `hooks`, `extensions`, `branding`,
//!   `themed` or `backgrounds`;
//! - `app:NAME` — an entry of the built-in application catalog;
//! - `custom:NAME` — an entry of the user's `~/.config/boxup/items.toml`.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use crate::backend::Backend;
use crate::config::Config;
use crate::domain::{ArchiveItem, FileType, Snapshot};
use crate::index::Index;
use crate::restore::archived::{list_selected, live_snapshot};
use crate::restore::{
    HomeBinding, InPlaceRequest, RestoreScope, ensure_not_denied, ensure_target_not_denied,
    minimal_restore_paths, validate_archive_path,
};
use crate::ui::UI_INDEX_MAX_AGE;

mod catalog;
mod omarchy;
#[cfg(test)]
mod tests;

pub use catalog::{
    CUSTOM_ITEMS_FILE, MAX_CUSTOM_ITEMS_BYTES, load_custom_items, parse_custom_items,
};
pub use omarchy::SHELL_JSON_MAX_BYTES;

const MAX_ITEM_NAME_BYTES: usize = 128;
const MAX_PROCESS_NAME_BYTES: usize = 64;
/// Linux stores at most 15 bytes of a process name in `/proc/PID/comm`.
const COMM_BYTES: usize = 15;
const MAX_PROCESSES_SCANNED: usize = 1 << 16;
/// Upper bound of cached directory rows read by one discovery.
const MAX_CACHED_ROWS: usize = 200_000;
const CACHED_PAGE: usize = 1_000;
/// Item IDs written to restore records are bounded by the journal.
const MAX_RECORDED_ITEM_BYTES: usize = 256;

/// The item ID is malformed or names no known item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid or unknown item ID")]
pub struct InvalidItemId;

/// The live snapshot does not contain the item. Clients get a typed refusal
/// instead of a generic restore failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not in the snapshot")]
pub struct NotInSnapshot(pub &'static str);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Path,
    OmarchyPlugin,
    OmarchyTheme,
    OmarchyConfig,
    App,
    Custom,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoteLevel {
    Info,
    Warning,
}

/// A display note. `code` is stable for clients; `message` is English text.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ItemNote {
    pub level: NoteLevel,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl ItemNote {
    pub(crate) fn info(code: &str, message: impl Into<String>) -> Self {
        Self {
            level: NoteLevel::Info,
            code: code.to_owned(),
            message: message.into(),
            path: None,
        }
    }

    pub(crate) fn warning(code: &str, message: impl Into<String>) -> Self {
        Self {
            level: NoteLevel::Warning,
            ..Self::info(code, message)
        }
    }

    pub(crate) fn at(mut self, path: &str) -> Self {
        self.path = Some(path.to_owned());
        self
    }
}

/// A suggested follow-up step. Executable variants carry a fixed `argv` that
/// a desktop client may run as the user, without a shell, after explicit
/// confirmation. Boxup and its privileged helpers never run them.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PostAction {
    /// Run the install script at the root of the Git repository that
    /// contains a linked plugin.
    RunInstallScript {
        description: String,
        argv: Vec<String>,
        path: String,
        repository: String,
    },
    /// Make the Omarchy shell load restored plugin code.
    OmarchyPluginRescan {
        description: String,
        argv: Vec<String>,
    },
    /// Enable the plugin where the snapshot had it enabled.
    OmarchyPluginEnable {
        description: String,
        argv: Vec<String>,
        plugin: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        section: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        index: Option<usize>,
    },
    /// Optionally apply a restored theme.
    OmarchyThemeSet {
        description: String,
        argv: Vec<String>,
        theme: String,
    },
    HyprlandReload {
        description: String,
        argv: Vec<String>,
    },
    /// Advice only; there is nothing to execute.
    Hint { description: String },
}

impl PostAction {
    /// The fixed command line, or `None` for a hint.
    pub fn argv(&self) -> Option<&[String]> {
        match self {
            Self::RunInstallScript { argv, .. }
            | Self::OmarchyPluginRescan { argv, .. }
            | Self::OmarchyPluginEnable { argv, .. }
            | Self::OmarchyThemeSet { argv, .. }
            | Self::HyprlandReload { argv, .. } => Some(argv),
            Self::Hint { .. } => None,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            Self::RunInstallScript { description, .. }
            | Self::OmarchyPluginRescan { description, .. }
            | Self::OmarchyPluginEnable { description, .. }
            | Self::OmarchyThemeSet { description, .. }
            | Self::HyprlandReload { description, .. }
            | Self::Hint { description } => description,
        }
    }

    pub(crate) fn hyprland_reload() -> Self {
        Self::HyprlandReload {
            description: "Reload Hyprland to apply the restored configuration.".into(),
            argv: argv(&["hyprctl", "reload"]),
        }
    }
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

/// A catalog entry with fixed literal archive paths.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ItemDefinition {
    pub id: String,
    pub kind: ItemKind,
    pub label: String,
    pub description: String,
    pub paths: Vec<String>,
    pub requires_closed: Vec<String>,
    pub notes: Vec<ItemNote>,
    pub post_actions: Vec<PostAction>,
}

/// A cache-derived suggestion. Nothing in it is live-validated.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ItemSummary {
    pub id: String,
    pub kind: ItemKind,
    pub label: String,
    pub description: String,
    /// Candidate archive paths of the item.
    pub paths: Vec<String>,
    /// How many candidate paths the cached snapshot contains.
    pub present_paths: usize,
    pub notes: Vec<ItemNote>,
    pub requires_closed: Vec<String>,
}

/// An item resolved against the live archive. `paths` are literal archive
/// paths that still have to pass the normal live-validated restore.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolvedItem {
    pub id: String,
    pub kind: ItemKind,
    pub label: String,
    pub description: String,
    pub snapshot: String,
    pub snapshot_id: String,
    pub paths: Vec<String>,
    /// Candidate paths the live snapshot does not contain.
    pub missing_paths: Vec<String>,
    pub notes: Vec<ItemNote>,
    pub post_actions: Vec<PostAction>,
    /// Process names that should not run while the item is replaced.
    pub requires_closed: Vec<String>,
    /// The subset of `requires_closed` that is currently running.
    pub running_apps: Vec<String>,
}

impl ResolvedItem {
    /// The item ID as recorded in the restore journal, if it fits.
    pub fn recorded_id(&self) -> Option<String> {
        (self.id.len() <= MAX_RECORDED_ITEM_BYTES).then(|| self.id.clone())
    }

    /// Build the in-place restore request for this item. The restore repeats
    /// every live validation; the request only carries the literal paths.
    pub fn in_place_request(
        &self,
        scope: RestoreScope,
        home: Option<HomeBinding>,
        requested_by: u32,
        record_seed: Option<String>,
    ) -> InPlaceRequest {
        InPlaceRequest {
            snapshot: self.snapshot.clone(),
            paths: self.paths.clone(),
            scope,
            home,
            requested_by,
            record_seed,
            item: self.recorded_id(),
            remap: None,
            label: Some(self.label.clone()),
        }
    }
}

/// The primary and supplementary group IDs of `uid` from the user and group
/// databases, or `None` when they cannot be determined.
pub fn user_groups(uid: u32) -> Option<Vec<u32>> {
    use nix::unistd::{Uid, User, getgrouplist};
    let user = User::from_uid(Uid::from_raw(uid)).ok()??;
    let name = std::ffi::CString::new(user.name.as_bytes()).ok()?;
    let groups = getgrouplist(&name, user.gid).ok()?;
    Some(groups.into_iter().map(|group| group.as_raw()).collect())
}

/// Where items live and how running applications are detected.
#[derive(Debug, Clone)]
pub struct ItemContext {
    home_prefix: String,
    custom: Vec<ItemDefinition>,
    proc_root: PathBuf,
    process_owner: Option<u32>,
    /// The process owner's primary and supplementary groups, when known.
    viewer_groups: Option<Vec<u32>>,
}

impl ItemContext {
    /// `home_prefix` is the archive-relative home folder, e.g. `home/alice`
    /// (see [`HomeBinding::archive_prefix`]).
    pub fn new(home_prefix: &str) -> Result<Self> {
        validate_archive_path(home_prefix).context("invalid home archive prefix")?;
        Ok(Self {
            home_prefix: home_prefix.to_owned(),
            custom: Vec::new(),
            proc_root: PathBuf::from("/proc"),
            process_owner: None,
            viewer_groups: None,
        })
    }

    /// Add custom items parsed for the same home prefix.
    pub fn with_custom_items(mut self, items: Vec<ItemDefinition>) -> Result<Self> {
        ensure!(
            items.len() <= catalog::MAX_CUSTOM_ITEMS,
            "too many custom items"
        );
        let mut ids = BTreeSet::new();
        for item in &items {
            ensure!(item.kind == ItemKind::Custom, "not a custom item");
            let name = item
                .id
                .strip_prefix("custom:")
                .context("custom item ID must start with custom:")?;
            validate_item_name("custom item name", name)?;
            ensure!(ids.insert(item.id.clone()), "duplicate custom item");
            ensure!(
                item.post_actions.is_empty(),
                "custom items cannot define actions"
            );
            for path in &item.paths {
                validate_archive_path(path)?;
                ensure!(
                    path.strip_prefix(&self.home_prefix)
                        .is_some_and(|rest| rest.starts_with('/')),
                    "custom item path is outside the home folder"
                );
            }
            for process in &item.requires_closed {
                validate_process_name(process)?;
            }
        }
        self.custom = items;
        Ok(self)
    }

    /// Count only processes of this user as running. Live lookups disclose
    /// only what this user could inspect.
    pub fn with_process_owner(mut self, uid: u32) -> Self {
        self.process_owner = Some(uid);
        self
    }

    /// The process owner's primary and supplementary group IDs (see
    /// [`user_groups`]). Without them, live lookups through directories the
    /// user does not own require both group and other permission.
    pub fn with_viewer_groups(mut self, groups: Vec<u32>) -> Self {
        self.viewer_groups = Some(groups);
        self
    }

    fn viewer(&self) -> Option<omarchy::Viewer<'_>> {
        self.process_owner.map(|uid| omarchy::Viewer {
            uid,
            groups: self.viewer_groups.as_deref(),
        })
    }

    /// Scan another proc tree, for tests.
    pub fn with_proc_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.proc_root = root.into();
        self
    }

    pub fn home_prefix(&self) -> &str {
        &self.home_prefix
    }

    pub fn custom_items(&self) -> &[ItemDefinition] {
        &self.custom
    }

    fn home_path(&self, relative: &str) -> String {
        format!("{}/{relative}", self.home_prefix)
    }
}

/// Validate one ID component such as a plugin, theme, app or custom name:
/// ASCII letters, digits, `.`, `_` and `-`, starting with a letter or digit,
/// without `..` and at most 128 bytes. This also keeps names usable as argv
/// elements that cannot be mistaken for options.
pub fn validate_item_name(label: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= MAX_ITEM_NAME_BYTES,
        "invalid {label}"
    );
    ensure!(
        value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
        "{label} may contain only ASCII letters, digits, '.', '_' and '-'"
    );
    ensure!(
        value.as_bytes()[0].is_ascii_alphanumeric() && !value.contains(".."),
        "{label} must begin with a letter or digit and may not contain '..'"
    );
    Ok(())
}

pub(crate) fn validate_process_name(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= MAX_PROCESS_NAME_BYTES,
        "invalid process name"
    );
    ensure!(
        value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')),
        "process names may contain only ASCII letters, digits, '.', '_', '+' and '-'"
    );
    ensure!(
        value.as_bytes()[0].is_ascii_alphanumeric(),
        "process names must begin with a letter or digit"
    );
    Ok(())
}

enum ItemRef<'a> {
    Path(&'a str),
    OmarchyPlugin(&'a str),
    OmarchyTheme(&'a str),
    Definition(ItemDefinition),
}

fn parse_item_id<'a>(id: &'a str, context: &ItemContext) -> Result<ItemRef<'a>> {
    ensure!(
        id.len() <= catalog::MAX_ITEM_PATH_BYTES + 5,
        "item ID is too long"
    );
    ensure!(
        !id.chars().any(char::is_control),
        "item ID contains control characters"
    );
    let (prefix, value) = id.split_once(':').context("item ID has no type prefix")?;
    match prefix {
        "path" => {
            validate_archive_path(value).context("invalid item path")?;
            Ok(ItemRef::Path(value))
        }
        "omarchy-plugin" => {
            validate_item_name("Omarchy plugin ID", value)?;
            Ok(ItemRef::OmarchyPlugin(value))
        }
        "omarchy-theme" => {
            validate_item_name("Omarchy theme name", value)?;
            Ok(ItemRef::OmarchyTheme(value))
        }
        "omarchy" => {
            validate_item_name("Omarchy part", value)?;
            let spec = catalog::OMARCHY_PARTS
                .iter()
                .find(|spec| spec.name == value)
                .context("unknown Omarchy part")?;
            Ok(ItemRef::Definition(catalog::part_definition(
                spec,
                context.home_prefix(),
            )))
        }
        "app" => {
            validate_item_name("application name", value)?;
            let spec = catalog::APPS
                .iter()
                .find(|spec| spec.name == value)
                .context("unknown application")?;
            Ok(ItemRef::Definition(catalog::app_definition(
                spec,
                context.home_prefix(),
            )))
        }
        "custom" => {
            validate_item_name("custom item name", value)?;
            let definition = context
                .custom
                .iter()
                .find(|definition| definition.id == id)
                .context("unknown custom item")?;
            Ok(ItemRef::Definition(definition.clone()))
        }
        _ => bail!("unknown item type"),
    }
}

/// List restore items of a cached snapshot. Everything returned is derived
/// from the untrusted browse cache: plugins and themes come from bounded
/// directory listings, catalog items are listed when any of their paths is
/// cached, and custom items are always listed with their cached path count.
/// Generic folders are not enumerated.
pub fn discover_cached(
    index: &Index,
    repository_location: &str,
    snapshot: &str,
    context: &ItemContext,
) -> Result<Vec<ItemSummary>> {
    let mut cache = CachedTree::open(index, repository_location, snapshot)?;
    let mut items = omarchy::discover_plugins(&mut cache, context)?;
    items.extend(omarchy::discover_themes(&mut cache, context)?);
    for definition in catalog::builtin_definitions(context.home_prefix()) {
        let present_paths = cache.count_present(&definition.paths)?;
        if present_paths > 0 {
            items.push(summary(definition, present_paths));
        }
    }
    for definition in &context.custom {
        let present_paths = cache.count_present(&definition.paths)?;
        items.push(summary(definition.clone(), present_paths));
    }
    Ok(items)
}

fn summary(definition: ItemDefinition, present_paths: usize) -> ItemSummary {
    ItemSummary {
        id: definition.id,
        kind: definition.kind,
        label: definition.label,
        description: definition.description,
        paths: definition.paths,
        present_paths,
        notes: definition.notes,
        requires_closed: definition.requires_closed,
    }
}

/// Bounded read access to direct children of cached directories.
pub(crate) struct CachedTree<'a> {
    index: &'a Index,
    repository: &'a str,
    snapshot: &'a str,
    directories: HashMap<String, Vec<ArchiveItem>>,
    rows: usize,
}

impl<'a> CachedTree<'a> {
    fn open(index: &'a Index, repository: &'a str, snapshot: &'a str) -> Result<Self> {
        let snapshots = index.cached_snapshots(repository, UI_INDEX_MAX_AGE)?;
        ensure!(
            snapshots.iter().any(|candidate| candidate.name == snapshot),
            "snapshot is not in the browsing index"
        );
        Ok(Self {
            index,
            repository,
            snapshot,
            directories: HashMap::new(),
            rows: 0,
        })
    }

    pub(crate) fn children(&mut self, parent: &str) -> Result<&[ArchiveItem]> {
        if !self.directories.contains_key(parent) {
            let mut entries = Vec::new();
            let mut offset = 0;
            loop {
                let (page, total) = self.index.cached_directory_page(
                    self.repository,
                    UI_INDEX_MAX_AGE,
                    self.snapshot,
                    parent,
                    offset..offset + CACHED_PAGE,
                )?;
                self.rows = self.rows.saturating_add(page.len());
                ensure!(
                    self.rows <= MAX_CACHED_ROWS,
                    "item discovery exceeded its browse cache budget"
                );
                let received = page.len();
                entries.extend(page.into_iter().filter(|item| {
                    child_name(parent, &item.path).is_some()
                        && validate_archive_path(&item.path).is_ok()
                }));
                offset += received;
                if received == 0 || offset >= total {
                    break;
                }
            }
            self.directories.insert(parent.to_owned(), entries);
        }
        Ok(self.directories[parent].as_slice())
    }

    pub(crate) fn get(&mut self, path: &str) -> Result<Option<ArchiveItem>> {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        Ok(self
            .children(parent)?
            .iter()
            .find(|item| item.path == path)
            .cloned())
    }

    fn count_present(&mut self, paths: &[String]) -> Result<usize> {
        let mut present = 0;
        for path in paths {
            if self.get(path)?.is_some() {
                present += 1;
            }
        }
        Ok(present)
    }
}

/// The final component of `path` when it is a direct child of `parent`.
pub(crate) fn child_name<'p>(parent: &str, path: &'p str) -> Option<&'p str> {
    let name = if parent.is_empty() {
        path
    } else {
        path.strip_prefix(parent)?.strip_prefix('/')?
    };
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// The live outcome for one item, before common post-processing.
pub(crate) struct Resolution {
    kind: ItemKind,
    label: String,
    description: String,
    paths: Vec<String>,
    missing_paths: Vec<String>,
    notes: Vec<ItemNote>,
    post_actions: Vec<PostAction>,
    requires_closed: Vec<String>,
}

/// Resolve an item against the live archive. The returned paths are literal
/// archive paths; feed them to a live-validated restore, never trust them
/// as already validated.
pub async fn resolve_live<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &str,
    item_id: &str,
    context: &ItemContext,
) -> Result<ResolvedItem> {
    config.validate()?;
    let item = parse_item_id(item_id, context).context(InvalidItemId)?;
    let live = live_snapshot(backend, snapshot).await?;
    let mut resolution = match item {
        ItemRef::Path(path) => resolve_path(backend, config, &live, path).await?,
        ItemRef::OmarchyPlugin(name) => {
            omarchy::resolve_plugin(backend, config, &live, name, context).await?
        }
        ItemRef::OmarchyTheme(name) => {
            omarchy::resolve_theme(backend, config, &live, name, context).await?
        }
        ItemRef::Definition(definition) => {
            resolve_definition(backend, config, &live, definition).await?
        }
    };
    resolution.paths = minimal_restore_paths(resolution.paths);
    ensure!(!resolution.paths.is_empty(), NotInSnapshot("this item"));
    for path in &resolution.paths {
        validate_archive_path(path)?;
        check_protected(config, path)?;
    }
    let names: Vec<&str> = resolution
        .requires_closed
        .iter()
        .map(String::as_str)
        .collect();
    let running = running_apps_owned_by(&context.proc_root, &names, context.process_owner);
    if !running.is_empty() {
        resolution.notes.push(ItemNote::warning(
            "application_running",
            format!("Close {} before restoring this item.", running.join(", ")),
        ));
    }
    Ok(ResolvedItem {
        id: item_id.to_owned(),
        kind: resolution.kind,
        label: resolution.label,
        description: resolution.description,
        snapshot: live.name,
        snapshot_id: live.id,
        paths: resolution.paths,
        missing_paths: resolution.missing_paths,
        notes: resolution.notes,
        post_actions: resolution.post_actions,
        requires_closed: resolution.requires_closed,
        running_apps: running,
    })
}

/// Refuse selections and targets the restore would refuse anyway.
pub(crate) fn check_protected(config: &Config, path: &str) -> Result<()> {
    ensure_not_denied(config, path, false)?;
    ensure_target_not_denied(config, &Path::new("/").join(path))
}

fn symlink_note(item: &ArchiveItem) -> Option<ItemNote> {
    (item.kind == FileType::Symlink).then(|| {
        ItemNote::info(
            "symlink",
            "This is a link. Only the link itself is restored, not what it points to.",
        )
        .at(&item.path)
    })
}

async fn resolve_path<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &Snapshot,
    path: &str,
) -> Result<Resolution> {
    check_protected(config, path)?;
    let listed = list_selected(backend, &snapshot.name, &[path.to_owned()]).await?;
    let item = listed.get(path).context(NotInSnapshot("this path"))?;
    let description = match item.kind {
        FileType::Directory => "Folder",
        FileType::File => "File",
        FileType::Symlink => "Link",
        _ => "Special file",
    };
    Ok(Resolution {
        kind: ItemKind::Path,
        label: path.rsplit('/').next().unwrap_or(path).to_owned(),
        description: description.to_owned(),
        paths: vec![path.to_owned()],
        missing_paths: Vec::new(),
        notes: symlink_note(item).into_iter().collect(),
        post_actions: Vec::new(),
        requires_closed: Vec::new(),
    })
}

async fn resolve_definition<B: Backend + ?Sized>(
    backend: &B,
    config: &Config,
    snapshot: &Snapshot,
    definition: ItemDefinition,
) -> Result<Resolution> {
    let mut notes = definition.notes;
    let mut candidates = Vec::with_capacity(definition.paths.len());
    for path in definition.paths {
        if check_protected(config, &path).is_ok() {
            candidates.push(path);
        } else {
            notes.push(
                ItemNote::warning(
                    "protected_path",
                    "This path is protected by the Boxup profile and is skipped.",
                )
                .at(&path),
            );
        }
    }
    ensure!(
        !candidates.is_empty(),
        "every path of this item is protected by the Boxup profile"
    );
    let listed = list_selected(backend, &snapshot.name, &candidates).await?;
    let mut paths = Vec::new();
    let mut missing_paths = Vec::new();
    for path in candidates {
        match listed.get(&path) {
            Some(item) => {
                notes.extend(symlink_note(item));
                paths.push(path);
            }
            None => missing_paths.push(path),
        }
    }
    ensure!(!paths.is_empty(), NotInSnapshot("this item"));
    Ok(Resolution {
        kind: definition.kind,
        label: definition.label,
        description: definition.description,
        paths,
        missing_paths,
        notes,
        post_actions: definition.post_actions,
        requires_closed: definition.requires_closed,
    })
}

/// Names from `names` with a running process, scanning `PROC_ROOT/*/comm`.
pub fn running_apps(proc_root: &Path, names: &[&str]) -> Vec<String> {
    running_apps_owned_by(proc_root, names, None)
}

/// Like [`running_apps`], counting only processes whose proc entry belongs to
/// `owner` when given. Unreadable entries are skipped; the scan is bounded.
pub fn running_apps_owned_by(proc_root: &Path, names: &[&str], owner: Option<u32>) -> Vec<String> {
    let wanted: Vec<(&str, &str)> = names
        .iter()
        .filter(|name| validate_process_name(name).is_ok())
        .map(|name| (*name, &name[..name.len().min(COMM_BYTES)]))
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut found = BTreeSet::new();
    for entry in entries.flatten().take(MAX_PROCESSES_SCANNED) {
        let file_name = entry.file_name();
        let Some(pid) = file_name.to_str() else {
            continue;
        };
        if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let directory = entry.path();
        let owned = owner.is_none_or(|owner| {
            fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.uid() == owner)
        });
        if !owned {
            continue;
        }
        let Ok(file) = File::open(directory.join("comm")) else {
            continue;
        };
        let mut comm = Vec::with_capacity(32);
        if file.take(64).read_to_end(&mut comm).is_err() {
            continue;
        }
        let comm = String::from_utf8_lossy(&comm);
        let comm = comm.trim_end_matches('\n');
        for (name, truncated) in &wanted {
            if comm == *truncated {
                found.insert(*name);
            }
        }
    }
    found.into_iter().map(str::to_owned).collect()
}
