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
use futures::StreamExt as _;
use futures::lock::Mutex;
use gpui::{
    Action, App, AppContext as _, AsyncApp, Context, ElementId, Entity, Global, SharedString, Task,
    WeakEntity, actions,
};
use native_osscode_api::{CommandHost, EditorHost, MessageSeverity, WindowHost};
use native_osscode_core::{ExtensionHost, HostReply, Notifications};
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
        FormatDocument
    ]
);

mod format;
mod themes;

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
}

#[derive(Default)]
struct VsCodeExtensions {
    running: Vec<Running>,
    /// The names of the themes each extension (`publisher.name`) contributed.
    themes: std::collections::HashMap<String, Vec<SharedString>>,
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
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |version: &str| -> (Vec<u64>, bool) {
        let (release, suffix) = version.split_once('-').unwrap_or((version, ""));
        (
            release
                .split('.')
                .map(|part| part.parse().unwrap_or(0))
                .collect(),
            suffix.is_empty(),
        )
    };
    parts(a).cmp(&parts(b))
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
    let beside_executable = std::env::current_exe()
        .ok()
        .and_then(|executable| Some(executable.parent()?.join("runtimes")));
    if let Some(dir) = beside_executable.filter(|dir| dir.join("node").join("host.js").is_file()) {
        return Some(dir);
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

pub fn init(cx: &mut App) {
    let extensions = start_extensions(cx);
    cx.set_global(GlobalVsCodeExtensions(extensions));
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &FormatDocument, window, cx| {
            format::run(workspace, window, cx)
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
        cx.update(|cx| match outcome {
            Ok(installed) => {
                let location = installed.extension.location.clone();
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
        self.running.retain(|running| running.id != id);
        remove_other_versions(location, manifest);
        if self.register_themes(location, manifest, cx) {
            theme_settings::reload_theme(cx);
        }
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
        self.running.clear();
        for names in std::mem::take(&mut self.themes).into_values() {
            themes::unregister(&names, cx);
        }
        let directory = extensions_dir();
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
            async move |this, cx| drain(this, generation, host, notifications, id, cx.clone()).await
        });

        self.running.push(Running {
            generation,
            id,
            host,
            commands: manifest.commands,
            activation,
            _tasks: vec![startup, drain],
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
    cx: AsyncApp,
) {
    let editor = ZedEditor {
        cx: cx.clone(),
        extension: id.clone(),
        next_toast: Cell::new(0),
        registered: RefCell::new(Vec::new()),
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
        .update(&mut cx.clone(), |extensions, _| {
            extensions
                .running
                .retain(|running| running.generation != generation);
        })
        .ok();
}

/// The host's view of Codoxa. Only what this milestone routes is implemented;
/// the host's defaults refuse or dismiss the rest.
struct ZedEditor {
    cx: AsyncApp,
    extension: String,
    next_toast: Cell<usize>,
    /// Commands the extension registered with `commands.registerCommand`.
    registered: RefCell<Vec<String>>,
}

impl EditorHost for ZedEditor {
    fn commands(&self) -> &dyn CommandHost {
        self
    }

    fn window(&self) -> &dyn WindowHost {
        self
    }
}

impl CommandHost for ZedEditor {
    fn register_command(&self, command: &str) {
        self.registered.borrow_mut().push(command.to_owned());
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
    use gpui::{TestAppContext, VisualTestContext};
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
    fn install_and_init(
        cx: &mut TestAppContext,
    ) -> (std::sync::Arc<AppState>, gpui::Entity<VsCodeExtensions>) {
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
        });
        // The extensions' runtimes are real processes: the test's executor
        // must be allowed to wait for them.
        cx.executor().allow_parking();
        cx.update(|cx| {
            let app_state = AppState::test(cx);
            settings::init(cx);
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
            init(cx);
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
                        "files": {
                            "download": "https://registry.test/files/x.vsix",
                            "sha256": "https://registry.test/files/x.sha256",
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
}
