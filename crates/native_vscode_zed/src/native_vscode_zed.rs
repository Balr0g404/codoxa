//! VS Code extensions in Codoxa (PLAN.md M15–M16): the adapter between the
//! editor and `native-osscode-host`.
//!
//! Extensions installed under `<data dir>/vscode-extensions` are started in a
//! JS runtime by the host. What they contribute to the command palette
//! (`contributes.commands`) is listed there, and running one activates its
//! extension if needed. What they show (`window.showInformationMessage`...)
//! becomes a toast in the active window.
//!
//! To bind a key to an extension's command, give the action its argument in
//! the keymap:
//!
//! ```json
//! { "bindings": { "ctrl-alt-h": ["vscode::ExecuteCommand", { "command": "helloWorld.sayHello" }] } }
//! ```

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use command_palette_hooks::{ExtensionCommand, GlobalExtensionCommands};
use futures::StreamExt as _;
use futures::lock::Mutex;
use gpui::{
    Action, App, AppContext as _, AsyncApp, Context, ElementId, SharedString, Task, WeakEntity,
    actions,
};
use native_osscode_api::{CommandHost, EditorHost, MessageSeverity, WindowHost};
use native_osscode_core::{ExtensionHost, HostReply, Notifications};
use native_osscode_manifest::{ActivationEvent, CommandContribution, Manifest};
use native_osscode_platform::NativePlatform;
use native_osscode_runtime::NodeRuntime;
use schemars::JsonSchema;
use serde::Deserialize;
use util::ResultExt as _;
use workspace::{MultiWorkspace, Toast, notifications::NotificationId};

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
        ReloadExtensions
    ]
);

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
    generation: usize,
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
    start_extensions(cx);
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

    /// Stops the running extensions and starts the ones on disk.
    fn reload(&mut self, cx: &mut Context<Self>) {
        // Dropping a `Running` stops its tasks and drops its host, which
        // stops the runtime.
        self.running.clear();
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
        // Newest folder name first: of two versions of one extension, the
        // one that sorts last is the one that starts.
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| {
                // A symlink could point anywhere.
                entry
                    .file_type()
                    .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
            })
            .map(|entry| entry.path())
            .filter(|path| path.join("package.json").is_file())
            .collect();
        paths.sort_by(|a, b| b.cmp(a));
        for path in paths {
            if let Err(error) = self.start(&path, cx) {
                log::error!("VS Code extension in {}: {error:#}", path.display());
                show_message(
                    cx,
                    MessageSeverity::Error,
                    format!("Cannot start the VS Code extension in {}: {error:#}", path.display()),
                );
            }
        }
    }

    fn start(&mut self, directory: &Path, cx: &mut Context<Self>) -> Result<()> {
        let manifest = Manifest::load(directory)
            .with_context(|| format!("reading the manifest in {}", directory.display()))?;
        if !manifest.has_code() {
            // Themes, grammars and the like are loaded without a runtime
            // (PLAN.md M17), not by this adapter yet.
            return Ok(());
        }
        let id = manifest.id().to_string();
        if self.running.iter().any(|running| running.id == id) {
            log::info!("another version of {id} is already running; skipping {}", directory.display());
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
            cx.background_executor().timer(Duration::from_millis(1)).await;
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
        self.cx
            .update(|cx| show_toast(cx, severity, text, toast));
    }
}

enum ToastSlot {
    /// One of an extension's slots.
    Extension(String),
    /// The adapter's own messages.
    Adapter,
}

fn show_message(cx: &mut App, severity: MessageSeverity, message: String) {
    show_toast(cx, severity, message, ToastSlot::Adapter);
}

/// A message made safe to show: one line of bounded length.
fn displayable(message: &str) -> String {
    let single_line: String = message
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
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
            assert!(Instant::now() < deadline, "timed out waiting for the extension");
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
            workspace::init(app_state.clone(), cx);
            let extensions = start_extensions(cx);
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
        let workspace = multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });

        let names: Vec<String> = cx.update(|_, cx| {
            GlobalExtensionCommands::collect(cx)
                .into_iter()
                .map(|command| command.name)
                .collect()
        });
        assert_eq!(names, ["Hello World: Say Hello"]);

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
        let workspace = multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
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
    async fn reloading_replaces_the_extensions_instead_of_adding_to_them(
        cx: &mut TestAppContext,
    ) {
        let _ = install_and_init(cx);
        let names = |cx: &mut TestAppContext| -> Vec<String> {
            cx.update(|cx| {
                GlobalExtensionCommands::collect(cx)
                    .into_iter()
                    .map(|command| command.name)
                    .collect()
            })
        };
        assert_eq!(names(cx), ["Hello World: Say Hello"]);
        cx.update(|cx| cx.dispatch_action(&ReloadExtensions));
        cx.update(|cx| cx.dispatch_action(&ReloadExtensions));
        assert_eq!(names(cx), ["Hello World: Say Hello"]);
    }

    #[gpui::test]
    async fn a_message_with_no_window_opens_none(cx: &mut TestAppContext) {
        let _ = install_and_init(cx);
        cx.update(|cx| {
            show_message(cx, MessageSeverity::Information, "nobody is looking".into())
        });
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
}
