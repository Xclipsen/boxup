//! Built-in item catalog and the optional per-user custom item file.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result, ensure};
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use serde::Deserialize;

use super::{
    ItemDefinition, ItemKind, ItemNote, NoteLevel, PostAction, validate_item_name,
    validate_process_name,
};
use crate::restore::{HomeBinding, open_directory_no_follow, validate_archive_path};

/// Location of the optional custom item file below the restore home.
pub const CUSTOM_ITEMS_FILE: &str = ".config/boxup/items.toml";
/// Size limit of the custom item file.
pub const MAX_CUSTOM_ITEMS_BYTES: usize = 64 * 1024;
pub(super) const MAX_CUSTOM_ITEMS: usize = 64;
const MAX_CUSTOM_PATHS: usize = 16;
const MAX_CUSTOM_PROCESSES: usize = 16;
const MAX_LABEL_CHARS: usize = 80;
const MAX_DESCRIPTION_CHARS: usize = 300;
pub(super) const MAX_ITEM_PATH_BYTES: usize = 4096;

type StaticNote = (NoteLevel, &'static str, &'static str);

pub(super) struct AppSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub paths: &'static [&'static str],
    pub requires_closed: &'static [&'static str],
    pub notes: &'static [StaticNote],
}

#[derive(Clone, Copy)]
pub(super) enum PartAction {
    None,
    HyprlandReload,
    ShellRestartHint,
}

pub(super) struct PartSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub paths: &'static [&'static str],
    pub action: PartAction,
    pub notes: &'static [StaticNote],
}

const BROWSER_NOTES: &[StaticNote] = &[(
    NoteLevel::Warning,
    "close_application",
    "Close the browser before restoring; a running browser keeps writing to its profile.",
)];
const EDITOR_NOTES: &[StaticNote] = &[(
    NoteLevel::Info,
    "close_application",
    "Close the editor before restoring; it may rewrite its settings while running.",
)];
const SECRET_NOTE: StaticNote = (
    NoteLevel::Warning,
    "secret",
    "Contains private keys. The archived owner-only permissions are restored unchanged.",
);
const SSH_NOTES: &[StaticNote] = &[
    SECRET_NOTE,
    (
        NoteLevel::Info,
        "strict_modes",
        "SSH ignores keys and configuration with loose permissions; check modes after restoring.",
    ),
];
const GNUPG_NOTES: &[StaticNote] = &[
    SECRET_NOTE,
    (
        NoteLevel::Info,
        "strict_modes",
        "GnuPG warns about unsafe permissions; check modes after restoring.",
    ),
];

pub(super) const APPS: &[AppSpec] = &[
    config_app("alacritty", "Alacritty", &[".config/alacritty"]),
    config_app("kitty", "kitty", &[".config/kitty"]),
    config_app("ghostty", "Ghostty", &[".config/ghostty"]),
    config_app("foot", "foot", &[".config/foot"]),
    config_app("nvim", "Neovim", &[".config/nvim"]),
    config_app("git", "Git", &[".gitconfig", ".config/git"]),
    config_app("bash", "Bash", &[".bashrc", ".bash_profile", ".inputrc"]),
    config_app(
        "zsh",
        "Zsh",
        &[".zshrc", ".zshenv", ".zprofile", ".config/zsh"],
    ),
    config_app("fish", "fish", &[".config/fish"]),
    config_app("starship", "Starship", &[".config/starship.toml"]),
    config_app("tmux", "tmux", &[".tmux.conf", ".config/tmux"]),
    config_app("btop", "btop", &[".config/btop"]),
    config_app("lazygit", "lazygit", &[".config/lazygit"]),
    config_app("yazi", "Yazi", &[".config/yazi"]),
    config_app("mpv", "mpv", &[".config/mpv"]),
    AppSpec {
        name: "code",
        label: "Visual Studio Code",
        description: "User settings, keybindings and snippets",
        paths: &[".config/Code/User"],
        requires_closed: &["code", "code-oss"],
        notes: EDITOR_NOTES,
    },
    AppSpec {
        name: "zed",
        label: "Zed",
        description: "Editor settings and keymaps",
        paths: &[".config/zed"],
        requires_closed: &["zed", "zed-editor"],
        notes: EDITOR_NOTES,
    },
    AppSpec {
        name: "obsidian",
        label: "Obsidian",
        description: "Application settings; vaults are stored separately",
        paths: &[".config/obsidian"],
        requires_closed: &["obsidian"],
        notes: EDITOR_NOTES,
    },
    browser(
        "chromium",
        "Chromium",
        &[".config/chromium"],
        &["chromium", "chrome"],
    ),
    browser(
        "brave",
        "Brave",
        &[".config/BraveSoftware/Brave-Browser"],
        &["brave"],
    ),
    browser(
        "firefox",
        "Firefox",
        &[".mozilla/firefox"],
        &["firefox", "firefox-bin"],
    ),
    browser(
        "zen",
        "Zen Browser",
        &[".zen", ".config/zen"],
        &["zen", "zen-bin"],
    ),
    AppSpec {
        name: "ssh",
        label: "SSH",
        description: "SSH keys, client configuration and known hosts",
        paths: &[".ssh"],
        requires_closed: &[],
        notes: SSH_NOTES,
    },
    AppSpec {
        name: "gnupg",
        label: "GnuPG",
        description: "GnuPG keyrings and configuration",
        paths: &[".gnupg"],
        requires_closed: &["gpg-agent"],
        notes: GNUPG_NOTES,
    },
];

pub(super) const OMARCHY_PARTS: &[PartSpec] = &[
    PartSpec {
        name: "hyprland",
        label: "Hyprland configuration",
        description: "Hyprland, hypridle, hyprlock and hyprsunset configuration",
        paths: &[".config/hypr"],
        action: PartAction::HyprlandReload,
        notes: &[],
    },
    PartSpec {
        name: "shell",
        label: "Omarchy shell and bar",
        description: "Shell settings, enabled plugins and bar layout",
        paths: &[
            ".config/omarchy/shell.json",
            ".config/omarchy/shell.toml",
            ".config/omarchy/bar.json",
            ".config/omarchy/bar",
        ],
        action: PartAction::ShellRestartHint,
        notes: &[(
            NoteLevel::Info,
            "replaces_plugin_state",
            "Replaces the enabled plugins and bar layout of every plugin, not only one.",
        )],
    },
    PartSpec {
        name: "hooks",
        label: "Omarchy hooks",
        description: "Scripts Omarchy runs on events such as theme changes",
        paths: &[".config/omarchy/hooks"],
        action: PartAction::None,
        notes: &[],
    },
    PartSpec {
        name: "extensions",
        label: "Omarchy menu extensions",
        description: "Custom entries of the Omarchy menu",
        paths: &[".config/omarchy/extensions"],
        action: PartAction::None,
        notes: &[],
    },
    PartSpec {
        name: "branding",
        label: "Omarchy branding",
        description: "Custom about and screensaver text",
        paths: &[".config/omarchy/branding"],
        action: PartAction::None,
        notes: &[],
    },
    PartSpec {
        name: "themed",
        label: "Omarchy theme templates",
        description: "User templates applied to every theme",
        paths: &[".config/omarchy/themed"],
        action: PartAction::None,
        notes: &[],
    },
    PartSpec {
        name: "backgrounds",
        label: "Omarchy backgrounds",
        description: "User backgrounds of all themes",
        paths: &[".config/omarchy/backgrounds"],
        action: PartAction::None,
        notes: &[],
    },
];

const fn config_app(
    name: &'static str,
    label: &'static str,
    paths: &'static [&'static str],
) -> AppSpec {
    AppSpec {
        name,
        label,
        description: "Application configuration",
        paths,
        requires_closed: &[],
        notes: &[],
    }
}

const fn browser(
    name: &'static str,
    label: &'static str,
    paths: &'static [&'static str],
    requires_closed: &'static [&'static str],
) -> AppSpec {
    AppSpec {
        name,
        label,
        description: "Browser profile with bookmarks, history, extensions and sessions",
        paths,
        requires_closed,
        notes: BROWSER_NOTES,
    }
}

fn home_paths(home_prefix: &str, relative: &[&str]) -> Vec<String> {
    relative
        .iter()
        .map(|path| format!("{home_prefix}/{path}"))
        .collect()
}

fn static_notes(notes: &[StaticNote]) -> Vec<ItemNote> {
    notes
        .iter()
        .map(|(level, code, message)| ItemNote {
            level: *level,
            code: (*code).to_owned(),
            message: (*message).to_owned(),
            path: None,
        })
        .collect()
}

pub(super) fn app_definition(spec: &AppSpec, home_prefix: &str) -> ItemDefinition {
    ItemDefinition {
        id: format!("app:{}", spec.name),
        kind: ItemKind::App,
        label: spec.label.to_owned(),
        description: spec.description.to_owned(),
        paths: home_paths(home_prefix, spec.paths),
        requires_closed: spec
            .requires_closed
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        notes: static_notes(spec.notes),
        post_actions: Vec::new(),
    }
}

pub(super) fn part_definition(spec: &PartSpec, home_prefix: &str) -> ItemDefinition {
    let post_actions = match spec.action {
        PartAction::None => Vec::new(),
        PartAction::HyprlandReload => vec![PostAction::hyprland_reload()],
        PartAction::ShellRestartHint => vec![PostAction::Hint {
            description: "Restart the Omarchy shell to load the restored shell and bar settings."
                .into(),
        }],
    };
    ItemDefinition {
        id: format!("omarchy:{}", spec.name),
        kind: ItemKind::OmarchyConfig,
        label: spec.label.to_owned(),
        description: spec.description.to_owned(),
        paths: home_paths(home_prefix, spec.paths),
        requires_closed: Vec::new(),
        notes: static_notes(spec.notes),
        post_actions,
    }
}

/// Every built-in definition with fixed paths: Omarchy parts, then apps.
pub(super) fn builtin_definitions(home_prefix: &str) -> Vec<ItemDefinition> {
    OMARCHY_PARTS
        .iter()
        .map(|spec| part_definition(spec, home_prefix))
        .chain(APPS.iter().map(|spec| app_definition(spec, home_prefix)))
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomItemsFile {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    item: Vec<CustomItemEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomItemEntry {
    name: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    description: Option<String>,
    paths: Vec<String>,
    #[serde(default)]
    requires_closed: Vec<String>,
}

/// Parse a user item file. Paths are relative to the home folder and become
/// literal archive paths below `home_prefix`. Custom items never carry
/// follow-up actions; they only group paths that still pass every normal
/// restore check.
///
/// ```toml
/// version = 1
///
/// [[item]]
/// name = "projects"
/// label = "Projects"
/// paths = ["Documents/Projects", ".config/myapp"]
/// requires_closed = ["myapp"]
/// ```
pub fn parse_custom_items(text: &str, home_prefix: &str) -> Result<Vec<ItemDefinition>> {
    ensure!(
        text.len() <= MAX_CUSTOM_ITEMS_BYTES,
        "custom item file exceeds {MAX_CUSTOM_ITEMS_BYTES} bytes"
    );
    validate_archive_path(home_prefix).context("invalid home archive prefix")?;
    let file: CustomItemsFile = toml::from_str(text).context("invalid custom item file")?;
    ensure!(
        file.version.is_none_or(|version| version == 1),
        "unsupported custom item file version"
    );
    ensure!(
        file.item.len() <= MAX_CUSTOM_ITEMS,
        "custom item file defines more than {MAX_CUSTOM_ITEMS} items"
    );
    let mut names = BTreeSet::new();
    let mut definitions = Vec::with_capacity(file.item.len());
    for entry in file.item {
        validate_item_name("custom item name", &entry.name)?;
        ensure!(
            names.insert(entry.name.clone()),
            "custom item {} is defined twice",
            entry.name
        );
        let label = entry.label.unwrap_or_else(|| entry.name.clone());
        let label = label.trim();
        validate_display_text("custom item label", label, MAX_LABEL_CHARS)?;
        ensure!(!label.is_empty(), "custom item label is empty");
        let description = entry.description.unwrap_or_default();
        let description = description.trim();
        validate_display_text(
            "custom item description",
            description,
            MAX_DESCRIPTION_CHARS,
        )?;
        ensure!(
            (1..=MAX_CUSTOM_PATHS).contains(&entry.paths.len()),
            "custom item {} must list between 1 and {MAX_CUSTOM_PATHS} paths",
            entry.name
        );
        let mut paths = Vec::with_capacity(entry.paths.len());
        for relative in &entry.paths {
            let path = custom_item_path(home_prefix, relative)
                .with_context(|| format!("invalid path in custom item {}", entry.name))?;
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        ensure!(
            entry.requires_closed.len() <= MAX_CUSTOM_PROCESSES,
            "custom item {} lists too many processes",
            entry.name
        );
        let mut requires_closed = Vec::with_capacity(entry.requires_closed.len());
        for process in entry.requires_closed {
            validate_process_name(&process)?;
            if !requires_closed.contains(&process) {
                requires_closed.push(process);
            }
        }
        definitions.push(ItemDefinition {
            id: format!("custom:{}", entry.name),
            kind: ItemKind::Custom,
            label: label.to_owned(),
            description: if description.is_empty() {
                "Custom item".to_owned()
            } else {
                description.to_owned()
            },
            paths,
            requires_closed,
            notes: Vec::new(),
            post_actions: Vec::new(),
        });
    }
    Ok(definitions)
}

fn custom_item_path(home_prefix: &str, relative: &str) -> Result<String> {
    ensure!(
        !relative.starts_with('/') && !relative.starts_with('~'),
        "custom item paths are relative to the home folder"
    );
    ensure!(
        !relative.contains(['*', '?', '[']),
        "custom item paths are literal; patterns are not supported"
    );
    validate_archive_path(relative)?;
    let path = format!("{home_prefix}/{relative}");
    ensure!(
        path.len() <= MAX_ITEM_PATH_BYTES,
        "custom item path is too long"
    );
    validate_archive_path(&path)?;
    Ok(path)
}

fn validate_display_text(label: &str, value: &str, max_chars: usize) -> Result<()> {
    ensure!(
        value.chars().count() <= max_chars,
        "{label} exceeds {max_chars} characters"
    );
    ensure!(
        !value.chars().any(char::is_control),
        "{label} contains control characters"
    );
    Ok(())
}

/// Load `~/.config/boxup/items.toml` of the bound home, if present.
///
/// Every directory component is opened without following symlinks, the file
/// itself must be a regular file owned by the home owner, and it is read with
/// a size limit. Opening never blocks on a FIFO.
pub fn load_custom_items(home: &HomeBinding) -> Result<Vec<ItemDefinition>> {
    let path = home.path.join(CUSTOM_ITEMS_FILE);
    let parent = path.parent().context("custom item file has no parent")?;
    let name = path.file_name().context("custom item file has no name")?;
    let directory = match open_directory_no_follow(parent) {
        Ok(directory) => directory,
        Err(error) if is_not_found(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let file = match openat(
        &directory,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(Errno::ENOENT) => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot open {}", path.display()));
        }
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "custom item file is not a regular file: {}",
        path.display()
    );
    ensure!(
        metadata.uid() == home.uid,
        "custom item file is not owned by the home owner: {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(MAX_CUSTOM_ITEMS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_CUSTOM_ITEMS_BYTES,
        "custom item file exceeds {MAX_CUSTOM_ITEMS_BYTES} bytes"
    );
    let text = String::from_utf8(bytes).context("custom item file is not UTF-8")?;
    parse_custom_items(&text, &home.archive_prefix()?)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<Errno>() == Some(&Errno::ENOENT)
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}
