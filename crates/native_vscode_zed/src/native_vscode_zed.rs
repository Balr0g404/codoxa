//! VS Code extensions in Codoxa (PLAN.md M15–M16): the adapter between the
//! editor and `native-osscode-host`.
//!
//! Extensions installed under `<data dir>/vscode-extensions` are started in a
//! JS runtime by the host. What they contribute to the command palette
//! (`contributes.commands`) is listed there, and running one activates its
//! extension if needed. What they show (`window.showInformationMessage`...)
//! becomes a toast in the active window.
//!
//! "VS Code: Install Extension" searches Open VSX (or the registry named by
//! `CODOXA_OPENVSX_ENDPOINT`), and installs the chosen extension after
//! checking its download (see `native-osscode-registry`).
//!
//! To bind a key to an extension's command, give the action its argument in
//! the keymap:
//!
//! ```json
//! { "bindings": { "ctrl-alt-h": ["vscode::ExecuteCommand", { "command": "helloWorld.sayHello" }] } }
//! ```

mod install_modal;
mod registry_http;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use command_palette_hooks::{ExtensionCommand, GlobalExtensionCommands};
use editor::Editor;
use futures::StreamExt as _;
use futures::lock::Mutex;
use gpui::{
    Action, App, AppContext as _, AsyncApp, Context, ElementId, Entity, Global, SharedString, Task,
    WeakEntity, Window, actions,
};
use native_osscode_api::decoration::{Decoration, DecorationHost, DecorationStyle};
use native_osscode_api::workspace::language::Diagnostic;
use native_osscode_api::workspace::{Uri, WorkspaceEdit};
use native_osscode_api::{
    Answer, Ask, CommandHost, EditOutcome, EditorHost, LanguageHost, MessageSeverity, PromptHost,
    WindowHost, WorkspaceHost,
};
use native_osscode_core::{ExtensionHost, HostReply, Notifications};
use native_osscode_lsp::Hub;
use native_osscode_manifest::{ActivationEvent, CommandContribution, Manifest, ProductVersion};
use native_osscode_platform::NativePlatform;
use native_osscode_registry::{
    DEFAULT_ENDPOINT, ExtensionRef, OpenVsx, RegistryError, ReleaseQuery, install,
};
use native_osscode_runtime::{NodeRuntime, VSCODE_API_VERSION};
use native_osscode_vsix::{IfInstalled, Installer};
use schemars::JsonSchema;
use serde::Deserialize;
use util::ResultExt as _;
use workspace::{MultiWorkspace, Toast, Workspace, notifications::NotificationId};

/// Runs a command contributed by a VS Code extension.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = vscode)]
#[serde(deny_unknown_fields)]
pub struct ExecuteCommand {
    pub command: Arc<str>,
}

actions!(
    vscode,
    [
        /// Reloads the VS Code extensions installed on disk.
        ReloadExtensions,
        /// Searches Open VSX and installs a VS Code extension.
        InstallExtension,
        /// Formats the file with a formatter from an installed VS Code extension.
        FormatDocument,
        /// Lists the installed VS Code extensions: enable, disable, uninstall.
        ManageExtensions,
        /// Opens the extensions view on the Open VSX Marketplace.
        OpenMarketplace
    ]
);

mod bridge;
mod decorations;
mod editors;
mod extensions_page;
mod format;
mod manage;
mod prompts;
mod readme_html;
mod themes;

struct GlobalLanguages(Arc<language::LanguageRegistry>);

impl Global for GlobalLanguages {}

pub(crate) struct GlobalVsCodeExtensions(pub(crate) Entity<VsCodeExtensions>);

impl Global for GlobalVsCodeExtensions {}

struct VsCodeMessage;

/// Longest message shown, in characters: an extension decides what it says.
const MAX_MESSAGE_CHARACTERS: usize = 400;
/// Toasts one extension may have on screen at once; older ones are replaced.
const TOASTS_PER_EXTENSION: usize = 4;
/// How many notifications are applied before the loop gives the UI a turn.
const NOTIFICATIONS_PER_TURN: usize = 32;

struct Running {
    /// Told apart from a reloaded copy of the same extension.
    generation: usize,
    /// `publisher.name`.
    id: String,
    host: Arc<ExtensionHost>,
    commands: Vec<CommandContribution>,
    /// Activation is one request at a time (see `ExtensionHost::activate_on`).
    activation: Arc<Mutex<()>>,
    /// Dropped with the extension: they stop applying what it does.
    _tasks: Vec<Task<()>>,
    /// Where its language features are served to the language servers.
    hub: Arc<Hub>,
}

impl Running {
    /// Names this run of the extension: what an older one drew goes without
    /// taking what a newer one draws.
    fn owner(&self) -> String {
        decoration_owner(&self.id, self.generation)
    }
}

fn decoration_owner(id: &str, generation: usize) -> String {
    format!("{id}#{generation}")
}

impl Drop for Running {
    fn drop(&mut self) {
        self.hub.remove_host_of(&self.id, &self.host);
    }
}

#[derive(Default)]
struct VsCodeExtensions {
    running: Vec<Running>,
    /// The running extensions' language features, for the language servers.
    hub: Arc<Hub>,
    /// The names of the themes each extension (`publisher.name`) contributed.
    themes: std::collections::HashMap<String, Vec<SharedString>>,
    /// Lower-cased `publisher.name` of the extensions the person disabled.
    disabled: HashSet<String>,
    /// Extensions being installed now (lower-cased `publisher.name`).
    installing: HashSet<String>,
    /// What the registry said was the newest version of an extension, and when:
    /// the extensions view asks once in a while, not at every opening.
    latest_versions: std::collections::HashMap<String, (std::time::Instant, Option<String>)>,
    generation: usize,
}

/// The extensions in an extensions folder: its subfolders with a readable
/// manifest. Symlinks (they could point anywhere) and hidden folders (the
/// installer's temporary and backup folders) are not extensions.
fn installed_extensions(entries: std::fs::ReadDir) -> Vec<(PathBuf, Manifest)> {
    entries
        .flatten()
        .filter(|entry| {
            !entry.file_name().to_string_lossy().starts_with('.')
                && entry
                    .file_type()
                    .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
        })
        .filter_map(|entry| {
            let path = entry.path();
            let manifest = Manifest::load(&path).ok()?;
            Some((path, manifest))
        })
        .collect()
}

/// Deletes what an interrupted uninstall left (`.trash-*` folders), in the
/// background.
fn remove_leftover_trash(directory: &Path, cx: &mut App) {
    let leftovers: Vec<PathBuf> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_name().to_string_lossy().starts_with(".trash-")
                && entry
                    .file_type()
                    .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
        })
        .map(|entry| entry.path())
        .collect();
    if !leftovers.is_empty() {
        cx.background_spawn(async move {
            for folder in leftovers {
                std::fs::remove_dir_all(&folder).log_err();
            }
        })
        .detach();
    }
}

/// Reads what is installed (blocking: files), without what runs: for a
/// background task. The newest version of each extension, sorted by title.
pub(crate) fn scan_entries() -> Vec<manage::Entry> {
    let Ok(entries) = std::fs::read_dir(extensions_dir()) else {
        return Vec::new();
    };
    let disabled = manage::load_disabled();
    let mut found = installed_extensions(entries);
    found.sort_by(|(_, a), (_, b)| compare_versions(&b.version, &a.version));
    let mut seen = HashSet::new();
    let mut list: Vec<_> = found
        .iter()
        .filter(|(_, manifest)| seen.insert(manifest.id().key()))
        .map(|(path, manifest)| {
            manage::entry(
                path,
                manifest,
                !disabled.contains(&manifest.id().key()),
                false,
                None,
            )
        })
        .collect();
    list.sort_by_key(|entry| entry.title.to_lowercase());
    list
}

/// Removes the other installed versions of the extension just installed in
/// `location`: only one runs, and they would pile up.
fn remove_other_versions(location: &Path, manifest: &Manifest) {
    let Ok(entries) = std::fs::read_dir(extensions_dir()) else {
        return;
    };
    for (path, other) in installed_extensions(entries) {
        if path != location && other.id() == manifest.id() {
            std::fs::remove_dir_all(&path).log_err();
        }
    }
}

/// Orders versions by their numeric parts (`1.10.0` after `1.9.0`); a
/// pre-release suffix sorts before the release it precedes.
/// Orders two versions as semver does, as far as extensions need: numbers
/// compare as numbers and a missing number is zero (`1.2` is `1.2.0`), build
/// metadata (`+4`) does not count, and a pre-release (`-beta.2`) is older than
/// its release, pre-releases being ordered by their identifiers.
pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    struct Parsed {
        numbers: Vec<u64>,
        pre: Vec<String>,
    }
    let parse = |version: &str| -> Parsed {
        let without_build = version.split('+').next().unwrap_or(version);
        let (release, pre) = without_build.split_once('-').unwrap_or((without_build, ""));
        let mut numbers: Vec<u64> = release
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        while numbers.len() > 1 && numbers.last() == Some(&0) {
            numbers.pop();
        }
        Parsed {
            numbers,
            pre: pre
                .split('.')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect(),
        }
    };
    let (a, b) = (parse(a), parse(b));
    a.numbers
        .cmp(&b.numbers)
        .then_with(|| match (a.pre.is_empty(), b.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (left, right) in a.pre.iter().zip(&b.pre) {
                    let order = match (left.parse::<u64>(), right.parse::<u64>()) {
                        (Ok(x), Ok(y)) => x.cmp(&y),
                        // Numbers come before words.
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => left.cmp(right),
                    };
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                a.pre.len().cmp(&b.pre.len())
            }
        })
}

/// Where VS Code extensions are installed.
pub fn extensions_dir() -> PathBuf {
    paths::data_dir().join("vscode-extensions")
}

/// The `runtimes` folder of `native-osscode-host`: named by
/// `CODOXA_VSCODE_RUNTIMES_DIR`, else next to the executable. Development
/// builds also look in the sibling checkout.
fn runtimes_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CODOXA_VSCODE_RUNTIMES_DIR") {
        return Some(PathBuf::from(dir));
    }
    // In an installation: `bin/runtimes`, or `runtimes` beside `bin`.
    let installation = std::env::current_exe().ok().and_then(|executable| {
        let bin = executable.parent()?.to_path_buf();
        [bin.join("runtimes"), bin.parent()?.join("runtimes")]
            .into_iter()
            .find(|dir| dir.join("node").join("host.js").is_file())
    });
    if installation.is_some() {
        return installation;
    }
    #[cfg(debug_assertions)]
    {
        return Some(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../native-osscode-host/runtimes"),
        );
    }
    #[cfg(not(debug_assertions))]
    None
}

pub fn init(languages: Arc<language::LanguageRegistry>, cx: &mut App) {
    cx.set_global(GlobalLanguages(languages.clone()));
    decorations::init(cx);
    let extensions = start_extensions(cx);
    let hub = extensions.read(cx).hub.clone();
    observe_editors(hub.clone(), cx);
    cx.set_global(GlobalVsCodeExtensions(extensions));
    start_language_server(languages, hub, cx);
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &FormatDocument, window, cx| {
            format::run(workspace, window, cx)
        });
        workspace.register_action(|workspace, _: &ManageExtensions, window, cx| {
            open_extensions_page(workspace, false, window, cx);
        });
        workspace.register_action(|workspace, _: &OpenMarketplace, window, cx| {
            open_extensions_page(workspace, true, window, cx);
        });
        workspace.register_action(|workspace, _: &InstallExtension, window, cx| {
            let extensions = cx.global::<GlobalVsCodeExtensions>().0.clone();
            match open_vsx(cx) {
                Ok(registry) => workspace.toggle_modal(window, cx, |window, cx| {
                    install_modal::InstallExtensionModal::new(extensions, registry, window, cx)
                }),
                Err(error) => show_message(
                    cx,
                    MessageSeverity::Error,
                    format!("Cannot reach the extension registry: {error}"),
                ),
            }
        });
    })
    .detach();
}

/// Extensions hear of the editors, and draw in them.
fn observe_editors(hub: Arc<Hub>, cx: &mut App) {
    cx.observe_new({
        let hub = hub.clone();
        move |_: &mut Workspace, window, cx| {
            if let Some(window) = window {
                editors::observe(hub.clone(), window, cx);
            }
        }
    })
    .detach();
    cx.observe_new(move |_: &mut Editor, window, cx| {
        let Some(window) = window else {
            return;
        };
        editors::observe_editor(hub.clone(), window, cx);
        // Once it is built: it cannot be read from here.
        let editor = cx.entity();
        cx.defer(move |cx| decorations::add_editor(&editor, cx));
    })
    .detach();
}

/// The extensions view, in a tab of the active pane (the one already open, if
/// any).
fn open_extensions_page(
    workspace: &mut Workspace,
    marketplace: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // In any pane: a second page would check for updates again.
    let existing = workspace.panes().iter().find_map(|pane| {
        pane.read(cx)
            .items()
            .find_map(|item| item.downcast::<extensions_page::VsCodeExtensionsPage>())
    });
    if let Some(existing) = existing {
        if marketplace {
            existing.update(cx, |page, cx| page.show_marketplace(cx));
        }
        workspace.activate_item(&existing, true, true, window, cx);
        return;
    }
    let extensions = cx.global::<GlobalVsCodeExtensions>().0.clone();
    let languages = cx
        .try_global::<GlobalLanguages>()
        .map(|global| global.0.clone());
    let registry = open_vsx(cx).map_err(|error| error.to_string());
    let page = cx.new(|cx| {
        extensions_page::VsCodeExtensionsPage::new(
            extensions,
            languages,
            registry,
            Some(marketplace),
            window,
            cx,
        )
    });
    workspace.add_item_to_active_pane(Box::new(page), None, true, window, cx);
}

/// Every language gets the language server that serves the extensions' language
/// features; without the relay program or the socket there is none, and the
/// extensions still serve commands, themes and Format Document.
fn start_language_server(languages: Arc<language::LanguageRegistry>, hub: Arc<Hub>, cx: &mut App) {
    let Some(relay) = bridge::relay_binary() else {
        log::info!(
            "no native-osscode-lsp next to Codoxa (or in CODOXA_VSCODE_LSP_BIN): no VS Code language server"
        );
        return;
    };
    match bridge::serve(hub) {
        Ok(socket) => {
            let to_remove = socket.clone();
            cx.on_app_quit(move |_| {
                std::fs::remove_file(&to_remove).ok();
                async {}
            })
            .detach();
            let adapter = Arc::new(bridge::VsCodeBridge::new(relay, socket));
            bridge::register_everywhere(languages, adapter, cx);
        }
        Err(error) => log::error!("the VS Code language server socket: {error:#}"),
    }
}

/// The registry extensions are installed from: Open VSX, or the one
/// `CODOXA_OPENVSX_ENDPOINT` names (a private registry, a mirror). Only the
/// configured registry's own host may be a local one.
fn open_vsx(cx: &App) -> Result<Arc<OpenVsx>, RegistryError> {
    let configured = std::env::var("CODOXA_OPENVSX_ENDPOINT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let endpoint = configured.as_deref().unwrap_or(DEFAULT_ENDPOINT);
    let configured_host = configured
        .as_deref()
        .and_then(|endpoint| url::Url::parse(endpoint).ok())
        .and_then(|endpoint| endpoint.host_str().map(str::to_owned));
    let http = Arc::new(registry_http::EditorHttp::new(
        cx.http_client(),
        cx.background_executor().clone(),
        configured_host,
    ));
    if configured.is_some() {
        OpenVsx::new_allowing_loopback_http(endpoint, http).map(Arc::new)
    } else {
        OpenVsx::new(endpoint, http).map(Arc::new)
    }
}

/// Looks up the newest installable version of `extension`, downloads and
/// verifies it, installs it, and starts it. Progress and the outcome are
/// toasts.
pub(crate) fn install_extension(
    extensions: Entity<VsCodeExtensions>,
    registry: Arc<OpenVsx>,
    extension: ExtensionRef,
    cx: &mut App,
) {
    // One install of an extension at a time: two would write the same files.
    let key = extension.key();
    let started = extensions.update(cx, |extensions, cx| {
        let started = extensions.installing.insert(key.clone());
        cx.notify();
        started
    });
    if !started {
        show_message(
            cx,
            MessageSeverity::Information,
            format!("{extension} is already being installed"),
        );
        return;
    }
    show_toast(
        cx,
        MessageSeverity::Information,
        format!("Installing {extension} from Open VSX…"),
        ToastSlot::Progress,
    );
    let mut installer = Installer::new(extensions_dir());
    let product = ProductVersion::parse(VSCODE_API_VERSION);
    if let Some(product) = product {
        installer = installer.with_product(product);
    }
    let scratch = paths::data_dir().join("vscode-downloads");
    let finished_key = key.clone();
    cx.spawn(async move |cx| {
        let outcome = cx
            .background_spawn(async move {
                let mut query = ReleaseQuery::latest(extension);
                query.product = product;
                let release = registry
                    .release(&query)
                    .map_err(|error| error.to_string())?;
                install(
                    &registry,
                    &installer,
                    &scratch,
                    &release,
                    IfInstalled::Replace,
                )
                .map_err(|error| format!("{} {}: {error}", release.extension, release.version))
            })
            .await;
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| {
                extensions.installing.remove(&finished_key);
                cx.notify();
            });
            match outcome {
                Ok(installed) => {
                    let location = installed.extension.location.clone();
                    // Remembered, so that updates are looked for only where this
                    // extension came from (not for a VSIX someone sideloaded).
                    std::fs::write(location.join(manage::ORIGIN_FILE), "open-vsx").log_err();
                    let started = extensions.update(cx, |extensions, cx| {
                        extensions.installed(&location, &installed.extension.manifest, cx)
                    });
                    let mut text = format!(
                        "Installed {} {}",
                        installed.release.extension, installed.release.version
                    );
                    match started {
                        Ok(true) => {}
                        Ok(false) => {
                            text.push_str(" (it has no code to run; its themes are available)")
                        }
                        Err(error) => text.push_str(&format!(" but it did not start: {error:#}")),
                    }
                    let missing: Vec<&String> = installed
                        .release
                        .dependencies
                        .iter()
                        .chain(&installed.release.bundled_extensions)
                        .collect();
                    if !missing.is_empty() {
                        let names: Vec<&str> = missing.iter().map(|name| name.as_str()).collect();
                        text.push_str(&format!(". Not installed with it: {}", names.join(", ")));
                    }
                    show_message(cx, MessageSeverity::Information, text);
                }
                Err(error) => show_message(
                    cx,
                    MessageSeverity::Error,
                    format!("Cannot install: {error}"),
                ),
            }
        });
    })
    .detach();
}

fn start_extensions(cx: &mut App) -> gpui::Entity<VsCodeExtensions> {
    let extensions = cx.new(|_| VsCodeExtensions::default());

    GlobalExtensionCommands::set(cx, {
        let extensions = extensions.clone();
        move |cx| extensions.read(cx).palette_commands()
    });

    cx.on_action({
        let extensions = extensions.clone();
        move |action: &ExecuteCommand, cx| {
            let command = action.command.clone();
            extensions.update(cx, |extensions, cx| extensions.execute(command, cx));
        }
    });
    cx.on_action({
        let extensions = extensions.clone();
        move |_: &ReloadExtensions, cx| {
            extensions.update(cx, |extensions, cx| extensions.reload(cx));
        }
    });

    extensions.update(cx, |extensions, cx| extensions.reload(cx));
    extensions
}

impl VsCodeExtensions {
    /// Every installed extension's contributed commands, as the palette shows
    /// them: `Category: Title`.
    fn palette_commands(&self) -> Vec<ExtensionCommand> {
        self.running
            .iter()
            .flat_map(|running| &running.commands)
            .map(|command| ExtensionCommand {
                name: match &command.category {
                    Some(category) => format!("{category}: {}", command.title),
                    None => command.title.clone(),
                },
                action: ExecuteCommand {
                    command: command.command.as_str().into(),
                }
                .boxed_clone(),
            })
            .collect()
    }

    pub(crate) fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// The running extensions, as formatting needs them.
    pub(crate) fn formatters(&self) -> Vec<format::Formatter> {
        self.running
            .iter()
            .map(|running| format::Formatter {
                host: running.host.clone(),
                activation: running.activation.clone(),
            })
            .collect()
    }

    /// The installed extensions, as the manager lists them (the newest
    /// version of each), sorted by title.
    /// The installed extensions, as the manager lists them (the newest
    /// version of each), sorted by title.
    pub(crate) fn entries(&self) -> Vec<manage::Entry> {
        let mut list = scan_entries();
        self.apply_running(&mut list);
        list
    }

    /// Which of `entries` run, and what their runtime costs.
    pub(crate) fn apply_running(&self, entries: &mut [manage::Entry]) {
        for entry in entries {
            let running = self
                .running
                .iter()
                .find(|running| running.id.to_lowercase() == entry.key);
            entry.running = running.is_some();
            entry.memory_mib = running
                .and_then(|running| running.host.pid())
                .and_then(manage::resident_mib);
        }
    }

    /// The directory and manifest of the newest installed version of `key`.
    fn installed_copy(key: &str) -> Option<(PathBuf, Manifest)> {
        let entries = std::fs::read_dir(extensions_dir()).ok()?;
        installed_extensions(entries)
            .into_iter()
            .filter(|(_, manifest)| manifest.id().key() == key)
            .max_by(|(_, a), (_, b)| compare_versions(&a.version, &b.version))
    }

    /// Changes the disabled set as it is on disk now (another window may have
    /// changed it), saves it, and keeps it. Whether `change` did anything. On
    /// a failed save nothing changes.
    fn update_disabled(
        &mut self,
        change: impl FnOnce(&mut HashSet<String>) -> bool,
    ) -> Result<bool> {
        let mut disabled = manage::load_disabled();
        let changed = change(&mut disabled);
        if changed {
            manage::save_disabled(&disabled).context("saving the disabled extensions")?;
        }
        self.disabled = disabled;
        Ok(changed)
    }

    /// Drops the running extensions that `gone` names, and what they drew.
    fn forget(&mut self, gone: impl Fn(&Running) -> bool, cx: &mut Context<Self>) {
        self.running.retain(|running| {
            if gone(running) {
                decorations::remove_extension(&running.owner(), cx);
                return false;
            }
            true
        });
    }

    /// Stops `key`: its runtime is shut down (not just forgotten: a running
    /// command holds the host) and its themes removed.
    fn stop(&mut self, key: &str, cx: &mut Context<Self>) {
        let (stopped, running): (Vec<_>, Vec<_>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|running| running.id.to_lowercase() == key);
        self.running = running;
        for stopped in stopped {
            decorations::remove_extension(&stopped.owner(), cx);
            let host = stopped.host.clone();
            drop(stopped);
            cx.background_spawn(async move {
                host.shutdown().await.log_err();
            })
            .detach();
        }
        for (id, names) in std::mem::take(&mut self.themes) {
            if id.to_lowercase() == key {
                themes::unregister(&names, cx);
            } else {
                self.themes.insert(id, names);
            }
        }
    }

    /// Enables or disables an installed extension, now and for the next start.
    pub(crate) fn set_enabled(&mut self, key: &str, enabled: bool, cx: &mut Context<Self>) {
        let changed = self.update_disabled(|disabled| {
            if enabled {
                disabled.remove(key)
            } else {
                disabled.insert(key.to_string())
            }
        });
        match changed {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                log::error!("{error:#}");
                show_message(
                    cx,
                    MessageSeverity::Error,
                    format!("Cannot change the extension: {error:#}"),
                );
                return;
            }
        }
        self.stop(key, cx);
        if enabled && let Some((path, manifest)) = Self::installed_copy(key) {
            self.register_themes(&path, &manifest, cx);
            if let Err(error) = self.start(&path, cx) {
                show_message(
                    cx,
                    MessageSeverity::Error,
                    format!("Cannot start {}: {error:#}", manifest.id()),
                );
            }
        }
        theme_settings::reload_theme(cx);
        cx.notify();
    }

    /// Removes every installed version of an extension. The folders are
    /// renamed out of the way first (instant, and a failure leaves the
    /// extension where it was), then deleted in the background.
    pub(crate) fn uninstall(&mut self, key: &str, cx: &mut Context<Self>) {
        self.stop(key, cx);
        let root = extensions_dir();
        let mut trash = Vec::new();
        let mut failures = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&root) {
            for (path, manifest) in installed_extensions(entries) {
                if manifest.id().key() != key {
                    continue;
                }
                let moved = root.join(format!(
                    ".trash-{}-{}",
                    std::process::id(),
                    trash.len() + failures.len()
                ));
                match std::fs::rename(&path, &moved) {
                    Ok(()) => trash.push(moved),
                    Err(error) => failures.push(format!("{}: {error}", path.display())),
                }
            }
        }
        // What could not be removed stays installed but off, so that the next
        // start does not bring back half an extension.
        let outcome = self.update_disabled(|disabled| {
            if failures.is_empty() {
                disabled.remove(key)
            } else {
                disabled.insert(key.to_string())
            }
        });
        outcome.log_err();
        cx.background_spawn(async move {
            for folder in trash {
                std::fs::remove_dir_all(&folder).log_err();
            }
        })
        .detach();
        theme_settings::reload_theme(cx);
        cx.notify();
        if failures.is_empty() {
            show_message(
                cx,
                MessageSeverity::Information,
                format!("Uninstalled {key}"),
            );
        } else {
            show_message(
                cx,
                MessageSeverity::Error,
                format!(
                    "Cannot remove {key} (it is disabled instead): {}",
                    failures.join("; ")
                ),
            );
        }
    }

    pub(crate) fn is_installing(&self, key: &str) -> bool {
        self.installing.contains(key)
    }

    /// The newest version the registry had for `key` less than `max_age` ago
    /// (`Some(None)`: it was asked and had no answer).
    pub(crate) fn cached_latest(&self, key: &str, max_age: Duration) -> Option<Option<String>> {
        let (when, version) = self.latest_versions.get(key)?;
        (when.elapsed() < max_age).then(|| version.clone())
    }

    pub(crate) fn remember_latest(&mut self, key: &str, version: Option<String>) {
        self.latest_versions
            .insert(key.to_string(), (std::time::Instant::now(), version));
    }

    /// Lower-cased `publisher.name` of every extension installed on disk,
    /// whether it runs code or not.
    pub(crate) fn installed_keys(&self) -> HashSet<String> {
        let Ok(entries) = std::fs::read_dir(extensions_dir()) else {
            return HashSet::new();
        };
        installed_extensions(entries)
            .into_iter()
            .map(|(_, manifest)| manifest.id().key())
            .collect()
    }

    /// An extension was just installed in `location`: replaces the running
    /// copy of the same extension, if any, with it. Whether it runs code.
    fn installed(
        &mut self,
        location: &Path,
        manifest: &Manifest,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let id = manifest.id().to_string();
        // Installing is asking for it: a disabled extension comes back enabled.
        self.update_disabled(|disabled| disabled.remove(&manifest.id().key()))
            .log_err();
        self.forget(|running| running.id == id, cx);
        remove_other_versions(location, manifest);
        if self.register_themes(location, manifest, cx) {
            theme_settings::reload_theme(cx);
        }
        cx.notify();
        if !manifest.has_code() {
            return Ok(false);
        }
        self.start(location, cx)?;
        Ok(true)
    }

    /// Makes the themes of an extension selectable, replacing the ones of its
    /// previous version.
    /// Whether the set of themes changed, so that the configured theme must
    /// be applied again.
    fn register_themes(
        &mut self,
        directory: &Path,
        manifest: &Manifest,
        cx: &mut Context<Self>,
    ) -> bool {
        let id = manifest.id().to_string();
        let previous = self.themes.remove(&id);
        let had_previous = previous.is_some();
        if let Some(previous) = previous {
            themes::unregister(&previous, cx);
        }
        let names = themes::register(directory, manifest, cx);
        let registered = !names.is_empty();
        if registered {
            self.themes.insert(id, names);
        }
        had_previous || registered
    }

    /// Stops the running extensions and starts the ones on disk.
    fn reload(&mut self, cx: &mut Context<Self>) {
        // Dropping a `Running` stops its tasks and drops its host, which
        // stops the runtime.
        self.forget(|_| true, cx);
        for names in std::mem::take(&mut self.themes).into_values() {
            themes::unregister(&names, cx);
        }
        self.disabled = manage::load_disabled();
        let directory = extensions_dir();
        remove_leftover_trash(&directory, cx);
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::error!("cannot read {}: {error}", directory.display());
                }
                return;
            }
        };
        // Of two versions of one extension, the newer one starts.
        let mut found = installed_extensions(entries);
        found.retain(|(_, manifest)| !self.disabled.contains(&manifest.id().key()));
        found.sort_by(|(_, a), (_, b)| {
            compare_versions(&b.version, &a.version).then_with(|| a.id().key().cmp(&b.id().key()))
        });
        // The newest version of an extension is the one whose themes count,
        // even if it has none.
        let mut seen = HashSet::new();
        for (path, manifest) in &found {
            if seen.insert(manifest.id().to_string()) {
                self.register_themes(path, manifest, cx);
            }
        }
        theme_settings::reload_theme(cx);
        cx.notify();
        for (path, _) in found {
            if let Err(error) = self.start(&path, cx) {
                log::error!("VS Code extension in {}: {error:#}", path.display());
                show_message(
                    cx,
                    MessageSeverity::Error,
                    format!(
                        "Cannot start the VS Code extension in {}: {error:#}",
                        path.display()
                    ),
                );
            }
        }
    }

    fn start(&mut self, directory: &Path, cx: &mut Context<Self>) -> Result<()> {
        let manifest = Manifest::load(directory)
            .with_context(|| format!("reading the manifest in {}", directory.display()))?;
        if !manifest.has_code() {
            // Themes are registered by `register_themes`; grammars and the
            // like are not loaded by this adapter yet (PLAN.md M17).
            return Ok(());
        }
        let id = manifest.id().to_string();
        if self.running.iter().any(|running| running.id == id) {
            log::info!(
                "another version of {id} is already running; skipping {}",
                directory.display()
            );
            return Ok(());
        }
        let runtimes = runtimes_dir().ok_or_else(|| {
            anyhow!("the VS Code runtimes folder is unknown: set CODOXA_VSCODE_RUNTIMES_DIR")
        })?;
        let host_script = runtimes.join("node").join("host.js");
        if !host_script.is_file() {
            return Err(anyhow!("{} does not exist", host_script.display()));
        }
        let (host, notifications) =
            ExtensionHost::launch(&NodeRuntime::new(host_script), &NativePlatform, directory)
                .with_context(|| format!("starting {id}"))?;
        let host = Arc::new(host);
        let activation = Arc::new(Mutex::new(()));
        self.generation += 1;
        let generation = self.generation;

        decorations::add_extension(&decoration_owner(&id, generation), &manifest, cx);

        // `*` and `onStartupFinished` extensions start with the editor.
        let startup = cx.spawn({
            let host = host.clone();
            let activation = activation.clone();
            async move |_, _| {
                let _one_at_a_time = activation.lock().await;
                for event in [ActivationEvent::Startup, ActivationEvent::OnStartupFinished] {
                    host.activate_on(&event).await.log_err();
                }
            }
        });
        let drain = cx.spawn({
            let host = Arc::downgrade(&host);
            let id = id.clone();
            let hub = self.hub.clone();
            async move |this, cx| {
                drain(this, generation, host, notifications, id, hub, cx.clone()).await
            }
        });

        self.hub.add_host(
            &id,
            host.clone(),
            manifest
                .commands
                .iter()
                .map(|command| command.command.clone())
                .collect(),
        );
        self.running.push(Running {
            generation,
            id,
            host,
            commands: manifest.commands,
            activation,
            _tasks: vec![startup, drain],
            hub: self.hub.clone(),
        });
        Ok(())
    }

    /// Runs `command`, activating its extension first if it declares an
    /// `onCommand` event for it.
    fn execute(&mut self, command: Arc<str>, cx: &mut Context<Self>) {
        let Some(running) = self.running.iter().find(|running| {
            running
                .commands
                .iter()
                .any(|contribution| contribution.command == *command)
        }) else {
            show_message(
                cx,
                MessageSeverity::Error,
                format!("No VS Code extension provides the command {command}"),
            );
            return;
        };
        let (host, id, activation) = (
            running.host.clone(),
            running.id.clone(),
            running.activation.clone(),
        );
        cx.spawn(async move |_, cx| {
            let result = async {
                {
                    let _one_at_a_time = activation.lock().await;
                    host.activate_on(&ActivationEvent::OnCommand(command.to_string()))
                        .await?;
                }
                host.execute_command(&command).await
            }
            .await;
            if let Err(error) = result {
                cx.update(|cx| {
                    show_message(
                        cx,
                        MessageSeverity::Error,
                        format!("{id}: {command} failed: {error}"),
                    )
                });
            }
        })
        .detach();
    }
}

/// Applies what an extension does to the editor, in order, until its runtime
/// exits; then forgets the extension. It holds the host weakly: dropping the
/// extension stops the runtime and ends this loop.
async fn drain(
    extensions: WeakEntity<VsCodeExtensions>,
    generation: usize,
    host: Weak<ExtensionHost>,
    mut notifications: Notifications,
    id: String,
    hub: Arc<Hub>,
    cx: AsyncApp,
) {
    let editor = ZedEditor {
        cx: cx.clone(),
        extension: id.clone(),
        owner: decoration_owner(&id, generation),
        next_toast: Cell::new(0),
        registered: RefCell::new(Vec::new()),
        hub,
        host: host.clone(),
    };
    let mut applied = 0;
    while let Some(notification) = notifications.next().await {
        let reply = notification.apply(&editor);
        if let Some(host) = host.upgrade() {
            match reply {
                Some(HostReply::Edit(reply)) => host.reply_to_edit(reply),
                Some(HostReply::Answer(reply)) => host.answer(reply.ask_id, reply.answer),
                None => {}
            }
        }
        // An extension that floods must not hold the UI thread.
        applied += 1;
        if applied % NOTIFICATIONS_PER_TURN == 0 {
            cx.background_executor()
                .timer(Duration::from_millis(1))
                .await;
        }
    }
    log::info!("VS Code extension {id} stopped");
    extensions
        .update(&mut cx.clone(), |extensions, cx| {
            extensions.forget(|running| running.generation == generation, cx);
        })
        .ok();
}

/// The host's view of Codoxa. Only what this milestone routes is implemented;
/// the host's defaults refuse or dismiss the rest.
struct ZedEditor {
    cx: AsyncApp,
    extension: String,
    /// What its decorations are kept under.
    owner: String,
    next_toast: Cell<usize>,
    /// Commands the extension registered with `commands.registerCommand`.
    registered: RefCell<Vec<String>>,
    hub: Arc<Hub>,
    /// The extension's host, to answer its questions once the person has.
    host: Weak<ExtensionHost>,
}

impl PromptHost for ZedEditor {
    fn shows_messages(&self) -> bool {
        true
    }

    fn ask(&self, ask_id: u64, ask: &Ask) -> Option<Answer> {
        let host = self.host.clone();
        let ask = ask.clone();
        self.cx.update(|cx| {
            prompts::ask(
                cx,
                ask,
                Box::new(move |answer| {
                    if let Some(host) = host.upgrade() {
                        host.answer(ask_id, answer);
                    }
                }),
            )
        });
        None
    }
}

impl WorkspaceHost for ZedEditor {
    // Through the language servers' sessions: the editor is their client and
    // applies what a server asks (`workspace/applyEdit`).
    fn apply_edit(&self, edit: &WorkspaceEdit) -> EditOutcome {
        self.hub.apply_edit(edit)
    }
}

impl EditorHost for ZedEditor {
    fn prompts(&self) -> &dyn PromptHost {
        self
    }

    fn decorations(&self) -> &dyn DecorationHost {
        self
    }

    fn workspace(&self) -> &dyn WorkspaceHost {
        self
    }

    fn commands(&self) -> &dyn CommandHost {
        self
    }

    fn window(&self) -> &dyn WindowHost {
        self
    }

    fn languages(&self) -> &dyn LanguageHost {
        self
    }
}

impl DecorationHost for ZedEditor {
    fn create_decoration_type(&self, key: &str, style: &DecorationStyle) {
        self.cx
            .update(|cx| decorations::create_type(&self.owner, key, style, cx));
    }

    fn remove_decoration_type(&self, key: &str) {
        self.cx
            .update(|cx| decorations::remove_type(&self.owner, key, cx));
    }

    fn set_decorations(&self, key: &str, uri: &Uri, decorations: &[Decoration]) {
        self.cx
            .update(|cx| decorations::set(&self.owner, key, uri, decorations, cx));
    }
}

impl LanguageHost for ZedEditor {
    fn set_diagnostics(&self, collection: &str, uri: &Uri, diagnostics: &[Diagnostic]) {
        self.hub
            .set_diagnostics(&self.extension, collection, uri, diagnostics);
    }

    fn clear_diagnostics(&self, collection: &str, uri: Option<&Uri>) {
        self.hub.clear_diagnostics(&self.extension, collection, uri);
    }
}

impl CommandHost for ZedEditor {
    fn register_command(&self, command: &str) {
        self.registered.borrow_mut().push(command.to_owned());
        self.hub.register_command(&self.extension, command);
    }
}

impl WindowHost for ZedEditor {
    fn show_message(&self, severity: MessageSeverity, message: &str) {
        // A few slots per extension, reused in turn: a flood replaces
        // its own toasts instead of piling them up.
        let slot = self.next_toast.get() % TOASTS_PER_EXTENSION;
        self.next_toast.set(self.next_toast.get() + 1);
        let toast = ToastSlot::Extension(format!("{}#{slot}", self.extension));
        let text = format!("{}: {message}", self.extension);
        self.cx.update(|cx| show_toast(cx, severity, text, toast));
    }
}

enum ToastSlot {
    /// One of an extension's slots.
    Extension(String),
    /// The adapter's own messages: the outcome of what the person asked.
    Adapter,
    /// Progress, which an outcome does not replace but follows.
    Progress,
}

pub(crate) fn show_message(cx: &mut App, severity: MessageSeverity, message: String) {
    show_toast(cx, severity, message, ToastSlot::Adapter);
}

/// A message made safe to show: one line of bounded length.
fn displayable(message: &str) -> String {
    let single_line: String = message
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let mut shown: String = single_line.chars().take(MAX_MESSAGE_CHARACTERS).collect();
    if single_line.chars().count() > MAX_MESSAGE_CHARACTERS {
        shown.push('…');
    }
    shown
}

/// Shows `message` in the active window. With no window to show it in, it is
/// only logged: a toast must not open one.
fn show_toast(cx: &mut App, severity: MessageSeverity, message: String, slot: ToastSlot) {
    let shown = displayable(&message);
    let text: SharedString = match severity {
        MessageSeverity::Information => shown.into(),
        MessageSeverity::Warning => format!("Warning: {shown}").into(),
        MessageSeverity::Error => format!("Error: {shown}").into(),
    };
    let id = match slot {
        ToastSlot::Extension(name) => {
            NotificationId::composite::<VsCodeMessage>(ElementId::from(SharedString::from(name)))
        }
        ToastSlot::Adapter => NotificationId::unique::<VsCodeMessage>(),
        ToastSlot::Progress => NotificationId::named("vscode-install-progress".into()),
    };
    let Some(window) = cx
        .active_window()
        .and_then(|window| window.downcast::<MultiWorkspace>())
    else {
        log::info!("no window to show: {text}");
        return;
    };
    let toast = Toast::new(id, text.to_string());
    let toast = if severity == MessageSeverity::Error {
        toast
    } else {
        toast.autohide()
    };
    // Deferred: this may be called while that very window is being updated
    // (an action handler), and a window cannot be updated twice at once.
    cx.defer(move |cx| {
        window
            .update(cx, |multi_workspace, _window, cx| {
                multi_workspace
                    .workspace()
                    .update(cx, |workspace, cx| workspace.show_toast(toast, cx));
            })
            .log_err();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ParentElement as _, Styled as _, TestAppContext, VisualTestContext};
    use project::Project;
    use std::time::{Duration, Instant};
    use workspace::{AppState, MultiWorkspace};

    /// Copies `from` into `to`.
    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    /// Runs the test's executor until `done`, letting the extension's runtime
    /// (a real Node process) answer in real time.
    fn wait_for(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
        cx.executor().allow_parking();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done(cx) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the extension"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// An isolated data dir with the host's Hello World fixture installed in it
    /// as a VSIX extension is, and the adapter initialized on a test app.
    /// The tests share one extensions folder (and its disabled list), and
    /// what one does to it, another's reload sees: they take turns. The
    /// turn lasts until the test's thread ends.
    fn take_turn() {
        use std::cell::RefCell;
        use std::sync::{Mutex, MutexGuard};
        static TURN: Mutex<()> = Mutex::new(());
        thread_local! {
            static HELD: RefCell<Option<MutexGuard<'static, ()>>> = const { RefCell::new(None) };
        }
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if held.is_none() {
                *held = Some(TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
            }
        });
    }

    fn install_and_init(
        cx: &mut TestAppContext,
    ) -> (std::sync::Arc<AppState>, gpui::Entity<VsCodeExtensions>) {
        take_turn();
        // The data dir is global to the process, and tests run in parallel:
        // set it up once.
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            let data_dir =
                std::env::temp_dir().join(format!("codoxa-vscode-test-{}", std::process::id()));
            std::fs::remove_dir_all(&data_dir).ok();
            paths::set_custom_data_dir(data_dir.to_str().unwrap());
            copy_dir(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../native-osscode-host/fixtures/hello-world"),
                &extensions_dir().join("native-osscode-host.hello-world-0.0.1"),
            );
            copy_dir(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../native-osscode-host/fixtures/declarative-theme"),
                &extensions_dir().join("native-osscode-host.declarative-theme-0.0.1"),
            );
        });
        // The extensions' runtimes are real processes: the test's executor
        // must be allowed to wait for them.
        cx.executor().allow_parking();
        cx.update(|cx| {
            let app_state = AppState::test(cx);
            settings::init(cx);
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
            init(
                Arc::new(language::LanguageRegistry::test(
                    cx.background_executor().clone(),
                )),
                cx,
            );
            let extensions = cx.global::<GlobalVsCodeExtensions>().0.clone();
            (app_state, extensions)
        })
    }

    #[gpui::test]
    async fn an_extension_command_runs_from_the_palette_and_its_message_is_shown(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        let names: Vec<String> = cx.update(|_, cx| {
            GlobalExtensionCommands::collect(cx)
                .into_iter()
                .map(|command| command.name)
                .collect()
        });
        assert!(
            names.contains(&"Hello World: Say Hello".to_string()),
            "{names:?}"
        );

        // The extension declares `onCommand:helloWorld.sayHello`: running the
        // command starts it, and its `showInformationMessage` becomes a toast.
        cx.dispatch_action(ExecuteCommand {
            command: "helloWorld.sayHello".into(),
        });
        let toast = NotificationId::composite::<VsCodeMessage>(ElementId::from(
            SharedString::from("native-osscode-host.hello-world#0"),
        ));
        wait_for(cx, |cx| {
            workspace.read_with(cx, |workspace, _| workspace.has_notification(&toast))
        });
    }

    #[gpui::test]
    async fn a_command_nobody_provides_shows_an_error(cx: &mut TestAppContext) {
        let (app_state, _) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.dispatch_action(ExecuteCommand {
            command: "nothing.here".into(),
        });
        let toast = NotificationId::unique::<VsCodeMessage>();
        wait_for(cx, |cx| {
            workspace.read_with(cx, |workspace, _| workspace.has_notification(&toast))
        });
    }

    #[test]
    fn what_an_extension_says_is_one_bounded_line() {
        assert_eq!(displayable("a\nb\tc\u{1b}[31m"), "a b c [31m");
        let long = "x".repeat(MAX_MESSAGE_CHARACTERS + 50);
        let shown = displayable(&long);
        assert_eq!(shown.chars().count(), MAX_MESSAGE_CHARACTERS + 1);
        assert!(shown.ends_with('…'));
    }

    #[gpui::test]
    async fn reloading_replaces_the_extensions_instead_of_adding_to_them(cx: &mut TestAppContext) {
        let _ = install_and_init(cx);
        let names = |cx: &mut TestAppContext| -> Vec<String> {
            cx.update(|cx| {
                GlobalExtensionCommands::collect(cx)
                    .into_iter()
                    .map(|command| command.name)
                    .collect()
            })
        };
        let hello = |cx: &mut TestAppContext| {
            names(cx)
                .iter()
                .filter(|name| *name == "Hello World: Say Hello")
                .count()
        };
        assert_eq!(hello(cx), 1);
        cx.update(|cx| cx.dispatch_action(&ReloadExtensions));
        cx.update(|cx| cx.dispatch_action(&ReloadExtensions));
        assert_eq!(hello(cx), 1);
    }

    #[gpui::test]
    async fn a_message_with_no_window_opens_none(cx: &mut TestAppContext) {
        let _ = install_and_init(cx);
        cx.update(|cx| show_message(cx, MessageSeverity::Information, "nobody is looking".into()));
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn reloading_stops_the_previous_runtime(cx: &mut TestAppContext) {
        let (_, extensions) = install_and_init(cx);
        let old = extensions.read_with(cx, |extensions, _| {
            extensions.running[0].host.pid().expect("a running runtime")
        });
        assert!(Path::new(&format!("/proc/{old}")).exists());

        cx.update(|cx| cx.dispatch_action(&ReloadExtensions));
        let new = extensions.read_with(cx, |extensions, _| {
            extensions.running[0].host.pid().expect("a running runtime")
        });
        assert_ne!(old, new);
        cx.executor().allow_parking();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while Path::new(&format!("/proc/{old}")).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the previous runtime is still running"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[gpui::test]
    fn a_keymap_can_bind_a_key_to_an_extension_command(cx: &mut TestAppContext) {
        // What a keymap's `["vscode::ExecuteCommand", { "command": ... }]`
        // builds: the action, with its argument.
        let built = cx
            .update(|cx| {
                cx.build_action(
                    "vscode::ExecuteCommand",
                    Some(serde_json::json!({ "command": "helloWorld.sayHello" })),
                )
            })
            .expect("the action is registered");
        assert!(built.partial_eq(&ExecuteCommand {
            command: "helloWorld.sayHello".into(),
        }));
        // An unknown field is refused rather than ignored.
        cx.update(|cx| {
            assert!(
                cx.build_action(
                    "vscode::ExecuteCommand",
                    Some(serde_json::json!({ "command": "x", "typo": 1 })),
                )
                .is_err()
            )
        });
    }

    fn fixture_vsix(name: &str) -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../native-osscode-host/fixtures/vsix")
                .join(name),
        )
        .unwrap()
    }

    /// A small extension with code, packaged as a VSIX: one command that
    /// shows a message.
    fn runner_vsix(version: &str) -> Vec<u8> {
        use std::io::Write as _;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let manifest = serde_json::json!({
            "name": "runner", "publisher": "codoxa-test", "version": version,
            "engines": { "vscode": "^1.0.0" }, "main": "./extension.js",
            "activationEvents": ["onCommand:runner.do"],
            "contributes": { "commands": [{ "command": "runner.do", "title": "Runner: Do" }] },
        });
        let script = format!(
            "const vscode = require('vscode');\nexports.activate = (context) => {{\n  context.subscriptions.push(vscode.commands.registerCommand('runner.do', () => vscode.window.showInformationMessage('done {version}')));\n}};\n"
        );
        for (name, content) in [
            ("extension.vsixmanifest", "<PackageManifest/>".to_string()),
            ("[Content_Types].xml", "<Types/>".to_string()),
            ("extension/package.json", manifest.to_string()),
            ("extension/extension.js", script),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    /// A fake Open VSX serving one VSIX. With
    /// `tamper`, the file served differs from the checksum published.
    /// `checksum_requests` counts how many times the checksum was fetched.
    fn fake_open_vsx(
        vsix: Vec<u8>,
        (namespace, name, version): (&'static str, &'static str, &'static str),
        tamper: bool,
        checksum_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::sync::Arc<http_client::HttpClientWithUrl> {
        use http_client::{AsyncBody, FakeHttpClient, Response};
        // The checksum the registry publishes: of the genuine file.
        let checksum: String = {
            use sha2::Digest as _;
            sha2::Sha256::digest(&vsix)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        let served = {
            let mut served = vsix;
            if tamper {
                *served.last_mut().unwrap() ^= 1;
            }
            served
        };
        FakeHttpClient::create(move |request| {
            let (served, checksum) = (served.clone(), checksum.clone());
            let checksum_requests = checksum_requests.clone();
            async move {
                let url = request.uri().to_string();
                let document = |platform: &str| {
                    serde_json::json!({
                        "namespace": namespace, "name": name, "version": version,
                        "targetPlatform": platform, "displayName": name,
                        "description": "A fixture", "downloadCount": 539936,
                        "verified": true, "engines": { "vscode": "^1.0.0" },
                        "categories": ["Themes"], "averageRating": 4.5, "reviewCount": 12,
                        "namespaceDisplayName": "Catppuccin",
                        "files": {
                            "download": "https://registry.test/files/x.vsix",
                            "sha256": "https://registry.test/files/x.sha256",
                            "readme": "https://registry.test/files/README.md",
                            "changelog": "https://registry.test/files/CHANGELOG.md",
                        },
                    })
                };
                let body: Vec<u8> = if url.contains("/api/-/search") {
                    serde_json::json!({ "offset": 0, "totalSize": 1, "extensions": [document("universal")] })
                        .to_string()
                        .into_bytes()
                } else if url.contains("targetPlatform=universal") {
                    serde_json::json!({ "offset": 0, "totalSize": 1, "extensions": [document("universal")] })
                        .to_string()
                        .into_bytes()
                } else if url.contains("/api/-/query") {
                    serde_json::json!({ "offset": 0, "totalSize": 0, "extensions": [] })
                        .to_string()
                        .into_bytes()
                } else if url.ends_with(&format!("/api/{namespace}/{name}")) {
                    document("universal").to_string().into_bytes()
                } else if url.ends_with("/files/README.md") {
                    b"# A fixture\n\nSome **readme** text.".to_vec()
                } else if url.ends_with("/files/CHANGELOG.md") {
                    b"## 3.19.0\n- things".to_vec()
                } else if url.ends_with("/files/x.vsix") {
                    served
                } else if url.ends_with("/files/x.sha256") {
                    checksum_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    checksum.into_bytes()
                } else {
                    return Ok(Response::builder()
                        .status(404)
                        .body(AsyncBody::default())
                        .unwrap());
                };
                Ok(Response::builder()
                    .status(200)
                    .body(AsyncBody::from(body))
                    .unwrap())
            }
        })
    }

    /// Downloads left in the scratch folder for `extension` (lower-case
    /// `publisher.name`): the other tests share the folder.
    fn leftover_downloads(extension: &str) -> usize {
        std::fs::read_dir(paths::data_dir().join("vscode-downloads"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(extension))
                    .count()
            })
            .unwrap_or(0)
    }

    fn registry_over(cx: &mut gpui::App) -> std::sync::Arc<OpenVsx> {
        std::sync::Arc::new(
            OpenVsx::new(
                "https://registry.test",
                std::sync::Arc::new(registry_http::EditorHttp::new(
                    cx.http_client(),
                    cx.background_executor().clone(),
                    None,
                )),
            )
            .unwrap(),
        )
    }

    #[gpui::test]
    async fn an_extension_found_on_open_vsx_is_downloaded_verified_and_installed(
        cx: &mut TestAppContext,
    ) {
        let (app_state, extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let checksums = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        cx.update(|_, cx| {
            cx.set_http_client(fake_open_vsx(
                fixture_vsix("Catppuccin.catppuccin-vsc-3.19.0.vsix"),
                ("Catppuccin", "catppuccin-vsc", "3.19.0"),
                false,
                checksums,
            ))
        });
        let registry = cx.update(|_, cx| registry_over(cx));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                install_modal::InstallExtensionModal::new(extensions.clone(), registry, window, cx)
            });
        });
        let modal = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<install_modal::InstallExtensionModal>(cx)
                .unwrap()
        });

        // One character is too vague to ask the registry anything.
        cx.simulate_input("c");
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        let results = |cx: &mut VisualTestContext| {
            modal.read_with(cx, |modal, cx| modal.picker.read(cx).delegate.results.len())
        };
        assert_eq!(results(cx), 0);

        cx.simulate_input("atppuccin");
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(results(cx), 1);

        cx.dispatch_action(menu::Confirm);
        let installed = extensions_dir().join("catppuccin.catppuccin-vsc-3.19.0");
        wait_for(cx, |_| installed.join("package.json").is_file());
        // The download is gone, and the person was told.
        wait_for(cx, |cx| {
            workspace.read_with(cx, |workspace, _| {
                workspace.has_notification(&NotificationId::unique::<VsCodeMessage>())
            })
        });
        assert_eq!(leftover_downloads("catppuccin.catppuccin-vsc"), 0);
        assert!(
            extensions
                .read_with(cx, |extensions, _| extensions.installed_keys())
                .contains("catppuccin.catppuccin-vsc")
        );
    }

    #[gpui::test]
    async fn a_download_that_does_not_match_its_checksum_is_not_installed(cx: &mut TestAppContext) {
        let (app_state, extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let checksums = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        cx.update(|_, cx| {
            cx.set_http_client(fake_open_vsx(
                fixture_vsix("esbenp.prettier-vscode-12.4.0.vsix"),
                ("esbenp", "prettier-vscode", "12.4.0"),
                true,
                checksums.clone(),
            ))
        });
        let registry = cx.update(|_, cx| registry_over(cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                install_modal::InstallExtensionModal::new(extensions.clone(), registry, window, cx)
            });
        });
        cx.simulate_input("prettier");
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);

        // The outcome toast comes once the install has ended, in failure.
        wait_for(cx, |cx| {
            workspace.read_with(cx, |workspace, _| {
                workspace.has_notification(&NotificationId::unique::<VsCodeMessage>())
            })
        });
        assert!(checksums.load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert!(
            !extensions_dir()
                .join("esbenp.prettier-vscode-12.4.0")
                .exists()
        );
        assert_eq!(leftover_downloads("esbenp.prettier-vscode"), 0);
    }

    #[test]
    fn versions_are_compared_by_number() {
        let mut versions = ["1.9.0", "1.10.0", "1.2.0", "2.0.0", "1.10.1", "1.10.0-rc1"];
        versions.sort_by(|a, b| compare_versions(a, b));
        assert_eq!(
            versions,
            ["1.2.0", "1.9.0", "1.10.0-rc1", "1.10.0", "1.10.1", "2.0.0"]
        );
    }

    #[gpui::test]
    async fn the_install_action_opens_the_search(cx: &mut TestAppContext) {
        let (app_state, _extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.dispatch_action(InstallExtension);
        assert!(workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<install_modal::InstallExtensionModal>(cx)
                .is_some()
        }));
    }

    #[gpui::test]
    async fn a_code_extension_installed_from_the_registry_starts_and_a_newer_version_replaces_it(
        cx: &mut TestAppContext,
    ) {
        let (app_state, extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (_multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let running_version = |cx: &mut VisualTestContext| -> Vec<usize> {
            extensions.read_with(cx, |extensions, _| {
                extensions
                    .running
                    .iter()
                    .filter(|running| running.id == "codoxa-test.runner")
                    .map(|running| running.generation)
                    .collect()
            })
        };
        let install_version = |cx: &mut VisualTestContext, version: &'static str| {
            let checksums = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            cx.update(|_, cx| {
                cx.set_http_client(fake_open_vsx(
                    runner_vsix(version),
                    ("codoxa-test", "runner", version),
                    false,
                    checksums,
                ));
                let registry = registry_over(cx);
                install_extension(
                    extensions.clone(),
                    registry,
                    ExtensionRef::parse("codoxa-test.runner").unwrap(),
                    cx,
                );
            });
            let folder = extensions_dir().join(format!("codoxa-test.runner-{version}"));
            wait_for(cx, |_| folder.join("package.json").is_file());
            // The runtime runs the version that was just installed.
            wait_for(cx, |cx| !running_version(cx).is_empty());
        };

        install_version(cx, "1.9.0");
        let first = running_version(cx);
        assert_eq!(first.len(), 1, "it starts");
        // Its command is in the palette and runs.
        cx.dispatch_action(ExecuteCommand {
            command: "runner.do".into(),
        });
        wait_for(cx, |cx| {
            cx.update(|_, cx| {
                GlobalExtensionCommands::collect(cx)
                    .iter()
                    .any(|command| command.name == "Runner: Do")
            })
        });

        // 1.10.0 is newer than 1.9.0 by number, not as text.
        install_version(cx, "1.10.0");
        wait_for(cx, |cx| running_version(cx) != first);
        assert_eq!(running_version(cx).len(), 1, "one copy runs");
        assert!(extensions_dir().join("codoxa-test.runner-1.10.0").is_dir());
        assert!(
            !extensions_dir().join("codoxa-test.runner-1.9.0").exists(),
            "the old version does not pile up"
        );

        // After a reload, still the newer one.
        cx.update(|_, cx| cx.dispatch_action(&ReloadExtensions));
        assert_eq!(running_version(cx).len(), 1);
        assert!(extensions_dir().join("codoxa-test.runner-1.10.0").is_dir());
    }

    #[gpui::test]
    async fn enter_waits_for_the_search_in_progress_instead_of_choosing_from_the_old_list(
        cx: &mut TestAppContext,
    ) {
        let (app_state, extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.update(|_, cx| {
            cx.set_http_client(fake_open_vsx(
                runner_vsix("3.0.0"),
                ("codoxa-test", "runner", "3.0.0"),
                false,
                Default::default(),
            ))
        });
        let registry = cx.update(|_, cx| registry_over(cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                install_modal::InstallExtensionModal::new(extensions.clone(), registry, window, cx)
            });
        });
        cx.simulate_input("runner");
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();

        // The list shows what the previous query found; typing again starts a
        // new search. The picker holds Enter back until it ends, and then
        // chooses from the new list: nothing is installed from the old one.
        cx.simulate_input("x");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert!(workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<install_modal::InstallExtensionModal>(cx)
                .is_some()
        }));
        assert!(!workspace.read_with(cx, |workspace, _| {
            workspace.has_notification(&NotificationId::named("vscode-install-progress".into()))
        }));
        assert!(!extensions_dir().join("codoxa-test.runner-3.0.0").exists());
    }

    #[gpui::test]
    async fn the_manager_lists_what_is_installed(cx: &mut TestAppContext) {
        let (_, extensions) = install_and_init(cx);
        let entries = cx.update(|cx| extensions.read(cx).entries());
        let hello = entries
            .iter()
            .find(|entry| entry.key == "native-osscode-host.hello-world")
            .expect("hello world is listed");
        assert_eq!(hello.kind, "runs code");
        assert!(
            hello
                .contributes
                .iter()
                .any(|line| line.ends_with(" commands")),
            "{:?}",
            hello.contributes
        );
        let theme = entries
            .iter()
            .find(|entry| entry.key == "native-osscode-host.declarative-theme")
            .expect("the theme is listed");
        assert_eq!(theme.kind, "declarative (no code)");
        assert!(!theme.running);
        assert_eq!(theme.contributes, ["1 themes"]);
    }

    #[gpui::test]
    async fn a_disabled_extension_stays_off_across_reloads_until_enabled(cx: &mut TestAppContext) {
        let (_, extensions) = install_and_init(cx);
        let key = "native-osscode-host.declarative-theme";
        let present = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                theme::ThemeRegistry::default_global(cx)
                    .get("Native Dark")
                    .is_ok()
            })
        };
        assert!(present(cx));
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| extensions.set_enabled(key, false, cx))
        });
        assert!(!present(cx), "disabling removes its themes");
        assert!(
            manage::load_disabled().contains(key),
            "and is remembered on disk"
        );
        cx.update(|cx| cx.dispatch_action(&ReloadExtensions));
        assert!(!present(cx), "a reload does not bring it back");
        let listed = cx.update(|cx| extensions.read(cx).entries());
        assert!(
            !listed
                .iter()
                .find(|entry| entry.key == key)
                .unwrap()
                .enabled
        );
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| extensions.set_enabled(key, true, cx))
        });
        assert!(present(cx));
        assert!(!manage::load_disabled().contains(key));
        // Another window disabled it behind this one's back: enabling here
        // still enables it, and does not rewrite that window's other changes.
        std::fs::write(
            extensions_dir().join(".disabled.json"),
            format!(r#"["{key}", "Acme.Elsewhere"]"#),
        )
        .unwrap();
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| extensions.set_enabled(key, true, cx))
        });
        let disabled = manage::load_disabled();
        assert!(!disabled.contains(key));
        assert!(
            disabled.contains("acme.elsewhere"),
            "kept, and lower-cased: {disabled:?}"
        );
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| {
                extensions.set_enabled("acme.elsewhere", true, cx)
            })
        });
        assert!(present(cx));
    }

    #[gpui::test]
    async fn uninstalling_removes_only_that_extension(cx: &mut TestAppContext) {
        let (_, extensions) = install_and_init(cx);
        let doomed = extensions_dir().join("acme.doomed-0.1.0");
        std::fs::create_dir_all(&doomed).unwrap();
        std::fs::write(
            doomed.join("package.json"),
            r#"{ "name": "doomed", "publisher": "acme", "version": "0.1.0", "engines": { "vscode": "^1.80.0" } }"#,
        )
        .unwrap();
        assert!(
            cx.update(|cx| extensions.read(cx).installed_keys())
                .contains("acme.doomed")
        );
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| extensions.uninstall("acme.doomed", cx))
        });
        assert!(!doomed.exists());
        let keys = cx.update(|cx| extensions.read(cx).installed_keys());
        assert!(!keys.contains("acme.doomed"));
        assert!(
            keys.contains("native-osscode-host.hello-world"),
            "the others stay"
        );
    }

    #[test]
    fn a_damaged_or_oversized_disabled_list_means_nothing_is_disabled() {
        take_turn();
        let directory =
            std::env::temp_dir().join(format!("codoxa-disabled-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join(".disabled.json");
        std::fs::write(&file, r#"["a.b", "c.d"]"#).unwrap();
        assert_eq!(manage::read_disabled(&file).len(), 2);
        std::fs::write(&file, "{ not json").unwrap();
        assert!(manage::read_disabled(&file).is_empty());
        std::fs::write(&file, vec![b' '; 2 * 1024 * 1024]).unwrap();
        assert!(manage::read_disabled(&file).is_empty());
        assert!(
            manage::read_disabled(&directory).is_empty(),
            "a folder is not a list"
        );
        std::fs::remove_dir_all(&directory).ok();
    }

    fn write_extension(directory: &Path, name: &str, version: &str) {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(
            directory.join("package.json"),
            format!(
                r#"{{ "name": "{name}", "publisher": "acme", "version": "{version}", "engines": {{ "vscode": "^1.80.0" }} }}"#
            ),
        )
        .unwrap();
    }

    #[gpui::test]
    async fn uninstalling_removes_every_version_and_never_follows_a_link(cx: &mut TestAppContext) {
        let (_, extensions) = install_and_init(cx);
        let root = extensions_dir();
        write_extension(&root.join("acme.twice-0.1.0"), "twice", "0.1.0");
        write_extension(&root.join("acme.twice-0.2.0"), "twice", "0.2.0");
        // A link out of the extensions folder, to a real extension elsewhere.
        let outside = std::env::temp_dir().join(format!("codoxa-outside-{}", std::process::id()));
        write_extension(&outside, "twice", "0.3.0");
        std::os::unix::fs::symlink(&outside, root.join("acme.twice-0.3.0")).unwrap();
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| extensions.uninstall("acme.twice", cx))
        });
        assert!(!root.join("acme.twice-0.1.0").exists());
        assert!(!root.join("acme.twice-0.2.0").exists());
        assert!(
            outside.join("package.json").exists(),
            "the link's target is untouched"
        );
        std::fs::remove_file(root.join("acme.twice-0.3.0")).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn what_a_manifest_says_is_shown_as_one_bounded_line() {
        assert_eq!(manage::sanitize("Evil\nName\u{202E}"), "Evil Name");
        let long = "x".repeat(500);
        assert_eq!(manage::sanitize(&long).chars().count(), 81);
        assert_eq!(manage::sanitize("   "), "");
    }

    #[test]
    fn the_resident_memory_of_a_process_is_read_in_mib() {
        assert!(manage::resident_mib(std::process::id()).is_some_and(|mib| mib > 0));
        assert_eq!(manage::resident_mib(u32::MAX), None);
    }

    #[gpui::test]
    async fn running_extensions_are_served_to_language_servers_until_they_stop(
        cx: &mut TestAppContext,
    ) {
        let (_, extensions) = install_and_init(cx);
        let hub = cx.update(|cx| extensions.read(cx).hub().clone());
        assert!(
            hub.host_ids()
                .contains(&"native-osscode-host.hello-world".to_string()),
            "{:?}",
            hub.host_ids()
        );
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| {
                extensions.set_enabled("native-osscode-host.hello-world", false, cx)
            })
        });
        assert!(
            !hub.host_ids()
                .contains(&"native-osscode-host.hello-world".to_string())
        );
        cx.update(|cx| {
            extensions.update(cx, |extensions, cx| {
                extensions.set_enabled("native-osscode-host.hello-world", true, cx)
            })
        });
        assert!(
            hub.host_ids()
                .contains(&"native-osscode-host.hello-world".to_string())
        );
    }

    /// An installed extension of its own (not the shared fixtures, which other
    /// tests toggle): a theme with a README and a changelog.
    fn write_page_extension(name: &str) -> PathBuf {
        let directory = extensions_dir().join(format!("acme.{name}-0.1.0"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("package.json"),
            format!(
                r#"{{ "name": "{name}", "publisher": "acme", "version": "0.1.0", "displayName": "Page {name}",
                     "description": "Shown on the page", "engines": {{ "vscode": "^1.80.0" }},
                     "contributes": {{ "themes": [{{ "label": "PT {name}", "uiTheme": "vs-dark", "path": "./t.json" }}],
                                       "configuration": {{ "properties": {{ "{name}.size": {{ "type": "number" }} }} }} }} }}"#
            ),
        )
        .unwrap();
        std::fs::write(
            directory.join("t.json"),
            r##"{ "colors": { "editor.background": "#101010" }, "tokenColors": [] }"##,
        )
        .unwrap();
        std::fs::write(directory.join("README.md"), "# Hello\n\nA **readme**.").unwrap();
        std::fs::write(directory.join("CHANGELOG.md"), "## 0.1.0\n- first").unwrap();
        directory
    }

    fn open_page(
        workspace: &gpui::Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> gpui::Entity<extensions_page::VsCodeExtensionsPage> {
        workspace.update_in(cx, |workspace, window, cx| {
            open_extensions_page(workspace, false, window, cx)
        });
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            workspace
                .active_pane()
                .read(cx)
                .items()
                .find_map(|item| item.downcast::<extensions_page::VsCodeExtensionsPage>())
                .expect("the page is open")
        })
    }

    #[gpui::test]
    async fn the_manage_action_opens_one_extensions_page_and_reuses_it(cx: &mut TestAppContext) {
        let (app_state, _extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.dispatch_action(ManageExtensions);
        cx.dispatch_action(ManageExtensions);
        cx.run_until_parked();
        let pages = workspace.update(cx, |workspace, cx| {
            workspace
                .active_pane()
                .read(cx)
                .items()
                .filter(|item| {
                    item.downcast::<extensions_page::VsCodeExtensionsPage>()
                        .is_some()
                })
                .count()
        });
        assert_eq!(pages, 1, "a second action brings the open page forward");
        cx.dispatch_action(OpenMarketplace);
        cx.run_until_parked();
        let page = open_page(&workspace, cx);
        assert!(
            page.read_with(cx, |page, _| page.showing_marketplace()),
            "OpenMarketplace switches the list"
        );
    }

    #[gpui::test]
    async fn the_page_shows_an_installed_extension_its_features_and_follows_changes(
        cx: &mut TestAppContext,
    ) {
        let (app_state, extensions) = install_and_init(cx);
        let directory = write_page_extension("shown");
        let key = "acme.shown";
        cx.update(|cx| extensions.update(cx, |extensions, cx| extensions.reload(cx)));
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let page = open_page(&workspace, cx);
        assert!(page.read_with(cx, |page, _| {
            page.installed_summary().contains(&(key.to_string(), true))
        }));

        page.update(cx, |page, cx| page.select_installed(key, cx));
        wait_for(cx, |cx| {
            page.read_with(cx, |page, _| page.readme_state() == "ready")
        });
        page.read_with(cx, |page, _| {
            assert_eq!(page.changelog_state(), "ready");
            let headings = page.feature_headings();
            assert!(
                headings
                    .iter()
                    .any(|heading| heading.starts_with("Color themes (1)")),
                "{headings:?}"
            );
            assert!(
                headings
                    .iter()
                    .any(|heading| heading.starts_with("Settings (1)")),
                "{headings:?}"
            );
        });
        // Every section draws, with what the extension has.
        for section in ["details", "features", "changelog", "runtime"] {
            page.update(cx, |page, cx| page.show_section(section, cx));
            cx.draw(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1200.), gpui::px(800.)),
                |_, _| {
                    gpui::div()
                        .w(gpui::px(1200.))
                        .h(gpui::px(800.))
                        .child(page.clone())
                },
            );
        }

        // Disabling elsewhere (the command, another window) shows on the page.
        cx.update(|_, cx| {
            extensions.update(cx, |extensions, cx| extensions.set_enabled(key, false, cx))
        });
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| {
            page.installed_summary().contains(&(key.to_string(), false))
        }));
        // Uninstalling empties the selection.
        cx.update(|_, cx| extensions.update(cx, |extensions, cx| extensions.uninstall(key, cx)));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(page.selected_key(), None);
            assert!(!page.installed_summary().iter().any(|(k, _)| k == key));
        });
        assert!(!directory.exists());
    }

    #[gpui::test]
    async fn the_marketplace_tab_searches_shows_the_page_and_installs(cx: &mut TestAppContext) {
        let (app_state, extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let checksums = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        cx.update(|_, cx| {
            cx.set_http_client(fake_open_vsx(
                fixture_vsix("Catppuccin.catppuccin-vsc-3.19.0.vsix"),
                ("Catppuccin", "catppuccin-vsc", "3.19.0"),
                false,
                checksums,
            ))
        });
        cx.dispatch_action(OpenMarketplace);
        cx.run_until_parked();
        let page = open_page(&workspace, cx);
        page.update_in(cx, |page, window, cx| {
            page.type_query("catppuccin", window, cx)
        });
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        let found = page.read_with(cx, |page, _| page.result_keys());
        assert_eq!(found, ["catppuccin.catppuccin-vsc"]);

        let extension =
            native_osscode_registry::ExtensionRef::parse("Catppuccin.catppuccin-vsc").unwrap();
        page.update(cx, |page, cx| page.select_marketplace(extension, cx));
        wait_for(cx, |cx| {
            page.read_with(cx, |page, _| page.readme_state() == "ready")
        });
        page.read_with(cx, |page, _| {
            assert_eq!(page.details_version().as_deref(), Some("3.19.0"));
            assert_eq!(page.changelog_state(), "ready");
        });
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(1200.), gpui::px(800.)),
            |_, _| {
                gpui::div()
                    .w(gpui::px(1200.))
                    .h(gpui::px(800.))
                    .child(page.clone())
            },
        );

        page.update(cx, |page, cx| page.install_selected(cx));
        let installed = extensions_dir().join("catppuccin.catppuccin-vsc-3.19.0");
        wait_for(cx, |_| installed.join("package.json").is_file());
        cx.run_until_parked();
        assert!(
            extensions
                .read_with(cx, |extensions, _| extensions.installed_keys())
                .contains("catppuccin.catppuccin-vsc")
        );
        // The page lists it as installed now.
        wait_for(cx, |cx| {
            page.read_with(cx, |page, _| {
                page.installed_summary()
                    .iter()
                    .any(|(k, _)| k == "catppuccin.catppuccin-vsc")
            })
        });
    }

    #[test]
    fn versions_compare_the_way_the_registry_orders_them() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        for (a, b, expected) in [
            ("1.2", "1.2.0", Equal),
            ("1.2.3", "1.2.3+4", Equal),
            ("v1.2.3", "1.2.3", Equal),
            ("1.10.0", "1.9.9", Greater),
            ("1.0.0-beta", "1.0.0", Less),
            ("1.0.0-beta.2", "1.0.0-beta.10", Less),
            ("1.0.0-alpha", "1.0.0-beta", Less),
            ("1.0.0-1", "1.0.0-alpha", Less),
            ("2.0.0", "1.99.99", Greater),
            ("0.0.1", "0.0.1-rc.1", Greater),
        ] {
            assert_eq!(compare_versions(a, b), expected, "{a} against {b}");
            assert_eq!(
                compare_versions(b, a),
                expected.reverse(),
                "{b} against {a}"
            );
        }
    }

    #[gpui::test]
    async fn the_page_offers_updates_only_for_what_came_from_the_registry(cx: &mut TestAppContext) {
        let (app_state, extensions) = install_and_init(cx);
        // Not an extension other tests install: the extensions folder is shared.
        let key = "acme.updatable";
        // The same extension, an old version, first as someone sideloaded it
        // (the registry has a newer one under the same name, and must not be
        // believed to be where it came from), then as the registry's own.
        let folder = extensions_dir().join("acme.updatable-3.0.0");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("package.json"),
            r#"{ "name": "updatable", "publisher": "Acme", "version": "3.0.0", "engines": { "vscode": "^1.0.0" } }"#,
        )
        .unwrap();
        let checksums = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.update(|_, cx| {
            cx.set_http_client(fake_open_vsx(
                fixture_vsix("Catppuccin.catppuccin-vsc-3.19.0.vsix"),
                ("Acme", "updatable", "3.19.0"),
                false,
                checksums,
            ))
        });
        cx.update(|_, cx| extensions.update(cx, |extensions, cx| extensions.reload(cx)));
        let page = open_page(&workspace, cx);
        cx.executor().allow_parking();
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.update_for(key),
                None,
                "sideloaded: no update is offered"
            )
        });

        std::fs::write(folder.join(manage::ORIGIN_FILE), "open-vsx").unwrap();
        cx.update(|_, cx| extensions.update(cx, |extensions, cx| extensions.reload(cx)));
        // The page reads the folder in the background: wait for it to know.
        wait_for(cx, |cx| {
            page.read_with(cx, |page, _| page.is_from_registry(key))
        });
        page.update(cx, |page, cx| page.recheck_updates_for_test(cx));
        wait_for(cx, |cx| {
            page.read_with(cx, |page, _| page.update_for(key).is_some())
        });
        assert_eq!(
            page.read_with(cx, |page, _| page.update_for(key))
                .as_deref(),
            Some("3.19.0")
        );
        // The answer is kept: the next page does not ask again.
        assert!(
            extensions
                .read_with(cx, |extensions, _| extensions
                    .cached_latest(key, Duration::from_secs(3600)))
                .is_some()
        );
        std::fs::remove_dir_all(&folder).ok();
    }

    #[gpui::test]
    async fn a_double_click_does_not_uninstall(cx: &mut TestAppContext) {
        let (app_state, extensions) = install_and_init(cx);
        let directory = write_page_extension("doomedpage");
        cx.update(|cx| extensions.update(cx, |extensions, cx| extensions.reload(cx)));
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let page = open_page(&workspace, cx);
        let key = "acme.doomedpage";
        let press = |cx: &mut VisualTestContext| {
            page.update(cx, |page, cx| page.press_uninstall_for_test(key, cx))
        };
        assert!(!press(cx), "the first press only asks");
        assert!(!press(cx), "an immediate second one is a double click");
        assert!(directory.exists());
        std::thread::sleep(Duration::from_millis(600));
        assert!(press(cx), "a later second press confirms");
        // The folder goes in the background.
        wait_for(cx, |_| !directory.exists());
    }

    /// A double click on a tab runs the item's tab actions inside the pane's own
    /// update; the editor used to read that pane there and panic ("cannot read
    /// Pane while it is already being updated"), closing the whole application.
    #[gpui::test]
    async fn the_tab_actions_of_an_editor_can_be_asked_for_inside_its_pane_update(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _extensions) = install_and_init(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.dispatch_action(workspace::NewFile);
        cx.run_until_parked();
        let pane = workspace.update(cx, |workspace, _| workspace.active_pane().clone());
        let item = pane
            .read_with(cx, |pane, _| pane.active_item())
            .expect("an untitled editor is open");
        cx.update(|window, cx| {
            pane.update(cx, |_pane, cx| {
                let actions = item.tab_extra_context_menu_actions(window, cx);
                // The tab being clicked is the one shown: its actions are there.
                assert!(actions.iter().all(|(label, _)| !label.is_empty()));
            })
        });
    }

    /// The host's fixture `name`, running, with `/w/a.txt` open in an editor
    /// and in a language server session, as the relay opens it.
    #[cfg(unix)]
    async fn with_document<'a>(
        name: &str,
        text: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<VsCodeExtensions>,
        Arc<ExtensionHost>,
        Entity<Editor>,
        std::os::unix::net::UnixStream,
        &'a mut VisualTestContext,
    ) {
        let (app_state, extensions) = install_and_init(cx);
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../native-osscode-host/fixtures")
            .join(name);
        let (host, hub) = extensions.update(cx, |extensions, cx| {
            extensions.start(&fixture, cx).unwrap();
            let host = extensions.running.last().unwrap().host.clone();
            (host, extensions.hub.clone())
        });
        app_state
            .fs
            .as_fake()
            .insert_tree("/w", serde_json::json!({ "a.txt": text }))
            .await;
        let project = Project::test(app_state.fs.clone(), ["/w".as_ref()], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let opened = multi.update_in(cx, |multi, window, cx| {
            window.activate_window();
            multi.workspace().clone().update(cx, |workspace, cx| {
                workspace.open_abs_path("/w/a.txt".into(), Default::default(), window, cx)
            })
        });
        let editor = opened.await.unwrap().downcast::<Editor>().unwrap();
        cx.run_until_parked();

        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let reader = std::io::BufReader::new(server.try_clone().unwrap());
            hub.serve(reader, Box::new(server)).ok();
        });
        for message in [
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} }
            }),
            serde_json::json!({
                "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": {
                    "uri": "file:///w/a.txt", "languageId": "plaintext", "version": 1, "text": text
                } }
            }),
        ] {
            native_osscode_lsp::write_message(&mut client, &message).unwrap();
        }
        // Its commands exist once it is activated.
        wait_for(cx, |_| host.is_activated());
        (extensions, host, editor, client, cx)
    }

    /// The running extension's answer to `command`.
    fn ask(
        host: &Arc<ExtensionHost>,
        command: &str,
        arguments: Vec<serde_json::Value>,
        cx: &mut VisualTestContext,
    ) -> serde_json::Value {
        let answer = std::rc::Rc::new(RefCell::new(None));
        let (host, command, slot) = (host.clone(), command.to_string(), answer.clone());
        cx.spawn(async move |_| {
            let result = host.execute_command_returning(&command, arguments).await;
            *slot.borrow_mut() = Some(result.unwrap().unwrap_or_default());
        })
        .detach();
        wait_for(cx, |_| answer.borrow().is_some());
        answer.take().unwrap()
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn what_an_extension_draws_follows_the_text_and_goes_with_it(cx: &mut TestAppContext) {
        let (extensions, _host, editor, _client, cx) =
            with_document("decorations", "one\nTODO two\n", cx).await;
        let drawn = |cx: &mut VisualTestContext| {
            editor.update(cx, |editor, _| {
                (1..3)
                    .filter_map(|id| editor.extension_decorations(id).cloned())
                    .collect::<Vec<_>>()
            })
        };
        let text = |cx: &mut VisualTestContext| {
            editor.update_in(cx, |editor, window, cx| {
                editor.snapshot(window, cx).display_snapshot.text()
            })
        };
        wait_for(cx, |cx| drawn(cx).len() == 2);
        let shown = drawn(cx);
        let (todo, line) = (&shown[0], &shown[1]);
        assert_eq!(todo.ranges.len(), 1);
        assert_eq!(todo.style.font_weight, Some(gpui::FontWeight(700.)));
        assert!(todo.style.underline.is_some_and(|line| !line.wavy));
        cx.update(|_, cx| {
            use theme::ActiveTheme as _;
            assert_eq!(todo.style.color, Some(cx.theme().status().warning));
        });
        assert!(todo.style.background_color.is_some());
        assert!(todo.gutter_icon.is_some());
        assert_eq!(line.texts.len(), 1);
        // Before the range and after the line; only the first line of a text.
        assert!(text(cx).contains("> TODO twofirst\n"), "{}", text(cx));

        // The text moves, and what is drawn with it.
        editor.update_in(cx, |editor, window, cx| {
            editor.move_to_beginning(&Default::default(), window, cx);
            editor.insert("new\n", window, cx);
        });
        let moved = editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let range = editor.extension_decorations(1).unwrap().ranges[0].clone();
            snapshot.text_for_range(range).collect::<String>()
        });
        assert_eq!(moved, "TODO");

        // Nothing stays once the extension stopped.
        extensions.update(cx, |extensions, cx| {
            extensions.stop("native-osscode-host.decorations", cx)
        });
        cx.run_until_parked();
        assert!(drawn(cx).is_empty());
        assert_eq!(text(cx), "new\none\nTODO two\n");
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn an_extension_knows_where_the_cursor_is_and_moves_it(cx: &mut TestAppContext) {
        use language::Point;
        let (_extensions, host, editor, _client, cx) =
            with_document("selection", "one\nété two\n", cx).await;
        // The editor was shown before the session opened its document.
        wait_for(cx, |cx| {
            editor.update_in(cx, |editor, window, cx| {
                editor.change_selections(Default::default(), window, cx, |change| {
                    change.select_ranges([Point::new(1, 5)..Point::new(1, 0)])
                })
            });
            cx.run_until_parked();
            let hub_has_it = cx.update(|_, cx| {
                let hub = cx.global::<GlobalVsCodeExtensions>().0.read(cx).hub.clone();
                hub.is_open(&Uri::file("/w/a.txt", false))
            });
            hub_has_it
        });
        let mut report = serde_json::Value::Null;
        wait_for(cx, |cx| {
            report = ask(&host, "selection.report", Vec::new(), cx);
            report["main"] == serde_json::json!([1, 3, 1, 0])
        });
        // `été` is three characters for VS Code, five bytes for the editor.
        assert_eq!(report["text"], "été");
        assert_eq!(report["reversed"], true);

        let wanted = serde_json::json!([[1, 4, 1, 7], [0, 0, 0, 0]]);
        ask(&host, "selection.select", vec![wanted.clone()], cx);
        let selected = |cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let display = editor.display_snapshot(cx);
                let main = editor.selections.newest::<Point>(&display).range();
                (editor.selections.all::<Point>(&display).len(), main)
            })
        };
        wait_for(cx, |cx| {
            selected(cx) == (2, Point::new(1, 6)..Point::new(1, 9))
        });
        wait_for(cx, |cx| {
            ask(&host, "selection.report", Vec::new(), cx)["selections"] == wanted
        });
    }
}
