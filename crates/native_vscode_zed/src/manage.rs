//! "VS Code: Manage Extensions": the installed extensions, what each is and
//! contributes, enabling, disabling and uninstalling them.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    ParentElement, Render, SharedString, Task, WeakEntity, Window,
};
use native_osscode_manifest::{ExtensionType, Manifest};
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::ModalView;

use crate::{VsCodeExtensions, extensions_dir};

/// Bigger than any list of disabled extensions: a larger file is not ours.
const MAX_STATE_BYTES: u64 = 1024 * 1024;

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
        directory: directory.to_path_buf(),
    }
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

pub struct ManageExtensionsModal {
    pub(crate) picker: Entity<Picker<ManageDelegate>>,
}

impl ManageExtensionsModal {
    pub fn new(
        extensions: Entity<VsCodeExtensions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let entries = extensions.read(cx).entries();
        let delegate = ManageDelegate {
            modal: cx.entity().downgrade(),
            extensions,
            all: entries.clone(),
            entries,
            query: String::new(),
            selected_index: 0,
            pending_uninstall: None,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        Self { picker }
    }
}

impl Render for ManageExtensionsModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("VsCodeManageExtensions")
            .child(self.picker.clone())
    }
}

impl Focusable for ManageExtensionsModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for ManageExtensionsModal {}
impl ModalView for ManageExtensionsModal {}

pub struct ManageDelegate {
    modal: WeakEntity<ManageExtensionsModal>,
    extensions: Entity<VsCodeExtensions>,
    /// What is installed, scanned when the manager opens and after each action.
    all: Vec<Entry>,
    /// `all` matching the query.
    entries: Vec<Entry>,
    query: String,
    selected_index: usize,
    /// The extension a first Ctrl+Enter asked to uninstall; a second one does it.
    pending_uninstall: Option<String>,
}

impl ManageDelegate {
    /// Scans the disk again.
    fn refresh(&mut self, cx: &mut Context<Picker<Self>>) {
        self.all = self.extensions.read(cx).entries();
        self.filter();
        cx.notify();
    }

    fn filter(&mut self) {
        let query = self.query.to_lowercase();
        self.entries = self
            .all
            .iter()
            .filter(|entry| {
                query.is_empty()
                    || entry.title.to_lowercase().contains(&query)
                    || entry.key.contains(&query)
            })
            .cloned()
            .collect();
        self.selected_index = self.selected_index.min(self.entries.len().saturating_sub(1));
    }
}

impl PickerDelegate for ManageDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "manage VS Code extensions"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Installed VS Code extensions".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some("No VS Code extension is installed (vscode: install extension)".into())
    }

    fn match_count(&self) -> usize {
        self.entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        if index != self.selected_index {
            self.pending_uninstall = None;
        }
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        _query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.refresh(cx);
        Task::ready(())
    }

    /// Enter enables or disables; Ctrl+Enter uninstalls, on a second press.
    fn confirm(&mut self, secondary: bool, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(chosen) = self.entries.get(self.selected_index).cloned() else {
            return;
        };
        if secondary {
            if self.pending_uninstall.as_deref() != Some(chosen.key.as_str()) {
                self.pending_uninstall = Some(chosen.key);
                cx.notify();
                return;
            }
            self.pending_uninstall = None;
            self.extensions
                .update(cx, |extensions, cx| extensions.uninstall(&chosen.key, cx));
        } else {
            self.pending_uninstall = None;
            self.extensions.update(cx, |extensions, cx| {
                extensions.set_enabled(&chosen.key, !chosen.enabled, cx)
            });
        }
        self.refresh(cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        Some(
            h_flex()
                .p_2()
                .child(
                    Label::new("Enter: enable or disable · Ctrl+Enter twice: uninstall")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let entry = self.entries.get(index)?;
        let asked = self.pending_uninstall.as_deref() == Some(entry.key.as_str());
        let mut details = format!("{} · v{} · {}", entry.id, entry.version, entry.kind);
        if let Some(mib) = entry.memory_mib {
            details.push_str(&format!(" · {mib} MiB"));
        }
        let status = match (entry.enabled, entry.running) {
            (false, _) => "disabled",
            (true, true) => "running",
            (true, false) => "enabled",
        };
        let contributes = if entry.contributes.is_empty() {
            "contributes nothing".to_string()
        } else {
            entry.contributes.join(", ")
        };
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Label::new(entry.title.clone()).truncate().color(if entry.enabled {
                                    Color::Default
                                } else {
                                    Color::Disabled
                                }))
                                .child(
                                    Label::new(status)
                                        .color(if entry.enabled {
                                            Color::Success
                                        } else {
                                            Color::Muted
                                        })
                                        .size(LabelSize::Small),
                                )
                                .when(asked, |row| {
                                    row.child(
                                        Label::new("press Ctrl+Enter again to uninstall")
                                            .color(Color::Error)
                                            .size(LabelSize::Small),
                                    )
                                }),
                        )
                        .child(
                            Label::new(details)
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        )
                        .child(
                            Label::new(format!("{contributes} · needs VS Code {}", entry.engine))
                                .color(Color::Muted)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                ),
        )
    }
}
