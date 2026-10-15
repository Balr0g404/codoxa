//! "VS Code: Manage Extensions": the installed extensions, what each is and
//! contributes, enabling, disabling and uninstalling them.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use native_osscode_manifest::{ExtensionType, Manifest};

use crate::extensions_dir;

/// Bigger than any list of disabled extensions: a larger file is not ours.
const MAX_STATE_BYTES: u64 = 1024 * 1024;

/// A file in an extension's folder, written when it was installed from the
/// registry: updates are looked for only for those.
pub(crate) const ORIGIN_FILE: &str = ".codoxa-origin";
/// Biggest icon file shown, in bytes: it is decoded by the renderer.
const MAX_ICON_BYTES: u64 = 1024 * 1024;

fn state_file() -> PathBuf {
    // A file, not a folder: the extensions scan only looks at folders.
    extensions_dir().join(".disabled.json")
}

/// The extensions the person disabled, as lower-cased `publisher.name`.
pub(crate) fn load_disabled() -> HashSet<String> {
    read_disabled(&state_file())
}

pub(crate) fn read_disabled(path: &Path) -> HashSet<String> {
    // A link, a folder or a pipe is not our file (opening a pipe would block).
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_STATE_BYTES => {}
        Ok(_) => {
            log::error!("ignoring {}: not a small regular file", path.display());
            return HashSet::new();
        }
        Err(_) => return HashSet::new(),
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return HashSet::new();
    };
    let mut bytes = Vec::new();
    if let Err(error) = std::io::Read::take(&mut file, MAX_STATE_BYTES).read_to_end(&mut bytes) {
        log::error!("ignoring {}: {error}", path.display());
        return HashSet::new();
    }
    match serde_json::from_slice::<HashSet<String>>(&bytes) {
        Ok(disabled) => disabled.into_iter().map(|key| key.to_lowercase()).collect(),
        Err(error) => {
            log::error!("ignoring {}: {error}", path.display());
            HashSet::new()
        }
    }
}

/// Written to a file of its own, flushed, then renamed over the old one: a
/// crash or a power cut leaves the old list or the new one.
pub(crate) fn save_disabled(disabled: &HashSet<String>) -> std::io::Result<()> {
    use std::io::Write as _;
    let path = state_file();
    let mut sorted: Vec<_> = disabled.iter().collect();
    sorted.sort();
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::create_dir_all(extensions_dir())?;
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(&sorted)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, &path).inspect_err(|_| {
        std::fs::remove_file(&temporary).ok();
    })
}

/// Characters shown of any text an extension supplies.
const MAX_SHOWN: usize = 80;
/// Contribution points listed before "+N more".
const MAX_POINTS_SHOWN: usize = 8;

/// A manifest's text made safe to show: one line, no control or direction
/// characters, bounded.
pub(crate) fn sanitize(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|character| {
            let direction = matches!(character, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
            if character.is_control() || direction { ' ' } else { character }
        })
        .collect();
    let trimmed = cleaned.trim();
    let mut shown: String = trimmed.chars().take(MAX_SHOWN).collect();
    if trimmed.chars().count() > MAX_SHOWN {
        shown.push('…');
    }
    shown
}

/// An installed extension, as the manager lists it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    /// Lower-cased `publisher.name`.
    pub key: String,
    pub id: String,
    pub title: String,
    pub version: String,
    pub kind: &'static str,
    pub enabled: bool,
    /// Whether a runtime is running for it now.
    pub running: bool,
    /// Resident memory of its runtime, in MiB.
    pub memory_mib: Option<u64>,
    /// What it contributes: `3 themes`, `12 commands`...
    pub contributes: Vec<String>,
    /// `engines.vscode`.
    pub engine: String,
    /// What the engine requirement means for this Codoxa.
    pub compatibility: String,
    /// The short description of its manifest.
    pub description: String,
    /// The icon file of its manifest, inside its folder.
    pub icon: Option<PathBuf>,
    /// Installed from the registry (not sideloaded): it can be updated from it.
    pub from_registry: bool,
    pub directory: PathBuf,
}

fn kind(manifest: &Manifest) -> &'static str {
    match manifest.extension_type() {
        ExtensionType::Declarative => "declarative (no code)",
        ExtensionType::Executable => "runs code",
        ExtensionType::Hybrid => "runs code, with declarative parts",
    }
}

/// `3 themes`, from the number of entries a contribution point has.
fn contributions(manifest: &Manifest) -> Vec<String> {
    let mut found: Vec<_> = manifest
        .contributes
        .iter()
        .filter_map(|(point, value)| {
            let count = match value {
                serde_json::Value::Array(items) => items.len(),
                serde_json::Value::Object(items) => items.len(),
                _ => return None,
            };
            let point = sanitize(point);
            (count > 0).then(|| format!("{count} {point}"))
        })
        .collect();
    found.sort();
    if found.len() > MAX_POINTS_SHOWN {
        let more = found.len() - MAX_POINTS_SHOWN;
        found.truncate(MAX_POINTS_SHOWN);
        found.push(format!("+{more} more"));
    }
    found
}

pub(crate) fn entry(
    directory: &Path,
    manifest: &Manifest,
    enabled: bool,
    running: bool,
    pid: Option<u32>,
) -> Entry {
    Entry {
        key: manifest.id().key(),
        id: sanitize(&manifest.id().to_string()),
        title: Some(
            manifest
                .display_name
                .as_deref()
                .filter(|name| !name.starts_with('%'))
                .map(sanitize)
                .unwrap_or_default(),
        )
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| sanitize(&manifest.name)),
        version: sanitize(&manifest.version),
        kind: kind(manifest),
        enabled,
        running,
        memory_mib: pid.and_then(resident_mib),
        contributes: contributions(manifest),
        engine: sanitize(manifest.engine.raw()),
        compatibility: compatibility(manifest),
        description: manifest
            .description
            .as_deref()
            .filter(|text| !text.starts_with('%'))
            .map(sanitize)
            .unwrap_or_default(),
        icon: icon_file(directory),
        from_registry: directory.join(ORIGIN_FILE).is_file(),
        directory: directory.to_path_buf(),
    }
}

/// What `engines.vscode` means here: declarative extensions are loaded without
/// a runtime, whatever they say; for the others it is checked as VS Code does.
pub(crate) fn compatibility(manifest: &Manifest) -> String {
    if !manifest.has_code() {
        return "Declarative: loaded without a runtime, whatever its engine says".to_string();
    }
    let Some(product) =
        native_osscode_manifest::ProductVersion::parse(native_osscode_runtime::VSCODE_API_VERSION)
    else {
        return String::new();
    };
    match manifest.engine.check(&product) {
        Ok(()) => format!(
            "Compatible with the VS Code API {}",
            native_osscode_runtime::VSCODE_API_VERSION
        ),
        Err(_) => format!(
            "May not work: it asks for VS Code {}, Codoxa provides the API of {}",
            sanitize(manifest.engine.raw()),
            native_osscode_runtime::VSCODE_API_VERSION
        ),
    }
}

/// The `icon` of the manifest in `directory`: a relative path to an image
/// file inside the folder, or none.
pub(crate) fn icon_file(directory: &Path) -> Option<PathBuf> {
    let text = read_bounded(&directory.join("package.json"), 1024 * 1024)?;
    let manifest: serde_json::Value = serde_json::from_str(&text).ok()?;
    let relative = manifest.get("icon")?.as_str()?;
    let path = Path::new(relative);
    let plain = path.components().all(|component| {
        matches!(
            component,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    });
    let extension = path.extension()?.to_string_lossy().to_lowercase();
    if !plain || !["png", "jpg", "jpeg", "svg", "webp"].contains(&extension.as_str()) {
        return None;
    }
    let file = directory.join(path);
    // Not through a link that leaves the folder.
    let inside = file
        .canonicalize()
        .ok()?
        .starts_with(directory.canonicalize().ok()?);
    let small = std::fs::metadata(&file).is_ok_and(|meta| meta.len() <= MAX_ICON_BYTES);
    (inside && file.is_file() && small).then_some(file)
}

/// A text file of at most `max` bytes, as UTF-8 text (bad bytes replaced).
pub(crate) fn read_bounded(path: &Path, max: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(max)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The first of `names` (any case) that is a file in `directory`, read.
pub(crate) fn read_document(directory: &Path, names: &[&str], max: u64) -> Option<String> {
    let entries = std::fs::read_dir(directory).ok()?;
    let files: Vec<(String, PathBuf)> = entries
        .flatten()
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().to_lowercase(),
                entry.path(),
            )
        })
        .collect();
    names
        .iter()
        .find_map(|wanted| files.iter().find(|(name, _)| name == wanted))
        .and_then(|(_, path)| read_bounded(path, max))
}

/// A group of what an extension contributes, for the Features page.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FeatureGroup {
    pub heading: String,
    pub items: Vec<String>,
}

const MAX_FEATURE_ITEMS: usize = 60;

/// `%key%` is a translation placeholder an extension did not resolve: not text.
fn is_placeholder(text: &str) -> bool {
    text.starts_with('%') && text.ends_with('%') && text.len() > 1
}

fn collect_labels(value: Option<&serde_json::Value>, key: &str) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get(key)?.as_str())
        .filter(|text| !is_placeholder(text))
        .map(sanitize)
        .collect()
}

/// What the manifest contributes, as groups for people to read.
pub(crate) fn features(manifest: &Manifest) -> Vec<FeatureGroup> {
    let mut groups = Vec::new();
    let mut add = |heading: &str, items: Vec<String>| {
        if !items.is_empty() {
            let count = items.len();
            let mut items = items;
            items.truncate(MAX_FEATURE_ITEMS);
            if count > items.len() {
                items.push(format!("… and {} more", count - items.len()));
            }
            groups.push(FeatureGroup {
                heading: format!("{heading} ({count})"),
                items,
            });
        }
    };
    let commands: Vec<String> = manifest
        .commands
        .iter()
        .map(|command| {
            if is_placeholder(&command.title) {
                return sanitize(&command.command);
            }
            match command
                .category
                .as_deref()
                .filter(|category| !is_placeholder(category))
            {
                Some(category) => format!(
                    "{}: {}  ({})",
                    sanitize(category),
                    sanitize(&command.title),
                    sanitize(&command.command)
                ),
                None => format!(
                    "{}  ({})",
                    sanitize(&command.title),
                    sanitize(&command.command)
                ),
            }
        })
        .collect();
    add("Commands", commands);
    let point = |name: &str| manifest.contributes.get(name);
    add("Color themes", collect_labels(point("themes"), "label"));
    add(
        "File icon themes",
        collect_labels(point("iconThemes"), "label"),
    );
    add(
        "Product icon themes",
        collect_labels(point("productIconThemes"), "label"),
    );
    add("Languages", collect_labels(point("languages"), "id"));
    add("Grammars", collect_labels(point("grammars"), "scopeName"));
    add("Snippets", collect_labels(point("snippets"), "language"));
    add("Key bindings", {
        // One item at a time: a binding for one platform has `mac` or `win`
        // and no `key`, and two separate lists would pair the wrong ones.
        point("keybindings")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|binding| {
                let key = ["key", "mac", "linux", "win"]
                    .iter()
                    .find_map(|field| binding.get(field)?.as_str())?;
                let command = binding.get("command")?.as_str()?;
                Some(format!("{}  →  {}", sanitize(key), sanitize(command)))
            })
            .collect()
    });
    // Settings: `configuration` is one section or a list of them, each with
    // `properties`.
    let mut settings = Vec::new();
    if let Some(configuration) = point("configuration") {
        let sections: Vec<&serde_json::Value> = match configuration {
            serde_json::Value::Array(list) => list.iter().collect(),
            other => vec![other],
        };
        for section in sections {
            if let Some(properties) = section
                .get("properties")
                .and_then(serde_json::Value::as_object)
            {
                settings.extend(properties.keys().map(|name| sanitize(name)));
            }
        }
    }
    add("Settings", settings);
    let listed = [
        "themes",
        "iconThemes",
        "productIconThemes",
        "languages",
        "grammars",
        "snippets",
        "keybindings",
        "configuration",
        "commands",
    ];
    let others: Vec<String> = manifest
        .contributes
        .iter()
        .filter(|(name, _)| !listed.contains(&name.as_str()))
        .filter_map(|(name, value)| {
            let count = match value {
                serde_json::Value::Array(items) => items.len(),
                serde_json::Value::Object(items) => items.len(),
                _ => return None,
            };
            (count > 0).then(|| format!("{count} {}", sanitize(name)))
        })
        .collect();
    add("Other contributions", others);
    groups
}

/// Resident set of a process, in MiB, where /proc says (`VmRSS`, in kB). Only
/// the runtime process itself: what an extension starts is not counted.
pub(crate) fn resident_mib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kilobytes: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kilobytes / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("codoxa-manage-{tag}-{}", std::process::id()));
            std::fs::remove_dir_all(&path).ok();
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn manifest(folder: &Path, extra: &str) {
        std::fs::write(
            folder.join("package.json"),
            format!(r#"{{ "name": "x", "publisher": "acme", "version": "1.0.0", "engines": {{ "vscode": "^1.80.0" }}{extra} }}"#),
        )
        .unwrap();
    }

    #[test]
    fn an_icon_must_be_a_small_image_inside_the_folder() {
        let folder = Folder::new("icons");
        let dir = &folder.0;
        std::fs::write(dir.join("icon.png"), b"png").unwrap();
        manifest(dir, r#", "icon": "icon.png""#);
        assert_eq!(icon_file(dir), Some(dir.join("icon.png")));
        // Outside, absolute, not an image, too big, through a link out.
        for bad in [
            "../icon.png",
            "/etc/passwd.png",
            "icon.txt",
            "sub/../../icon.png",
        ] {
            manifest(dir, &format!(r#", "icon": "{bad}""#));
            assert_eq!(icon_file(dir), None, "{bad}");
        }
        std::fs::write(
            dir.join("big.png"),
            vec![0u8; (MAX_ICON_BYTES + 1) as usize],
        )
        .unwrap();
        manifest(dir, r#", "icon": "big.png""#);
        assert_eq!(icon_file(dir), None, "bigger than the cap");
        let outside = Folder::new("icons-outside");
        std::fs::write(outside.0.join("secret.png"), b"png").unwrap();
        std::os::unix::fs::symlink(&outside.0, dir.join("link")).unwrap();
        manifest(dir, r#", "icon": "link/secret.png""#);
        assert_eq!(icon_file(dir), None, "a link that leaves the folder");
    }

    #[test]
    fn documents_are_found_in_any_case_and_never_through_a_link() {
        let folder = Folder::new("documents");
        let dir = &folder.0;
        std::fs::write(dir.join("README.MD"), "# hi").unwrap();
        assert_eq!(
            read_document(dir, &["readme.md"], 1000).as_deref(),
            Some("# hi")
        );
        assert_eq!(read_document(dir, &["changelog.md"], 1000), None);
        assert_eq!(
            read_document(dir, &["readme.md"], 2),
            None,
            "bigger than the cap"
        );
        let outside = Folder::new("documents-outside");
        std::fs::write(outside.0.join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.0.join("secret"), dir.join("CHANGELOG.md")).unwrap();
        assert_eq!(
            read_document(dir, &["changelog.md"], 1000),
            None,
            "a link is not a document"
        );
    }

    #[test]
    fn what_an_extension_contributes_is_listed_item_by_item() {
        let folder = Folder::new("features");
        manifest(
            &folder.0,
            r#", "contributes": {
                "commands": [{ "command": "a.run", "title": "%a.run.title%" }, { "command": "a.stop", "title": "Stop", "category": "A" }],
                "keybindings": [{ "command": "a.run", "mac": "cmd+r" }, { "command": "a.stop", "key": "ctrl+s" }, { "key": "x" }],
                "themes": [{ "label": "T" }],
                "snippets": [{ "language": "rust" }]
            }"#,
        );
        let manifest = Manifest::load(&folder.0).unwrap();
        let groups = features(&manifest);
        let items = |heading: &str| {
            groups
                .iter()
                .find(|group| group.heading.starts_with(heading))
                .map(|group| group.items.clone())
        };
        assert_eq!(
            items("Commands").unwrap(),
            ["a.run", "A: Stop  (a.stop)"],
            "a placeholder title shows the id"
        );
        assert_eq!(
            items("Key bindings").unwrap(),
            ["cmd+r  →  a.run", "ctrl+s  →  a.stop"],
            "each binding with its own key"
        );
        assert_eq!(items("Color themes").unwrap(), ["T"]);
        assert_eq!(items("Snippets").unwrap(), ["rust"]);
    }
}
