//! The extensions view, as VS Code has one: a search box and two lists
//! (installed, Open VSX) on the left, and on the right the page of the
//! extension picked: its README, what it contributes, its changelog, and how it
//! runs here, with the buttons to install, enable, disable, update and remove it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use editor::{Editor, EditorElement, EditorStyle};
use extension_host::ExtensionStore;
use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    ParentElement, Render, SharedString, Styled, Subscription, Task, TextStyle, Window, div, img,
    px, relative,
};
use language::LanguageRegistry;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use native_osscode_manifest::ProductVersion;
use native_osscode_registry::{
    ExtensionDetails, ExtensionRef, ExtensionSummary, OpenVsx, ReleaseQuery, SearchQuery,
};
use native_osscode_runtime::VSCODE_API_VERSION;
use settings::Settings as _;
use theme::ActiveTheme as _;
use theme_settings::ThemeSettings;
use ui::{Tooltip, prelude::*};
use workspace::item::{Item, ItemEvent};

use crate::manage::{self, Entry, FeatureGroup};
use crate::{VsCodeExtensions, compare_versions, install_extension};

/// Typing pauses this long before the registry is asked.
const SEARCH_DELAY: Duration = Duration::from_millis(250);
/// Results per search.
const RESULTS: u32 = 40;
/// Longest README or changelog read, in bytes.
const MAX_DOCUMENT_BYTES: u64 = 2 * 1024 * 1024;
/// Installed extensions asked about updates, at most.
const MAX_UPDATE_CHECKS: usize = 60;
/// A newest version the registry named is believed this long.
const UPDATE_CHECK_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// The registry failing this many times in a row ends the update check.
const MAX_CHECK_FAILURES: usize = 3;
/// A second click on Uninstall counts only after this long (a double click
/// is not a confirmation), and only for this long.
const CONFIRM_AFTER: Duration = Duration::from_millis(500);
const CONFIRM_WITHIN: Duration = Duration::from_secs(6);
/// A README longer than this is cut: its whole element tree is built at each
/// frame.
const MAX_RENDERED_DOCUMENT: usize = 256 * 1024;
/// Categories shown.
const MAX_CATEGORIES: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq)]
enum List {
    Installed,
    Marketplace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Details,
    Features,
    Changelog,
    Runtime,
}

/// What is shown on the right.
#[derive(Clone, PartialEq)]
enum Subject {
    /// An installed VS Code extension, by key.
    Installed(String),
    Marketplace(ExtensionRef),
    /// An installed Zed extension (WebAssembly, from Zed's own marketplace).
    Zed(Arc<str>),
}

/// An installed Zed extension, as the page lists it next to the VS Code ones.
#[derive(Clone, Debug, PartialEq)]
struct ZedEntry {
    id: Arc<str>,
    name: String,
    version: String,
    description: String,
    authors: String,
    repository: Option<String>,
    dev: bool,
    provides: Vec<FeatureGroup>,
}

/// The Zed extensions installed (none when the extension store is not there).
fn zed_entries(cx: &App) -> Vec<ZedEntry> {
    let Some(store) = ExtensionStore::try_global(cx) else {
        return Vec::new();
    };
    let mut entries: Vec<ZedEntry> = store
        .read(cx)
        .installed_extensions()
        .iter()
        .map(|(id, entry)| {
            let manifest = &entry.manifest;
            let group = |heading: &str, items: Vec<String>| FeatureGroup {
                heading: format!("{heading} ({})", items.len()),
                items: items
                    .into_iter()
                    .map(|item| manage::sanitize(&item))
                    .collect(),
            };
            let file_names = |paths: &[util::rel_path::RelPathBuf]| -> Vec<String> {
                paths
                    .iter()
                    .map(|path| path.as_unix_str().to_string())
                    .collect()
            };
            let mut provides = Vec::new();
            for (heading, items) in [
                ("Themes", file_names(&manifest.themes)),
                ("Icon themes", file_names(&manifest.icon_themes)),
                ("Languages", file_names(&manifest.languages)),
                (
                    "Grammars",
                    manifest
                        .grammars
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                ),
                (
                    "Language servers",
                    manifest
                        .language_servers
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                ),
                (
                    "Context servers",
                    manifest
                        .context_servers
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                ),
                (
                    "Slash commands",
                    manifest
                        .slash_commands
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                ),
                (
                    "Debug adapters",
                    manifest
                        .debug_adapters
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                ),
            ] {
                if !items.is_empty() {
                    provides.push(group(heading, items));
                }
            }
            ZedEntry {
                id: id.clone(),
                name: manage::sanitize(&manifest.name),
                version: manage::sanitize(&manifest.version),
                description: manage::sanitize(manifest.description.as_deref().unwrap_or("")),
                authors: manage::sanitize(&manifest.authors.join(", ")),
                repository: manifest.repository.clone(),
                dev: entry.dev,
                provides,
            }
        })
        .collect();
    entries.sort_by_key(|entry| entry.name.to_lowercase());
    entries
}

enum Loaded<T> {
    Nothing,
    Loading,
    Ready(T),
    Failed(String),
}

enum SearchState {
    Idle,
    Searching,
    Failed(String),
    Done { total: u64 },
}

pub struct VsCodeExtensionsPage {
    extensions: Entity<VsCodeExtensions>,
    languages: Option<Arc<LanguageRegistry>>,
    registry: Result<Arc<OpenVsx>, String>,
    query: Entity<Editor>,
    list: List,
    section: Section,
    installed: Vec<Entry>,
    zed: Vec<ZedEntry>,
    /// Installed extensions the registry has a newer version of: key → version.
    updates: HashMap<String, String>,
    results: Vec<ExtensionSummary>,
    search: SearchState,
    selected: Option<Subject>,
    /// The registry's page of the Marketplace extension selected.
    details: Loaded<ExtensionDetails>,
    readme: Loaded<Entity<Markdown>>,
    changelog: Loaded<Entity<Markdown>>,
    features: Vec<FeatureGroup>,
    /// A first press on Uninstall asked for confirmation (and when).
    confirm_uninstall: Option<(String, Instant)>,
    /// The query the Marketplace list is for.
    searched: Option<String>,
    /// The installed extension, and version, whose features are loaded.
    loaded_for: Option<(String, String)>,
    search_task: Task<()>,
    detail_task: Task<()>,
    update_task: Task<()>,
    scan_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl VsCodeExtensionsPage {
    pub fn new(
        extensions: Entity<VsCodeExtensions>,
        languages: Option<Arc<LanguageRegistry>>,
        registry: Result<Arc<OpenVsx>, String>,
        list: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_placeholder_text("Search extensions", window, cx);
            input
        });
        let mut subscriptions = vec![
            cx.subscribe(&query, Self::on_query_event),
            cx.observe(&extensions, |this, _, cx| this.rescan(cx)),
        ];
        // The Zed extensions are listed too, and follow their own store.
        if let Some(store) = ExtensionStore::try_global(cx) {
            subscriptions.push(cx.observe(&store, |this, _, cx| this.refresh_zed(cx)));
        }
        let mut page = Self {
            extensions,
            languages,
            registry,
            query,
            list: match list {
                Some(true) => List::Marketplace,
                _ => List::Installed,
            },
            section: Section::Details,
            installed: Vec::new(),
            zed: zed_entries(cx),
            updates: HashMap::new(),
            results: Vec::new(),
            search: SearchState::Idle,
            selected: None,
            details: Loaded::Nothing,
            readme: Loaded::Nothing,
            changelog: Loaded::Nothing,
            features: Vec::new(),
            confirm_uninstall: None,
            searched: None,
            loaded_for: None,
            search_task: Task::ready(()),
            detail_task: Task::ready(()),
            update_task: Task::ready(()),
            scan_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        // The first paint has what is installed; later changes are read in the
        // background.
        page.installed = page.extensions.read(cx).entries();
        page.check_updates(cx);
        if page.list == List::Marketplace {
            page.search_registry(String::new(), cx);
        }
        page
    }

    pub fn show_marketplace(&mut self, cx: &mut Context<Self>) {
        self.set_list(List::Marketplace, cx);
    }

    /// Reads what is installed again (in the background: it reads files), and
    /// keeps the selection if it still is there.
    fn rescan(&mut self, cx: &mut Context<Self>) {
        self.scan_task = cx.spawn(async move |this, cx| {
            let mut entries = cx.background_spawn(async { crate::scan_entries() }).await;
            this.update(cx, |this, cx| {
                this.extensions.read(cx).apply_running(&mut entries);
                this.apply_scan(entries, cx);
            })
            .ok();
        });
    }

    fn refresh_zed(&mut self, cx: &mut Context<Self>) {
        self.zed = zed_entries(cx);
        if let Some(Subject::Zed(id)) = &self.selected {
            if !self.zed.iter().any(|entry| &entry.id == id) {
                self.selected = None;
                self.readme = Loaded::Nothing;
                self.features.clear();
            }
        }
        cx.notify();
    }

    fn apply_scan(&mut self, entries: Vec<Entry>, cx: &mut Context<Self>) {
        self.installed = entries;
        // An update that was installed is no longer one.
        let installed = &self.installed;
        self.updates.retain(|key, newest| {
            installed
                .iter()
                .find(|entry| &entry.key == key)
                .is_some_and(|entry| {
                    compare_versions(newest, &entry.version) == std::cmp::Ordering::Greater
                })
        });
        let selected_key = match &self.selected {
            Some(Subject::Installed(key)) => Some(key.clone()),
            Some(Subject::Marketplace(extension)) => Some(extension.key()),
            Some(Subject::Zed(_)) | None => None,
        };
        let entry = selected_key.and_then(|key| {
            self.installed
                .iter()
                .find(|entry| entry.key == key)
                .cloned()
        });
        match (&self.selected, entry) {
            (Some(Subject::Installed(_)), None) => {
                self.selected = None;
                self.readme = Loaded::Nothing;
                self.changelog = Loaded::Nothing;
                self.features.clear();
                self.loaded_for = None;
            }
            (Some(_), Some(entry)) => {
                // Installed or updated since the page was loaded: what it
                // contributes now is read.
                let now = (entry.key.clone(), entry.version.clone());
                if self.loaded_for.as_ref() != Some(&now) {
                    let documents = matches!(self.selected, Some(Subject::Installed(_)));
                    self.load_installed(entry, documents, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn set_list(&mut self, list: List, cx: &mut Context<Self>) {
        if self.list == list {
            return;
        }
        self.list = list;
        if list == List::Marketplace {
            let text = self.query.read(cx).text(cx);
            if self.searched.as_deref() != Some(text.trim()) {
                self.search_registry(text, cx);
            }
        }
        cx.notify();
    }

    fn on_query_event(
        &mut self,
        _: Entity<Editor>,
        event: &editor::EditorEvent,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, editor::EditorEvent::Edited { .. }) {
            return;
        }
        let text = self.query.read(cx).text(cx);
        if self.list == List::Marketplace {
            self.search_registry(text, cx);
        }
        cx.notify();
    }

    fn search_registry(&mut self, text: String, cx: &mut Context<Self>) {
        let Ok(registry) = self.registry.clone() else {
            return;
        };
        let text = text.trim().to_string();
        self.searched = Some(text.clone());
        self.search = SearchState::Searching;
        self.search_task = cx.spawn(async move |this, cx| {
            // A newer query drops this task: only a pause in typing reaches
            // the network.
            cx.background_executor().timer(SEARCH_DELAY).await;
            let found = cx
                .background_spawn(async move {
                    let mut search = SearchQuery::new(text);
                    search.size = RESULTS;
                    registry.search(&search)
                })
                .await;
            this.update(cx, |this, cx| {
                match found {
                    Ok(page) => {
                        this.results = page.results;
                        this.search = SearchState::Done { total: page.total };
                    }
                    Err(error) => {
                        this.results.clear();
                        this.search = SearchState::Failed(error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    /// Asks the registry which of the extensions it installed have a newer
    /// version: the one an install would choose (compatible, not a
    /// pre-release). Answers are kept a few hours; the registry failing
    /// repeatedly ends the check.
    fn check_updates(&mut self, cx: &mut Context<Self>) {
        let Ok(registry) = self.registry.clone() else {
            return;
        };
        let candidates: Vec<(String, String, String)> = self
            .installed
            .iter()
            .filter(|entry| entry.from_registry)
            .take(MAX_UPDATE_CHECKS)
            .map(|entry| (entry.key.clone(), entry.id.clone(), entry.version.clone()))
            .collect();
        let extensions = self.extensions.clone();
        self.update_task = cx.spawn(async move |this, cx| {
            let mut failures = 0;
            for (key, id, version) in candidates {
                let cached = this
                    .update(cx, |this, cx| {
                        this.extensions
                            .read(cx)
                            .cached_latest(&key, UPDATE_CHECK_TTL)
                    })
                    .ok()
                    .flatten();
                let latest = match cached {
                    Some(latest) => latest,
                    None => {
                        let registry = registry.clone();
                        let answered = cx
                            .background_spawn(async move {
                                let extension = ExtensionRef::parse(&id).ok()?;
                                let mut query = ReleaseQuery::latest(extension);
                                query.product = ProductVersion::parse(VSCODE_API_VERSION);
                                registry.release(&query).ok().map(|release| release.version)
                            })
                            .await;
                        if answered.is_none() {
                            failures += 1;
                            if failures >= MAX_CHECK_FAILURES {
                                return;
                            }
                            continue;
                        }
                        failures = 0;
                        extensions.update(cx, |extensions, _| {
                            extensions.remember_latest(&key, answered.clone())
                        });
                        answered
                    }
                };
                let Some(latest) = latest else { continue };
                let newer = compare_versions(&latest, &version) == std::cmp::Ordering::Greater;
                let updated = this.update(cx, |this, cx| {
                    if newer {
                        this.updates.insert(key, latest);
                    } else {
                        this.updates.remove(&key);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    return;
                }
            }
        });
    }

    /// Reads, in the background, what an installed extension has: its
    /// features, and (when it is the subject) its README and changelog.
    fn load_installed(&mut self, entry: Entry, documents: bool, cx: &mut Context<Self>) {
        self.loaded_for = Some((entry.key.clone(), entry.version.clone()));
        let languages = self.languages.clone();
        let key = entry.key.clone();
        let directory = entry.directory;
        self.detail_task = cx.spawn(async move |this, cx| {
            let (readme, changelog, features) = cx
                .background_spawn(async move {
                    let (readme, changelog) = if documents {
                        (
                            manage::read_document(
                                &directory,
                                &["readme.md", "readme.markdown", "readme.txt", "readme"],
                                MAX_DOCUMENT_BYTES,
                            ),
                            manage::read_document(
                                &directory,
                                &[
                                    "changelog.md",
                                    "changelog.markdown",
                                    "changelog.txt",
                                    "changelog",
                                ],
                                MAX_DOCUMENT_BYTES,
                            ),
                        )
                    } else {
                        (None, None)
                    };
                    let features = native_osscode_manifest::Manifest::load(&directory)
                        .map(|manifest| manage::features(&manifest))
                        .unwrap_or_default();
                    (readme, changelog, features)
                })
                .await;
            this.update(cx, |this, cx| {
                let still = match &this.selected {
                    Some(Subject::Installed(selected)) => selected == &key,
                    Some(Subject::Marketplace(extension)) => extension.key() == key,
                    Some(Subject::Zed(_)) | None => false,
                };
                if !still {
                    return;
                }
                this.features = features;
                if documents {
                    this.readme = match readme {
                        Some(text) => Loaded::Ready(render_document(text, languages.clone(), cx)),
                        None => Loaded::Failed(
                            "No README was found (or it is larger than 2 MB).".into(),
                        ),
                    };
                    this.changelog = match changelog {
                        Some(text) => Loaded::Ready(render_document(text, languages, cx)),
                        None => Loaded::Failed(
                            "No changelog was found (or it is larger than 2 MB).".into(),
                        ),
                    };
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn select(&mut self, subject: Subject, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&subject) {
            return;
        }
        self.selected = Some(subject.clone());
        self.section = Section::Details;
        self.confirm_uninstall = None;
        self.details = Loaded::Nothing;
        self.readme = Loaded::Loading;
        self.changelog = Loaded::Nothing;
        self.features.clear();
        self.loaded_for = None;
        match subject {
            Subject::Zed(id) => {
                let Some(entry) = self.zed.iter().find(|entry| entry.id == id).cloned() else {
                    self.readme =
                        Loaded::Failed("This extension is not installed any more.".into());
                    cx.notify();
                    return;
                };
                let mut text = format!("# {}\n\n{}\n", entry.name, entry.description);
                if !entry.authors.is_empty() {
                    text.push_str(&format!("\nBy {}.\n", entry.authors));
                }
                text.push_str(
                    "\nThis is a Zed extension (WebAssembly), installed from Zed's own marketplace; it is not a VS Code extension.\n",
                );
                self.readme = Loaded::Ready(render_document(text, self.languages.clone(), cx));
                self.features = entry.provides;
                cx.notify();
                return;
            }
            Subject::Installed(key) => {
                match self
                    .installed
                    .iter()
                    .find(|entry| entry.key == key)
                    .cloned()
                {
                    Some(entry) => self.load_installed(entry, true, cx),
                    None => {
                        self.readme =
                            Loaded::Failed("This extension is not installed any more.".into())
                    }
                }
            }
            Subject::Marketplace(extension) => {
                // What it contributes is known only once it is installed.
                if let Some(entry) = self
                    .installed
                    .iter()
                    .find(|entry| entry.key == extension.key())
                    .cloned()
                {
                    self.load_installed(entry, false, cx);
                }
                let registry = match self.registry.clone() {
                    Ok(registry) => registry,
                    Err(error) => {
                        self.details = Loaded::Failed(error.clone());
                        self.readme =
                            Loaded::Failed(format!("Cannot reach the extension registry: {error}"));
                        cx.notify();
                        return;
                    }
                };
                let languages = self.languages.clone();
                self.details = Loaded::Loading;
                let loading_features = self.loaded_for.is_some();
                self.detail_task = cx.spawn(async move |this, cx| {
                    let asked = extension.clone();
                    let loaded = cx
                        .background_spawn(async move {
                            let details = registry.details(&asked).map_err(|error| error.to_string())?;
                            let text = |url: &Option<String>| {
                                url.as_deref().and_then(|url| registry.text(url, MAX_DOCUMENT_BYTES).ok())
                            };
                            let readme = text(&details.readme_url);
                            let changelog = text(&details.changelog_url);
                            Ok::<_, String>((details, readme, changelog))
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        // Only if this is still what is selected.
                        if this.selected != Some(Subject::Marketplace(extension)) {
                            return;
                        }
                        let _ = loading_features;
                        match loaded {
                            Ok((details, readme, changelog)) => {
                                this.details = Loaded::Ready(details);
                                this.readme = match readme {
                                    Some(text) => Loaded::Ready(render_document(text, languages.clone(), cx)),
                                    None => Loaded::Failed("The registry has no README for it (or it could not be read).".into()),
                                };
                                this.changelog = match changelog {
                                    Some(text) => Loaded::Ready(render_document(text, languages, cx)),
                                    None => Loaded::Failed("The registry has no changelog for it (or it could not be read).".into()),
                                };
                            }
                            Err(error) => {
                                this.details = Loaded::Failed(error.clone());
                                this.readme = Loaded::Failed(format!("Cannot load this extension's page: {error}"));
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                });
            }
        }
        cx.notify();
    }

    /// The Uninstall button was pressed. The first press asks; the extension is
    /// removed by a second one that comes neither too soon (a double click is
    /// one gesture, not a confirmation) nor too late. Whether it was removed.
    fn press_uninstall(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let confirmed = self
            .confirm_uninstall
            .as_ref()
            .is_some_and(|(asked, when)| {
                asked == key && when.elapsed() >= CONFIRM_AFTER && when.elapsed() < CONFIRM_WITHIN
            });
        if confirmed {
            self.confirm_uninstall = None;
            self.extensions
                .update(cx, |extensions, cx| extensions.uninstall(key, cx));
        } else if self
            .confirm_uninstall
            .as_ref()
            .is_none_or(|(asked, when)| asked != key || when.elapsed() >= CONFIRM_WITHIN)
        {
            self.confirm_uninstall = Some((key.to_string(), Instant::now()));
        }
        cx.notify();
        confirmed
    }

    fn install(&mut self, extension: ExtensionRef, cx: &mut Context<Self>) {
        if let Ok(registry) = self.registry.clone() {
            install_extension(self.extensions.clone(), registry, extension, cx);
        }
    }

    /// What the visible list shows, in order (installed: enabled then disabled,
    /// as drawn).
    fn visible_subjects(&self, cx: &App) -> Vec<Subject> {
        match self.list {
            List::Installed => {
                let query = self.query.read(cx).text(cx);
                let matching: Vec<&Entry> = self
                    .installed
                    .iter()
                    .filter(|entry| self.matches_query(entry, &query))
                    .collect();
                matching
                    .iter()
                    .filter(|entry| entry.enabled)
                    .chain(matching.iter().filter(|entry| !entry.enabled))
                    .map(|entry| Subject::Installed(entry.key.clone()))
                    .chain(
                        self.zed
                            .iter()
                            .filter(|entry| self.matches_zed(entry, &query))
                            .map(|entry| Subject::Zed(entry.id.clone())),
                    )
                    .collect()
            }
            List::Marketplace => self
                .results
                .iter()
                .map(|found| Subject::Marketplace(found.extension.clone()))
                .collect(),
        }
    }

    fn select_offset(&mut self, offset: isize, cx: &mut Context<Self>) {
        let subjects = self.visible_subjects(cx);
        if subjects.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|selected| subjects.iter().position(|subject| subject == selected));
        let next = match current {
            Some(current) => {
                (current as isize + offset).clamp(0, subjects.len() as isize - 1) as usize
            }
            None => 0,
        };
        self.select(subjects[next].clone(), cx);
    }

    fn matches_zed(&self, entry: &ZedEntry, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || entry.name.to_lowercase().contains(&query)
            || entry.id.to_lowercase().contains(&query)
            || entry.description.to_lowercase().contains(&query)
    }

    fn matches_query(&self, entry: &Entry, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || entry.title.to_lowercase().contains(&query)
            || entry.key.contains(&query)
            || entry.description.to_lowercase().contains(&query)
    }

    fn render_text_input(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = ThemeSettings::get_global(cx);
        let text_style = TextStyle {
            color: cx.theme().colors().text,
            font_family: settings.ui_font.family.clone(),
            font_features: settings.ui_font.features.clone(),
            font_fallbacks: settings.ui_font.fallbacks.clone(),
            font_size: rems(0.875).into(),
            font_weight: settings.ui_font.weight,
            line_height: relative(1.3),
            ..Default::default()
        };
        EditorElement::new(
            &self.query,
            EditorStyle {
                background: cx.theme().colors().editor_background,
                local_player: cx.theme().players().local(),
                text: text_style,
                ..Default::default()
            },
        )
    }

    /// An icon the registry points to, if it is on the registry's own host: any
    /// other address would be fetched by this editor on the registry's say-so.
    fn market_icon(&self, url: Option<&String>) -> Option<gpui::ImageSource> {
        let registry = self.registry.as_ref().ok()?;
        url.filter(|url| registry.is_own_url(url))
            .map(|url| url.clone().into())
    }

    fn render_icon(
        &self,
        icon: Option<gpui::ImageSource>,
        size: f32,
        cx: &App,
    ) -> impl IntoElement {
        let placeholder_color = cx.theme().colors().element_background;
        let frame = div()
            .size(px(size))
            .flex_none()
            .rounded_md()
            .overflow_hidden()
            .bg(placeholder_color);
        match icon {
            Some(source) => frame.child(
                img(source)
                    .size_full()
                    .object_fit(gpui::ObjectFit::Contain)
                    .with_fallback(move || div().size_full().into_any_element()),
            ),
            None => frame.child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Blocks).color(Color::Muted)),
            ),
        }
    }

    fn render_zed_row(
        &self,
        index: usize,
        entry: &ZedEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.selected == Some(Subject::Zed(entry.id.clone()));
        let id = entry.id.clone();
        let colors = cx.theme().colors().clone();
        h_flex()
            .id(("zed-extension", index))
            .w_full()
            .gap_3()
            .p_2()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| row.bg(colors.element_selected))
            .hover(|row| row.bg(colors.element_hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(Subject::Zed(id.clone()), cx)
            }))
            .child(self.render_icon(None, 40.0, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(entry.name.clone())
                                    .weight(gpui::FontWeight::SEMIBOLD)
                                    .truncate(),
                            )
                            .child(
                                Label::new(format!("v{}", entry.version))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Label::new(entry.description.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(entry.id.to_string())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .child(
                                Label::new("Zed extension")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Accent),
                            )
                            .when(entry.dev, |row| {
                                row.child(
                                    Label::new("dev")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Warning),
                                )
                            }),
                    ),
            )
    }

    /// The page of an installed Zed extension.
    fn render_zed_right(
        &mut self,
        id: Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = cx.theme().colors().clone();
        let Some(entry) = self.zed.iter().find(|entry| entry.id == id).cloned() else {
            return div().into_any_element();
        };
        let key = format!("zed:{}", entry.id);
        let asked = self
            .confirm_uninstall
            .as_ref()
            .is_some_and(|(asked, when)| asked == &key && when.elapsed() < CONFIRM_WITHIN);
        let uninstall_id = entry.id.clone();
        let buttons = h_flex()
            .gap_2()
            .child(
                Button::new(
                    "zed-uninstall",
                    if asked {
                        "Click again to uninstall"
                    } else {
                        "Uninstall"
                    },
                )
                .style(ButtonStyle::Tinted(ui::TintColor::Error))
                .tab_index(0isize)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.press_uninstall_zed(uninstall_id.clone(), cx);
                })),
            )
            .child(
                Button::new("zed-manage", "Zed extensions page")
                    .style(ButtonStyle::Subtle)
                    .tab_index(0isize)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(zed_actions::Extensions::default()), cx)
                    }),
            );
        let section_button =
            |label: &'static str, which: Section, id: &'static str, cx: &mut Context<Self>| {
                Button::new(id, label)
                    .toggle_state(self.section == which)
                    .style(ButtonStyle::Subtle)
                    .tab_index(0isize)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = which;
                        cx.notify();
                    }))
            };
        let body = match self.section {
            Section::Features => self.render_features(),
            _ => self.render_markdown(&self.readme, window, cx),
        };
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .gap_4()
                            .items_start()
                            .child(self.render_icon(None, 72.0, cx))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                Headline::new(entry.name.clone())
                                                    .size(HeadlineSize::Medium),
                                            )
                                            .child(
                                                Label::new(format!("v{}", entry.version))
                                                    .color(Color::Muted),
                                            ),
                                    )
                                    .child(
                                        Label::new(format!("{} · Zed extension", entry.id))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .when(!entry.authors.is_empty(), |column| {
                                        column.child(
                                            Label::new(format!("By {}", entry.authors))
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                    })
                                    .child(Label::new(entry.description.clone()))
                                    .child(buttons)
                                    .when_some(
                                        entry.repository.as_deref().and_then(safe_link),
                                        |column, link| {
                                            column.child(
                                                Button::new("zed-repository", "Repository")
                                                    .style(ButtonStyle::Transparent)
                                                    .label_size(LabelSize::Small)
                                                    .tooltip(Tooltip::text(manage::sanitize(&link)))
                                                    .on_click(move |_, _, cx| {
                                                        if is_web_link(&link) {
                                                            cx.open_url(&link);
                                                        }
                                                    }),
                                            )
                                        },
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(section_button(
                                "Details",
                                Section::Details,
                                "zed-section-details",
                                cx,
                            ))
                            .child(section_button(
                                "Features",
                                Section::Features,
                                "zed-section-features",
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .id("zed-extension-detail")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .child(body),
            )
            .into_any_element()
    }

    /// Uninstall for a Zed extension: the same two-click confirmation.
    fn press_uninstall_zed(&mut self, id: Arc<str>, cx: &mut Context<Self>) -> bool {
        let key = format!("zed:{id}");
        let confirmed = self
            .confirm_uninstall
            .as_ref()
            .is_some_and(|(asked, when)| {
                asked == &key && when.elapsed() >= CONFIRM_AFTER && when.elapsed() < CONFIRM_WITHIN
            });
        if confirmed {
            self.confirm_uninstall = None;
            if let Some(store) = ExtensionStore::try_global(cx) {
                store
                    .update(cx, |store, cx| store.uninstall_extension(id, cx))
                    .detach_and_log_err(cx);
            }
        } else if self
            .confirm_uninstall
            .as_ref()
            .is_none_or(|(asked, when)| asked != &key || when.elapsed() >= CONFIRM_WITHIN)
        {
            self.confirm_uninstall = Some((key, Instant::now()));
        }
        cx.notify();
        confirmed
    }

    fn render_installed_row(
        &self,
        index: usize,
        entry: &Entry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.selected == Some(Subject::Installed(entry.key.clone()));
        let key = entry.key.clone();
        let update = self.updates.get(&entry.key).cloned();
        let colors = cx.theme().colors().clone();
        h_flex()
            .id(("installed-extension", index))
            .w_full()
            .gap_3()
            .p_2()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| row.bg(colors.element_selected))
            .hover(|row| row.bg(colors.element_hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(Subject::Installed(key.clone()), cx)
            }))
            .child(self.render_icon(entry.icon.clone().map(Into::into), 40.0, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(entry.title.clone())
                                    .weight(gpui::FontWeight::SEMIBOLD)
                                    .truncate()
                                    .color(if entry.enabled {
                                        Color::Default
                                    } else {
                                        Color::Disabled
                                    }),
                            )
                            .child(
                                Label::new(format!("v{}", entry.version))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Label::new(entry.description.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(entry.id.clone())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .when(!entry.enabled, |row| {
                                row.child(
                                    Label::new("disabled")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Warning),
                                )
                            })
                            .when_some(update, |row, version| {
                                row.child(
                                    Label::new(format!("update to {version}"))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                )
                            }),
                    ),
            )
    }

    fn render_market_row(
        &self,
        index: usize,
        found: &ExtensionSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let subject = Subject::Marketplace(found.extension.clone());
        let selected = self.selected.as_ref() == Some(&subject);
        let installed = self
            .installed
            .iter()
            .any(|entry| entry.key == found.extension.key());
        let colors = cx.theme().colors().clone();
        let title = found
            .display_name
            .clone()
            .unwrap_or_else(|| found.extension.to_string());
        let extension = found.extension.clone();
        h_flex()
            .id(("marketplace-extension", index))
            .w_full()
            .gap_3()
            .p_2()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| row.bg(colors.element_selected))
            .hover(|row| row.bg(colors.element_hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(Subject::Marketplace(extension.clone()), cx)
            }))
            .child(self.render_icon(self.market_icon(found.icon_url.as_ref()), 40.0, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(manage::sanitize(&title))
                                    .weight(gpui::FontWeight::SEMIBOLD)
                                    .truncate(),
                            )
                            .child(
                                Label::new(format!("v{}", manage::sanitize(&found.version)))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Label::new(manage::sanitize(found.description.as_deref().unwrap_or("")))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(found.extension.to_string())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .child(
                                Label::new(downloads(found.download_count))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .when(found.verified, |row| {
                                row.child(
                                    Label::new("verified")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Success),
                                )
                            })
                            .when(installed, |row| {
                                row.child(
                                    Label::new("installed")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                )
                            }),
                    ),
            )
    }

    fn render_left(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.query.read(cx).text(cx);
        let installed: Vec<Entry> = self
            .installed
            .iter()
            .filter(|entry| self.matches_query(entry, &query))
            .cloned()
            .collect();
        let colors = cx.theme().colors().clone();
        let enabled: Vec<&Entry> = installed.iter().filter(|entry| entry.enabled).collect();
        let disabled: Vec<&Entry> = installed.iter().filter(|entry| !entry.enabled).collect();

        let list: gpui::AnyElement = match self.list {
            List::Installed => {
                let mut rows = v_flex().gap_0p5();
                if installed.is_empty() && self.zed.is_empty() {
                    rows = rows.child(
                        Label::new(if self.installed.is_empty() {
                            "No extension is installed. Open the Marketplace tab to find some."
                        } else {
                            "No installed extension matches."
                        })
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                    );
                }
                let mut index = 0;
                for (heading, group) in [("Enabled", &enabled), ("Disabled", &disabled)] {
                    if group.is_empty() {
                        continue;
                    }
                    rows = rows.child(
                        Label::new(format!("{heading} ({})", group.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .mt_2(),
                    );
                    for entry in group {
                        rows = rows.child(self.render_installed_row(index, entry, cx));
                        index += 1;
                    }
                }
                // The Zed extensions (WebAssembly), from Zed's own marketplace.
                let zed: Vec<ZedEntry> = self
                    .zed
                    .iter()
                    .filter(|entry| self.matches_zed(entry, &query))
                    .cloned()
                    .collect();
                if !zed.is_empty() {
                    rows = rows.child(
                        Label::new(format!("Zed extensions ({})", zed.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .mt_2(),
                    );
                    for (zed_index, entry) in zed.iter().enumerate() {
                        rows = rows.child(self.render_zed_row(zed_index, entry, cx));
                    }
                }
                rows.into_any_element()
            }
            List::Marketplace => {
                let mut rows = v_flex().gap_0p5();
                rows = rows.child(
                    Button::new(
                        "browse-zed-extensions",
                        "Browse Zed extensions (themes, languages, WebAssembly)",
                    )
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(zed_actions::Extensions::default()), cx)
                    }),
                );
                rows = rows.child(match (&self.registry, &self.search) {
                    (Err(error), _) => {
                        Label::new(format!("Cannot reach the extension registry: {error}"))
                            .color(Color::Error)
                            .size(LabelSize::Small)
                    }
                    (_, SearchState::Searching) => Label::new("Searching Open VSX…")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                    (_, SearchState::Failed(error)) => {
                        Label::new(format!("Search failed: {error}"))
                            .color(Color::Error)
                            .size(LabelSize::Small)
                    }
                    (_, SearchState::Done { total }) => {
                        Label::new(format!("{total} extensions on Open VSX"))
                            .color(Color::Muted)
                            .size(LabelSize::XSmall)
                    }
                    (_, SearchState::Idle) => Label::new("Search Open VSX")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                });
                for (index, found) in self.results.clone().iter().enumerate() {
                    rows = rows.child(self.render_market_row(index, found, cx));
                }
                rows.into_any_element()
            }
        };

        v_flex()
            .w(rems(24.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(colors.border)
            .p_2()
            .gap_2()
            .child(
                h_flex()
                    .h_8()
                    .pl_1p5()
                    .pr_2()
                    .gap_2()
                    .border_1()
                    .border_color(colors.border)
                    .rounded_md()
                    .child(Icon::new(IconName::MagnifyingGlass).color(Color::Muted))
                    .child(div().flex_1().child(self.render_text_input(cx))),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(
                            "list-installed",
                            format!("Installed ({})", self.installed.len()),
                        )
                        .toggle_state(self.list == List::Installed)
                        .style(ButtonStyle::Subtle)
                        .on_click(cx.listener(|this, _, _, cx| this.set_list(List::Installed, cx))),
                    )
                    .child(
                        Button::new("list-marketplace", "Marketplace")
                            .toggle_state(self.list == List::Marketplace)
                            .style(ButtonStyle::Subtle)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_list(List::Marketplace, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .id("extension-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
    }

    fn render_markdown(
        &self,
        loaded: &Loaded<Entity<Markdown>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match loaded {
            Loaded::Nothing => div().into_any_element(),
            Loaded::Loading => Label::new("Loading…")
                .color(Color::Muted)
                .into_any_element(),
            Loaded::Failed(message) => Label::new(message.clone())
                .color(Color::Muted)
                .into_any_element(),
            Loaded::Ready(markdown) => {
                let style = MarkdownStyle::themed(MarkdownFont::Preview, window, cx);
                MarkdownElement::new(markdown.clone(), style)
                    .on_url_click(|url, _window, cx| {
                        // A README is the publisher's text: only web links are followed (not
                        // `file:`, nor the editor's own `codoxa://`).
                        if is_web_link(&url) {
                            cx.open_url(&url);
                        }
                    })
                    .into_any_element()
            }
        }
    }

    fn render_features(&self) -> gpui::AnyElement {
        if self.features.is_empty() {
            return Label::new("Nothing it contributes is listed.")
                .color(Color::Muted)
                .into_any_element();
        }
        v_flex()
            .gap_3()
            .children(self.features.iter().map(|group| {
                v_flex()
                    .gap_0p5()
                    .child(Label::new(group.heading.clone()).weight(gpui::FontWeight::SEMIBOLD))
                    .children(group.items.iter().map(|item| {
                        Label::new(item.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    }))
            }))
            .into_any_element()
    }

    fn render_runtime(&self, entry: &Entry) -> gpui::AnyElement {
        let row = |name: &str, value: String| {
            h_flex()
                .gap_3()
                .child(
                    div().w(rems(10.)).child(
                        Label::new(name.to_string())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
                )
                .child(Label::new(value).size(LabelSize::Small))
        };
        v_flex()
            .gap_1()
            .child(row("Kind", entry.kind.to_string()))
            .child(row(
                "State",
                if !entry.enabled {
                    "disabled".into()
                } else if entry.running {
                    "running".into()
                } else {
                    "enabled, nothing to run".into()
                },
            ))
            .when_some(entry.memory_mib, |this, mib| {
                this.child(row("Runtime memory", format!("{mib} MB")))
            })
            .child(row("Requires VS Code", entry.engine.clone()))
            .child(row("Compatibility", entry.compatibility.clone()))
            .child(row("Folder", entry.directory.display().to_string()))
            .into_any_element()
    }

    fn render_right(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let colors = cx.theme().colors().clone();
        let Some(subject) = self.selected.clone() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::Blocks)
                        .size(IconSize::XLarge)
                        .color(Color::Muted),
                )
                .child(Label::new("Select an extension to see its page").color(Color::Muted))
                .into_any_element();
        };
        if let Subject::Zed(id) = &subject {
            return self.render_zed_right(id.clone(), window, cx);
        }
        let installed_entry = match &subject {
            Subject::Installed(key) => self
                .installed
                .iter()
                .find(|entry| &entry.key == key)
                .cloned(),
            Subject::Marketplace(extension) => self
                .installed
                .iter()
                .find(|entry| entry.key == extension.key())
                .cloned(),
            Subject::Zed(_) => None,
        };
        let found = match &subject {
            Subject::Marketplace(extension) => self
                .results
                .iter()
                .find(|found| &found.extension == extension)
                .cloned(),
            Subject::Installed(_) | Subject::Zed(_) => None,
        };
        let details = match &self.details {
            Loaded::Ready(details) => Some(details.clone()),
            _ => None,
        };

        // The header: what the extension is.
        let (title, id, version, description, icon, facts): (
            String,
            String,
            String,
            String,
            Option<gpui::ImageSource>,
            Vec<String>,
        ) = match (&installed_entry, &subject) {
            (Some(entry), Subject::Installed(_)) => (
                entry.title.clone(),
                entry.id.clone(),
                entry.version.clone(),
                entry.description.clone(),
                entry.icon.clone().map(Into::into),
                vec![entry.kind.to_string()],
            ),
            _ => {
                let extension = match &subject {
                    Subject::Marketplace(extension) => extension.clone(),
                    Subject::Installed(_) | Subject::Zed(_) => return div().into_any_element(),
                };
                let title = details
                    .as_ref()
                    .and_then(|details| details.display_name.clone())
                    .or_else(|| found.as_ref().and_then(|found| found.display_name.clone()))
                    .unwrap_or_else(|| extension.to_string());
                let mut facts = Vec::new();
                if let Some(details) = &details {
                    if let Some(publisher) = &details.publisher {
                        facts.push(manage::sanitize(publisher));
                    }
                    facts.push(downloads(details.download_count));
                    if let Some(rating) = details.average_rating {
                        facts.push(format!("★ {rating:.1} ({})", details.review_count));
                    }
                    if let Some(license) = &details.license {
                        facts.push(manage::sanitize(license));
                    }
                }
                (
                    manage::sanitize(&title),
                    extension.to_string(),
                    manage::sanitize(
                        &details
                            .as_ref()
                            .map(|d| d.version.clone())
                            .or_else(|| found.as_ref().map(|f| f.version.clone()))
                            .unwrap_or_default(),
                    ),
                    manage::sanitize(
                        &details
                            .as_ref()
                            .and_then(|d| d.description.clone())
                            .or_else(|| found.as_ref().and_then(|f| f.description.clone()))
                            .unwrap_or_default(),
                    ),
                    self.market_icon(found.as_ref().and_then(|found| found.icon_url.as_ref())),
                    facts,
                )
            }
        };

        // The buttons.
        let mut buttons = h_flex().gap_2();
        match (&installed_entry, &subject) {
            (Some(entry), _) => {
                let key = entry.key.clone();
                let enabled = entry.enabled;
                let update = self.updates.get(&entry.key).cloned();
                let extension = ExtensionRef::parse(&entry.id).ok();
                let installing = self.extensions.read(cx).is_installing(&entry.key);
                buttons = buttons
                    .when_some(update.zip(extension), |buttons, (version, extension)| {
                        buttons.child(
                            Button::new(
                                "update",
                                if installing {
                                    "Updating…".to_string()
                                } else {
                                    format!("Update to {version}")
                                },
                            )
                            .style(ButtonStyle::Filled)
                            .tab_index(0isize)
                            .disabled(installing)
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.install(extension.clone(), cx),
                            )),
                        )
                    })
                    .child(
                        Button::new("toggle-enabled", if enabled { "Disable" } else { "Enable" })
                            .style(if enabled {
                                ButtonStyle::Subtle
                            } else {
                                ButtonStyle::Filled
                            })
                            .tab_index(0isize)
                            .on_click({
                                let key = key.clone();
                                cx.listener(move |this, _, _, cx| {
                                    this.extensions.update(cx, |extensions, cx| {
                                        extensions.set_enabled(&key, !enabled, cx)
                                    });
                                })
                            }),
                    )
                    .child({
                        let asked = self
                            .confirm_uninstall
                            .as_ref()
                            .is_some_and(|(asked, when)| {
                                asked == &entry.key && when.elapsed() < CONFIRM_WITHIN
                            });
                        Button::new(
                            "uninstall",
                            if asked {
                                "Click again to uninstall"
                            } else {
                                "Uninstall"
                            },
                        )
                        .style(ButtonStyle::Tinted(ui::TintColor::Error))
                        .tab_index(0isize)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.press_uninstall(&key, cx);
                        }))
                    });
            }
            (None, Subject::Marketplace(extension)) => {
                let installing = self.extensions.read(cx).is_installing(&extension.key());
                let extension = extension.clone();
                buttons = buttons.child(
                    Button::new(
                        "install",
                        if installing {
                            "Installing…"
                        } else {
                            "Install"
                        },
                    )
                    .style(ButtonStyle::Filled)
                    .tab_index(0isize)
                    .disabled(installing)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.install(extension.clone(), cx)),
                    ),
                );
            }
            _ => {}
        }

        let section_button =
            |label: &'static str, which: Section, id: &'static str, cx: &mut Context<Self>| {
                Button::new(id, label)
                    .toggle_state(self.section == which)
                    .style(ButtonStyle::Subtle)
                    .tab_index(0isize)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = which;
                        this.confirm_uninstall = None;
                        cx.notify();
                    }))
            };
        let tabs = h_flex()
            .gap_1()
            .child(section_button(
                "Details",
                Section::Details,
                "section-details",
                cx,
            ))
            .child(section_button(
                "Features",
                Section::Features,
                "section-features",
                cx,
            ))
            .child(section_button(
                "Changelog",
                Section::Changelog,
                "section-changelog",
                cx,
            ))
            .when(installed_entry.is_some(), |tabs| {
                tabs.child(section_button(
                    "Runtime",
                    Section::Runtime,
                    "section-runtime",
                    cx,
                ))
            });

        let body = match self.section {
            Section::Details => self.render_markdown(&self.readme, window, cx),
            Section::Changelog => self.render_markdown(&self.changelog, window, cx),
            Section::Features => match (&installed_entry, &self.features) {
                (None, _) => Label::new("Install the extension to see what it contributes.")
                    .color(Color::Muted)
                    .into_any_element(),
                _ => self.render_features(),
            },
            Section::Runtime => match &installed_entry {
                Some(entry) => self.render_runtime(entry),
                None => Label::new("Install the extension to see how it runs here.")
                    .color(Color::Muted)
                    .into_any_element(),
            },
        };

        let categories: Vec<String> = details
            .as_ref()
            .map(|details| {
                details
                    .categories
                    .iter()
                    .take(MAX_CATEGORIES)
                    .map(|category| manage::sanitize(category))
                    .collect()
            })
            .unwrap_or_default();
        let links: Vec<(&'static str, String)> = details
            .as_ref()
            .map(|details| {
                [
                    ("Repository", &details.repository),
                    ("Homepage", &details.homepage),
                    ("Report an issue", &details.bugs),
                ]
                .into_iter()
                .filter_map(|(label, link)| {
                    link.as_deref()
                        .and_then(safe_link)
                        .map(|link| (label, link))
                })
                .collect()
            })
            .unwrap_or_default();

        v_flex()
            .size_full()
            .min_w_0()
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .gap_4()
                            .items_start()
                            .child(self.render_icon(icon, 72.0, cx))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(Headline::new(title).size(HeadlineSize::Medium))
                                            .child(
                                                Label::new(format!("v{version}"))
                                                    .color(Color::Muted),
                                            ),
                                    )
                                    .child(
                                        Label::new(id).size(LabelSize::Small).color(Color::Muted),
                                    )
                                    .when(!facts.is_empty(), |column| {
                                        column.child(
                                            Label::new(facts.join("  ·  "))
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                    })
                                    .child(Label::new(description))
                                    .when(!categories.is_empty(), |column| {
                                        column.child(
                                            Label::new(categories.join("  ·  "))
                                                .size(LabelSize::XSmall)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .child(buttons)
                                    .when(!links.is_empty(), |column| {
                                        column.child(h_flex().gap_3().children(
                                            links.into_iter().enumerate().map(
                                                |(index, (label, link))| {
                                                    Button::new(("link", index), label)
                                                        .style(ButtonStyle::Transparent)
                                                        .label_size(LabelSize::Small)
                                                        .tooltip(Tooltip::text(manage::sanitize(
                                                            &link,
                                                        )))
                                                        .on_click(move |_, _, cx| {
                                                            if is_web_link(&link) {
                                                                cx.open_url(&link);
                                                            }
                                                        })
                                                },
                                            ),
                                        ))
                                    }),
                            ),
                    )
                    .when_some(
                        installed_entry.as_ref().filter(|entry| {
                            !entry.compatibility.is_empty()
                                && entry.compatibility.starts_with("May not")
                        }),
                        |column, entry| {
                            column.child(
                                Label::new(entry.compatibility.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                            )
                        },
                    )
                    .child(tabs),
            )
            .child(
                div()
                    .id("extension-detail")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .child(body),
            )
            .into_any_element()
    }
}

/// A README, ready to draw: cut when it is huge (its element tree is rebuilt at
/// each frame), parsed in the background by the markdown crate.
fn render_document(
    text: String,
    languages: Option<Arc<LanguageRegistry>>,
    cx: &mut App,
) -> Entity<Markdown> {
    // The HTML a README mixes with its Markdown is turned into Markdown first.
    let mut text = crate::readme_html::html_to_markdown(&text);
    if text.len() > MAX_RENDERED_DOCUMENT {
        let mut end = MAX_RENDERED_DOCUMENT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n\n*…the rest of this document is not shown.*");
    }
    cx.new(|cx| Markdown::new(SharedString::from(text), languages, None, cx))
}

/// A link from the registry that is safe to show and to open: https, of a
/// reasonable length, with nothing in it that could disguise it.
fn safe_link(link: &str) -> Option<String> {
    let rest = link.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let plain = link.len() <= 2048
        && !link.chars().any(|character| {
            character.is_control() || character.is_whitespace() || is_direction(character)
        })
        && !authority.contains('@')
        && authority.contains('.');
    plain.then(|| link.to_string())
}

fn is_direction(character: char) -> bool {
    matches!(character, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Whether a link is one to follow from text a publisher wrote.
fn is_web_link(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn downloads(count: u64) -> String {
    match count {
        0..=999 => format!("{count} downloads"),
        1_000..=999_999 => format!("{:.1}k downloads", count as f64 / 1_000.0),
        _ => format!("{:.1}M downloads", count as f64 / 1_000_000.0),
    }
}

impl Render for VsCodeExtensionsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .key_context("VsCodeExtensionsPage")
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| this.select_offset(1, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectPrevious, _, cx| this.select_offset(-1, cx)),
            )
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_left(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_right(window, cx)),
            )
    }
}

impl EventEmitter<ItemEvent> for VsCodeExtensionsPage {}

impl Focusable for VsCodeExtensionsPage {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.read(cx).focus_handle(cx)
    }
}

impl Item for VsCodeExtensionsPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "VS Code Extensions".into()
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
impl VsCodeExtensionsPage {
    pub(crate) fn installed_summary(&self) -> Vec<(String, bool)> {
        self.installed
            .iter()
            .map(|entry| (entry.key.clone(), entry.enabled))
            .collect()
    }

    pub(crate) fn selected_key(&self) -> Option<String> {
        match &self.selected {
            Some(Subject::Installed(key)) => Some(key.clone()),
            Some(Subject::Marketplace(extension)) => Some(extension.key()),
            Some(Subject::Zed(id)) => Some(id.to_string()),
            None => None,
        }
    }

    pub(crate) fn feature_headings(&self) -> Vec<String> {
        self.features
            .iter()
            .map(|group| group.heading.clone())
            .collect()
    }

    fn state<T>(loaded: &Loaded<T>) -> &'static str {
        match loaded {
            Loaded::Nothing => "nothing",
            Loaded::Loading => "loading",
            Loaded::Ready(_) => "ready",
            Loaded::Failed(_) => "failed",
        }
    }

    pub(crate) fn readme_state(&self) -> &'static str {
        Self::state(&self.readme)
    }

    pub(crate) fn changelog_state(&self) -> &'static str {
        Self::state(&self.changelog)
    }

    pub(crate) fn details_version(&self) -> Option<String> {
        match &self.details {
            Loaded::Ready(details) => Some(details.version.clone()),
            _ => None,
        }
    }

    pub(crate) fn update_for(&self, key: &str) -> Option<String> {
        self.updates.get(key).cloned()
    }

    pub(crate) fn is_from_registry(&self, key: &str) -> bool {
        self.installed
            .iter()
            .any(|entry| entry.key == key && entry.from_registry)
    }

    pub(crate) fn recheck_updates_for_test(&mut self, cx: &mut Context<Self>) {
        self.check_updates(cx);
    }

    pub(crate) fn press_uninstall_for_test(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        self.press_uninstall(key, cx)
    }

    pub(crate) fn result_keys(&self) -> Vec<String> {
        self.results
            .iter()
            .map(|found| found.extension.key())
            .collect()
    }

    pub(crate) fn showing_marketplace(&self) -> bool {
        self.list == List::Marketplace
    }

    pub(crate) fn select_installed(&mut self, key: &str, cx: &mut Context<Self>) {
        self.select(Subject::Installed(key.to_string()), cx);
    }

    pub(crate) fn select_marketplace(&mut self, extension: ExtensionRef, cx: &mut Context<Self>) {
        self.select(Subject::Marketplace(extension), cx);
    }

    pub(crate) fn install_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(Subject::Marketplace(extension)) = self.selected.clone() {
            self.install(extension, cx);
        }
    }

    pub(crate) fn type_query(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.query
            .update(cx, |query, cx| query.set_text(text, window, cx));
    }

    pub(crate) fn show_section(&mut self, which: &str, cx: &mut Context<Self>) {
        self.section = match which {
            "features" => Section::Features,
            "changelog" => Section::Changelog,
            "runtime" => Section::Runtime,
            _ => Section::Details,
        };
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_links_are_followed() {
        assert!(is_web_link("https://example.com/a"));
        assert!(is_web_link("http://example.com"));
        for refused in [
            "file:///etc/passwd",
            "codoxa://settings",
            "zed://x",
            "javascript:alert(1)",
            "//example.com",
            "HTTPS://X",
        ] {
            assert!(!is_web_link(refused), "{refused}");
        }
    }

    #[test]
    fn download_counts_are_short() {
        assert_eq!(downloads(999), "999 downloads");
        assert_eq!(downloads(1_500), "1.5k downloads");
        assert_eq!(downloads(9_337_378), "9.3M downloads");
    }

    #[test]
    fn registry_links_are_followed_only_when_plain_https() {
        assert!(safe_link("https://github.com/acme/pack").is_some());
        for refused in [
            "http://github.com/x",
            "https://user@github.com/x",
            "https://github.com/x y",
            "https://github.com/\u{202e}x",
            "https://github.com/\u{7}x",
            "https://localhost/x",
            "javascript:alert(1)",
            &format!("https://github.com/{}", "a".repeat(3000)),
        ] {
            assert!(safe_link(refused).is_none(), "{refused}");
        }
    }
}
