//! What the editor answers when a VS Code extension asks the person
//! something: messages with buttons, input boxes, quick picks, file dialogs,
//! the clipboard, links, opening and saving documents, the workspace folders
//! and a document's language.
//!
//! Each question is shown in the active window; with none open, it is
//! dismissed (the extension sees "nothing chosen"), never queued.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use editor::Editor;
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    ParentElement, PathPromptOptions, PromptButton, PromptLevel, Render, SharedString, Styled,
    Task, WeakEntity, Window,
};
use language::Bias;
use native_osscode_api::workspace::Uri;
use native_osscode_api::{Answer, Ask, MessageSeverity, QuickPickItem};
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{ModalView, MultiWorkspace, OpenOptions, Workspace};

/// Called with the answer, once.
pub(crate) type Reply = Box<dyn FnOnce(Answer) + 'static>;

/// Most characters of a question that are shown.
const MAX_TEXT: usize = 2000;

fn shown(text: &str) -> String {
    let mut shown: String = text.chars().take(MAX_TEXT).collect();
    if text.chars().count() > MAX_TEXT {
        shown.push('…');
    }
    shown
}

/// Answers "dismissed" if it is dropped before the question was answered: a
/// modal that was never built (another one was open), a task cancelled with its
/// window. An extension waiting on a question must always hear back.
/// It answers with the dismissal that fits the question (nothing chosen, not
/// done, no text).
struct Dismissed(Option<(Reply, Answer)>);

impl Drop for Dismissed {
    fn drop(&mut self) {
        if let Some((reply, dismissed)) = self.0.take() {
            reply(dismissed);
        }
    }
}

/// Shows `ask` and calls `reply` with the answer.
pub(crate) fn ask(cx: &mut App, ask: Ask, reply: Reply) {
    let guard = Dismissed(Some((reply, ask.dismissed())));
    let reply: Reply = Box::new(move |answer| {
        let mut guard = guard;
        if let Some((reply, _)) = guard.0.take() {
            reply(answer);
        }
    });
    // Deferred: this runs inside the extension's notification loop, which may
    // be running while the window is being updated.
    cx.defer(move |cx| answer(cx, ask, reply));
}

fn answer(cx: &mut App, ask: Ask, reply: Reply) {
    match ask {
        Ask::ClipboardRead => reply(Answer::Text(
            cx.read_from_clipboard().and_then(|item| item.text()),
        )),
        Ask::ClipboardWrite { text } => {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            reply(Answer::Done(true));
        }
        Ask::OpenExternal { uri } => {
            // Links to the web and mail; a file or an app's own scheme is
            // not something an extension opens on its own.
            let allowed = matches!(uri.scheme(), "http" | "https" | "mailto");
            if allowed {
                cx.open_url(&uri.to_string());
            }
            reply(Answer::Done(allowed));
        }
        Ask::Message {
            severity,
            message,
            detail,
            items,
            ..
        } => message_prompt(cx, severity, message, detail, items, reply),
        Ask::InputBox {
            title,
            prompt,
            value,
            placeholder,
            password,
            validation_message,
        } => with_workspace(cx, reply, move |workspace, window, cx, reply| {
            if workspace.has_active_modal(window, cx) {
                // Not on top of what the user is doing: the question is
                // dismissed (dropping the reply says so).
                drop(reply);
                return;
            }
            workspace.toggle_modal(window, cx, move |window, cx| {
                InputModal::new(
                    title,
                    prompt,
                    value,
                    placeholder,
                    password,
                    validation_message,
                    reply,
                    window,
                    cx,
                )
            });
        }),
        Ask::QuickPick {
            items,
            can_pick_many,
            title,
            placeholder,
        } => with_workspace(cx, reply, move |workspace, window, cx, reply| {
            if workspace.has_active_modal(window, cx) {
                // Not on top of what the user is doing: the question is
                // dismissed (dropping the reply says so).
                drop(reply);
                return;
            }
            workspace.toggle_modal(window, cx, move |window, cx| {
                QuickPickModal::new(items, can_pick_many, title, placeholder, reply, window, cx)
            });
        }),
        Ask::OpenDialog {
            can_select_files,
            can_select_folders,
            can_select_many,
            open_label,
            ..
        } => {
            let paths = cx.prompt_for_paths(PathPromptOptions {
                files: can_select_files,
                directories: can_select_folders,
                multiple: can_select_many,
                prompt: open_label.map(SharedString::from),
            });
            cx.spawn(async move |_| {
                let chosen = paths.await.ok().and_then(Result::ok).flatten();
                reply(Answer::Uris(
                    chosen
                        .into_iter()
                        .flatten()
                        .map(|path| Uri::file(&path.to_string_lossy(), false))
                        .collect(),
                ));
            })
            .detach();
        }
        Ask::SaveDialog { default_uri, .. } => {
            let directory = default_uri
                .as_ref()
                .map(|uri| PathBuf::from(uri.fs_path(false)))
                .and_then(|path| path.parent().map(PathBuf::from))
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default();
            let suggested = default_uri
                .as_ref()
                .and_then(|uri| uri.path().rsplit('/').next().map(str::to_owned));
            let path = cx.prompt_for_new_path(&directory, suggested.as_deref());
            cx.spawn(async move |_| {
                let chosen = path.await.ok().and_then(Result::ok).flatten();
                reply(Answer::Uris(
                    chosen
                        .into_iter()
                        .map(|path| Uri::file(&path.to_string_lossy(), false))
                        .collect(),
                ));
            })
            .detach();
        }
        Ask::ShowDocument { uri, selection, .. } => {
            if uri.scheme() != "file" {
                return reply(Answer::Done(false));
            }
            let path = PathBuf::from(uri.fs_path(false));
            with_workspace(cx, reply, move |workspace, window, cx, reply| {
                let open = workspace.open_abs_path(path, OpenOptions::default(), window, cx);
                cx.spawn_in(window, async move |_, cx| {
                    let item = open.await;
                    let shown = item.is_ok();
                    if let (Ok(item), Some(selection)) = (item, selection)
                        && let Some(editor) = item.downcast::<Editor>()
                    {
                        cx.update(|window, cx| select(&editor, &selection, window, cx))
                            .log_err();
                    }
                    reply(Answer::Done(shown));
                })
                .detach();
            });
        }
        Ask::Select { uri, selections } => {
            with_workspace(cx, reply, move |workspace, window, cx, reply| {
                reply(Answer::Done(crate::editors::select(
                    workspace,
                    &uri,
                    &selections,
                    window,
                    cx,
                )));
            });
        }
        Ask::SaveDocumentAs { uri } => {
            if uri.scheme() != "file" {
                return reply(Answer::Uris(Vec::new()));
            }
            let path = PathBuf::from(uri.fs_path(false));
            with_workspace(cx, reply, move |workspace, window, cx, reply| {
                let open =
                    workspace.open_abs_path(path.clone(), OpenOptions::default(), window, cx);
                let project = workspace.project().clone();
                cx.spawn_in(window, async move |_, cx| {
                    let answer = save_as(path, project, open, cx).await;
                    reply(Answer::Uris(answer.into_iter().collect()));
                })
                .detach();
            });
        }
        Ask::UpdateWorkspaceFolders {
            start,
            delete_count,
            add,
        } => with_workspace(
            cx,
            reply,
            move |workspace, _window, cx, reply| match update_folders(
                workspace,
                start,
                delete_count,
                &add,
                cx,
            ) {
                None => reply(Answer::Done(false)),
                Some(opening) => cx
                    .spawn(async move |_, _| {
                        let mut all = true;
                        for task in opening {
                            all &= task.await.log_err().is_some();
                        }
                        reply(Answer::Done(all));
                    })
                    .detach(),
            },
        ),
        Ask::SetLanguage { uri, language_id } => {
            if uri.scheme() != "file" {
                return reply(Answer::Done(false));
            }
            let path = PathBuf::from(uri.fs_path(false));
            with_workspace(cx, reply, move |workspace, window, cx, reply| {
                let open = workspace.open_abs_path(path, OpenOptions::default(), window, cx);
                let project = workspace.project().clone();
                cx.spawn_in(window, async move |_, cx| {
                    reply(Answer::Done(
                        set_language(project, open, &language_id, cx).await,
                    ));
                })
                .detach();
            });
        }
        Ask::SaveDocuments { uri, .. } => {
            let path = uri
                .filter(|uri| uri.scheme() == "file")
                .map(|uri| PathBuf::from(uri.fs_path(false)));
            with_workspace(cx, reply, move |workspace, window, cx, reply| match path {
                None => {
                    window.dispatch_action(Box::new(workspace::SaveAll { save_intent: None }), cx);
                    reply(Answer::Done(true));
                }
                Some(path) => {
                    // Saving is an action on the active item: show the
                    // document, then save it.
                    let open = workspace.open_abs_path(path, OpenOptions::default(), window, cx);
                    cx.spawn_in(window, async move |_, cx| {
                        let opened = open.await.is_ok();
                        if opened {
                            cx.update(|window, cx| {
                                window.dispatch_action(
                                    Box::new(workspace::Save { save_intent: None }),
                                    cx,
                                );
                            })
                            .log_err();
                        }
                        reply(Answer::Done(opened));
                    })
                    .detach();
                }
            });
        }
        Ask::ExecuteCommand { command, .. } => editor_command(cx, &command, reply),
    }
}

/// Selects `selection` (a VS Code range: lines and UTF-16 columns) in `editor`
/// and scrolls to it.
fn select(
    editor: &Entity<Editor>,
    selection: &native_osscode_workspace::Range,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let (a, b) = (
            crate::editors::point(&snapshot, &selection.start, Bias::Left),
            crate::editors::point(&snapshot, &selection.end, Bias::Right),
        );
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        editor.go_to_singleton_buffer_range(start..end, window, cx);
    });
}

/// Saves the document that `open` is opening under a name the person picks in
/// the system's dialog; the new path, or `None` when they gave up or it could
/// not be saved. (Saving again under the same name is a save, and is answered.)
async fn save_as(
    path: PathBuf,
    project: Entity<project::Project>,
    open: Task<anyhow::Result<Box<dyn workspace::item::ItemHandle>>>,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<Uri> {
    let item = open.await.log_err()?;
    let editor = item.downcast::<Editor>()?;
    let buffer = editor.read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())?;
    let directory = path.parent().map(PathBuf::from).unwrap_or_default();
    let suggested = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let chosen = cx
        .update(|_, cx| cx.prompt_for_new_path(&directory, suggested.as_deref()))
        .ok()?
        .await
        .ok()?
        .log_err()??;
    let (worktree, relative) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(&chosen, false, cx)
        })
        .await
        .log_err()?;
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    project
        .update(cx, |project, cx| {
            project.save_buffer_as(
                buffer,
                project::ProjectPath {
                    worktree_id,
                    path: relative,
                },
                cx,
            )
        })
        .await
        .log_err()?;
    Some(Uri::file(&chosen.to_string_lossy(), false))
}

/// `updateWorkspaceFolders(start, deleteCount, ...add)`: the visible folders
/// from `start` are removed (`delete_count` of them, all the rest when it is
/// not given) and the new ones are added after what stays: Codoxa keeps its
/// folders in the order they were opened, so `start` places the removals only.
/// Refused, as VS Code does, when there is nothing to do, a folder to add is
/// not a local one, appears twice or is already open. The folders' names are
/// not kept (Codoxa names a folder after its directory). Starts the work and
/// returns what to wait for, or `None` when it was refused.
fn update_folders(
    workspace: &mut Workspace,
    start: u32,
    delete_count: Option<u32>,
    add: &[(Uri, Option<String>)],
    cx: &mut Context<Workspace>,
) -> Option<Vec<Task<anyhow::Result<()>>>> {
    let project = workspace.project().clone();
    let current: Vec<(project::WorktreeId, PathBuf)> = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| {
            let worktree = worktree.read(cx);
            (worktree.id(), worktree.abs_path().to_path_buf())
        })
        .collect();
    let start = start as usize;
    if start > current.len() {
        return None;
    }
    let end = delete_count.map_or(current.len(), |count| {
        (start + count as usize).min(current.len())
    });
    if start == end && add.is_empty() {
        return None;
    }
    let mut wanted: Vec<PathBuf> = Vec::new();
    for (uri, _name) in add {
        if uri.scheme() != "file" {
            return None;
        }
        let path = PathBuf::from(uri.fs_path(false));
        let staying = current
            .iter()
            .enumerate()
            .any(|(index, (_, open))| (index < start || index >= end) && *open == path);
        if staying || wanted.contains(&path) {
            return None;
        }
        wanted.push(path);
    }
    Some(project.update(cx, |project, cx| {
        for (id, _) in &current[start..end] {
            project.remove_worktree(*id, cx);
        }
        wanted
            .into_iter()
            .map(|path| {
                let opening = project.find_or_create_worktree(path, true, cx);
                cx.background_spawn(async move { opening.await.map(|_| ()) })
            })
            .collect()
    }))
}

/// The name Zed gives the language that VS Code calls `language_id`, for the
/// ids that differ; the others are matched by name, ignoring case and
/// punctuation.
fn zed_language_name(language_id: &str) -> &str {
    match language_id {
        "javascriptreact" => "JavaScript",
        "typescriptreact" => "TSX",
        "shellscript" => "Shell Script",
        "plaintext" => "Plain Text",
        "csharp" => "C#",
        "cpp" => "C++",
        "fsharp" => "F#",
        "makefile" => "Make",
        "jade" => "Pug",
        "objective-c" => "Objective-C",
        "objective-cpp" => "Objective-C++",
        other => other,
    }
}

fn letters(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Gives the document the language whose id (VS Code's, `python`) or name
/// (Zed's, `Python`) is `language_id`.
async fn set_language(
    project: Entity<project::Project>,
    open: Task<anyhow::Result<Box<dyn workspace::item::ItemHandle>>>,
    language_id: &str,
    cx: &mut gpui::AsyncWindowContext,
) -> bool {
    let Some(item) = open.await.log_err() else {
        return false;
    };
    let Some(buffer) = item.downcast::<Editor>().and_then(|editor| {
        editor.read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())
    }) else {
        return false;
    };
    let registry = project.read_with(cx, |project, _| project.languages().clone());
    let wanted = letters(zed_language_name(language_id));
    let Some(name) = registry
        .language_names()
        .into_iter()
        .find(|name| letters(name.as_ref()) == wanted)
    else {
        return false;
    };
    let Some(language) = registry.language_for_name(name.as_ref()).await.log_err() else {
        return false;
    };
    project.update(cx, |project, cx| {
        project.set_language_for_buffer(&buffer, language, cx)
    });
    true
}

/// The Zed action that does what a VS Code command does, for the commands
/// extensions run most. Anything else is a command Codoxa has not got.
fn action_for(command: &str) -> Option<&'static str> {
    Some(match command {
        "workbench.action.files.save" => "workspace::Save",
        "workbench.action.files.saveAll" => "workspace::SaveAll",
        "workbench.action.files.saveAs" => "workspace::SaveAs",
        "workbench.action.closeActiveEditor" => "pane::CloseActiveItem",
        "workbench.action.showCommands" => "command_palette::Toggle",
        "workbench.action.quickOpen" => "file_finder::Toggle",
        "workbench.action.findInFiles" => "pane::DeploySearch",
        "workbench.action.openSettings" | "workbench.action.openSettingsJson" => {
            "zed::OpenSettings"
        }
        "workbench.action.openGlobalKeybindings" => "zed::OpenKeymap",
        "workbench.action.toggleSidebarVisibility" => "workspace::ToggleLeftDock",
        "workbench.view.extensions" => "vscode::ManageExtensions",
        "editor.action.formatDocument" => "editor::Format",
        "editor.action.rename" => "editor::Rename",
        "editor.action.revealDefinition" => "editor::GoToDefinition",
        "editor.action.triggerSuggest" => "editor::ShowCompletions",
        "editor.action.quickFix" => "editor::ToggleCodeActions",
        "editor.action.commentLine" => "editor::ToggleComments",
        "undo" => "editor::Undo",
        "redo" => "editor::Redo",
        _ => return None,
    })
}

/// Runs one of the editor's own commands: the answer is `null` once it was
/// sent to the active window, and nothing when Codoxa has no such command.
fn editor_command(cx: &mut App, command: &str, reply: Reply) {
    let action = action_for(command).and_then(|name| cx.build_action(name, None).log_err());
    let (Some(action), Some(window)) = (action, cx.active_window()) else {
        return reply(Answer::Text(None));
    };
    window
        .update(cx, |_, window, cx| window.dispatch_action(action, cx))
        .log_err();
    reply(Answer::Text(Some("null".into())));
}

/// Runs `then` in the active window's workspace; dismisses the question when
/// there is none.
fn with_workspace(
    cx: &mut App,
    reply: Reply,
    then: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>, Reply) + 'static,
) {
    let Some(window) = cx
        .active_window()
        .and_then(|window| window.downcast::<MultiWorkspace>())
    else {
        // Nothing to show it in: the answer of someone who is not there.
        drop(reply);
        return;
    };
    let mut slot = Some((reply, then));
    window
        .update(cx, |multi_workspace, window, cx| {
            let workspace = multi_workspace.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                if let Some((reply, then)) = slot.take() {
                    then(workspace, window, cx, reply);
                }
            });
        })
        .log_err();
}

fn message_prompt(
    cx: &mut App,
    severity: MessageSeverity,
    message: String,
    detail: Option<String>,
    items: Vec<String>,
    reply: Reply,
) {
    let Some(window) = cx.active_window() else {
        return reply(Answer::Choices(Vec::new()));
    };
    let level = match severity {
        MessageSeverity::Information => PromptLevel::Info,
        MessageSeverity::Warning => PromptLevel::Warning,
        MessageSeverity::Error => PromptLevel::Critical,
    };
    // The items are the buttons; a last one dismisses.
    let mut buttons: Vec<PromptButton> = items.iter().map(PromptButton::new).collect();
    let count = buttons.len();
    buttons.push(PromptButton::cancel(if count == 0 {
        "OK"
    } else {
        "Cancel"
    }));
    let message = shown(&message);
    let detail = detail.map(|detail| shown(&detail));
    let mut slot = Some(reply);
    let answered = window.update(cx, |_, window, cx| {
        window.prompt(level, &message, detail.as_deref(), &buttons, cx)
    });
    match answered {
        Ok(choice) => {
            if let Some(reply) = slot.take() {
                cx.spawn(async move |_| {
                    let chosen = choice.await.ok().filter(|index| *index < count);
                    reply(Answer::Choices(chosen.into_iter().collect()));
                })
                .detach();
            }
        }
        Err(_) => {
            if let Some(reply) = slot.take() {
                reply(Answer::Choices(Vec::new()));
            }
        }
    }
}

// ------------------------------------------------------------ input box

struct InputModal {
    field: Entity<InputField>,
    title: Option<SharedString>,
    prompt: Option<SharedString>,
    reply: Option<Reply>,
}

impl InputModal {
    #[allow(clippy::too_many_arguments)]
    fn new(
        title: Option<String>,
        prompt: Option<String>,
        value: Option<String>,
        placeholder: Option<String>,
        password: bool,
        validation_message: Option<String>,
        reply: Reply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field = cx.new(|cx| {
            let mut field = InputField::new(window, cx, &placeholder.unwrap_or_default());
            if password {
                field = field.masked(true);
            }
            field
        });
        field.update(cx, |field, cx| {
            if let Some(value) = &value {
                field.set_text(value, window, cx);
            }
            field.set_error(validation_message.map(SharedString::from), cx);
        });
        Self {
            field,
            title: title.map(|title| shown(&title).into()),
            prompt: prompt.map(|prompt| shown(&prompt).into()),
            reply: Some(reply),
        }
    }

    fn finish(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        if let Some(reply) = self.reply.take() {
            reply(Answer::Text(text));
        }
        cx.emit(DismissEvent);
    }
}

impl Drop for InputModal {
    // Dismissed some other way (a click outside): nothing was typed.
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            reply(Answer::Text(None));
        }
    }
}

impl Render for InputModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("VsCodeInputBox")
            .on_action(cx.listener(|this, _: &menu::Confirm, _window, cx| {
                let text = this.field.read(cx).text(cx);
                this.finish(Some(text), cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, _window, cx| {
                this.finish(None, cx);
            }))
            .w(rems(34.))
            .p_3()
            .gap_2()
            .elevation_3(cx)
            .when_some(self.title.clone(), |this, title| {
                this.child(Label::new(title).size(LabelSize::Large))
            })
            .when_some(self.prompt.clone(), |this, prompt| {
                this.child(Label::new(prompt).color(Color::Muted))
            })
            .child(self.field.clone())
    }
}

impl Focusable for InputModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.field.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for InputModal {}
impl ModalView for InputModal {}

// ------------------------------------------------------------ quick pick

struct QuickPickModal {
    picker: Entity<Picker<QuickPickDelegate>>,
}

impl QuickPickModal {
    fn new(
        items: Vec<QuickPickItem>,
        can_pick_many: bool,
        title: Option<String>,
        placeholder: Option<String>,
        reply: Reply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let checked: HashSet<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.picked && !item.separator)
            .map(|(index, _)| index)
            .collect();
        let delegate = QuickPickDelegate {
            modal: cx.entity().downgrade(),
            matches: (0..items.len()).collect(),
            items,
            can_pick_many,
            checked,
            placeholder: placeholder.or(title).unwrap_or_default().into(),
            selected_index: 0,
            reply: Some(reply),
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        Self { picker }
    }
}

impl Render for QuickPickModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("VsCodeQuickPick")
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

impl Focusable for QuickPickModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for QuickPickModal {}
impl ModalView for QuickPickModal {}

struct QuickPickDelegate {
    modal: WeakEntity<QuickPickModal>,
    items: Vec<QuickPickItem>,
    /// Indices into `items` of what the query leaves.
    matches: Vec<usize>,
    can_pick_many: bool,
    checked: HashSet<usize>,
    placeholder: SharedString,
    selected_index: usize,
    reply: Option<Reply>,
}

impl QuickPickDelegate {
    fn finish(&mut self, indices: Vec<usize>, cx: &mut Context<Picker<Self>>) {
        if let Some(reply) = self.reply.take() {
            reply(Answer::Choices(indices));
        }
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }
}

impl Drop for QuickPickDelegate {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            reply(Answer::Choices(Vec::new()));
        }
    }
}

impl PickerDelegate for QuickPickDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "VS Code quick pick"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        if self.can_pick_many {
            format!("{} (Enter ticks, Ctrl+Enter accepts)", self.placeholder)
                .trim()
                .into()
        } else {
            self.placeholder.to_string().into()
        }
    }

    fn match_count(&self) -> usize {
        self.matches.len()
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
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                query.is_empty()
                    || [
                        Some(&item.label),
                        item.description.as_ref(),
                        item.detail.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|text| text.to_lowercase().contains(&query))
            })
            .map(|(index, _)| index)
            .collect();
        self.selected_index = 0;
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        // Nothing matches the filter: Enter does nothing, as in VS Code.
        let Some(&index) = self.matches.get(self.selected_index) else {
            return;
        };
        if self.items[index].separator {
            return;
        }
        if !self.can_pick_many {
            return self.finish(vec![index], cx);
        }
        if secondary {
            let mut chosen: Vec<usize> = self.checked.iter().copied().collect();
            if chosen.is_empty() {
                chosen.push(index);
            }
            chosen.sort_unstable();
            return self.finish(chosen, cx);
        }
        if !self.checked.remove(&index) {
            self.checked.insert(index);
        }
        cx.notify();
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.finish(Vec::new(), cx);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let index = *self.matches.get(ix)?;
        let item = self.items.get(index)?;
        if item.separator {
            return Some(
                ListItem::new(ix).inset(true).disabled(true).child(
                    Label::new(shown(&item.label))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                ),
            );
        }
        let ticked = self.can_pick_many && self.checked.contains(&index);
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .child(
                            h_flex()
                                .gap_2()
                                .when(self.can_pick_many, |row| {
                                    row.child(Label::new(if ticked { "[x]" } else { "[ ]" }))
                                })
                                .child(Label::new(shown(&item.label)))
                                .when_some(item.description.clone(), |row, description| {
                                    row.child(
                                        Label::new(shown(&description))
                                            .color(Color::Muted)
                                            .size(LabelSize::Small),
                                    )
                                }),
                        )
                        .when_some(item.detail.clone(), |column, detail| {
                            column.child(
                                Label::new(shown(&detail))
                                    .color(Color::Muted)
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                        }),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use std::cell::RefCell;
    use std::rc::Rc;
    use workspace::AppState;

    /// Where the answer ends up.
    fn capture() -> (Rc<RefCell<Option<Answer>>>, Reply) {
        let slot = Rc::new(RefCell::new(None));
        let sink = slot.clone();
        (
            slot,
            Box::new(move |answer| *sink.borrow_mut() = Some(answer)),
        )
    }

    async fn window(cx: &mut TestAppContext) -> &mut VisualTestContext {
        window_with(cx, serde_json::json!({}), &[]).await.1
    }

    /// A window on a project made of `tree` (a fake file system), opened on `roots`.
    async fn window_with<'a>(
        cx: &'a mut TestAppContext,
        tree: serde_json::Value,
        roots: &[&str],
    ) -> (Entity<MultiWorkspace>, &'a mut VisualTestContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
            app_state
        });
        app_state.fs.as_fake().insert_tree("/", tree).await;
        let project = Project::test(
            app_state.fs.clone(),
            roots.iter().map(std::path::Path::new),
            cx,
        )
        .await;
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx))
    }

    fn file(path: &str) -> Uri {
        Uri::file(path, false)
    }

    #[gpui::test]
    async fn showing_a_document_selects_the_range_asked_for(cx: &mut TestAppContext) {
        let (multi, cx) = window_with(
            cx,
            serde_json::json!({ "w": { "a.txt": "hello\nwörld again\n" } }),
            &["/w"],
        )
        .await;
        let (answer, reply) = capture();
        let position = |line, character| native_osscode_workspace::Position { line, character };
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::ShowDocument {
                    uri: file("/w/a.txt"),
                    selection: Some(native_osscode_workspace::Range {
                        start: position(1, 0),
                        end: position(1, 5),
                    }),
                    preserve_focus: false,
                    preview: true,
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Done(true)));
        let selected = multi.update_in(cx, |multi, _, cx| {
            let workspace = multi.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                let editor = workspace.active_item_as::<Editor>(cx).expect("an editor");
                editor.update(cx, |editor, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let range = editor
                        .selections
                        .newest::<language::Point>(&editor.display_snapshot(cx))
                        .range();
                    snapshot.text_for_range(range).collect::<String>()
                })
            })
        });
        assert_eq!(selected, "wörld");
    }

    #[gpui::test]
    async fn saving_under_another_name_answers_with_the_new_path_or_nothing(
        cx: &mut TestAppContext,
    ) {
        let (_multi, cx) = window_with(
            cx,
            serde_json::json!({ "w": { "a.txt": "hello\n" } }),
            &["/w"],
        )
        .await;
        for (chosen, expected) in [(Some("/w/b.txt"), vec![file("/w/b.txt")]), (None, vec![])] {
            let (answer, reply) = capture();
            cx.update(|_, cx| {
                ask(
                    cx,
                    Ask::SaveDocumentAs {
                        uri: file("/w/a.txt"),
                    },
                    reply,
                )
            });
            cx.run_until_parked();
            cx.simulate_new_path_selection(|_| chosen.map(std::path::PathBuf::from));
            cx.run_until_parked();
            assert_eq!(*answer.borrow(), Some(Answer::Uris(expected)), "{chosen:?}");
        }
    }

    #[gpui::test]
    async fn the_workspace_folders_can_be_replaced(cx: &mut TestAppContext) {
        let (multi, cx) = window_with(
            cx,
            serde_json::json!({ "a": {}, "b": {}, "c": {} }),
            &["/a", "/b"],
        )
        .await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::UpdateWorkspaceFolders {
                    start: 0,
                    delete_count: Some(1),
                    add: vec![(file("/c"), None)],
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Done(true)));
        let folders: Vec<String> = multi.update_in(cx, |multi, _, cx| {
            let project = multi.workspace().read(cx).project().clone();
            let project = project.read(cx);
            project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned())
                .collect()
        });
        assert_eq!(folders, vec!["/b".to_string(), "/c".to_string()]);
        // Nothing starts past the end.
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::UpdateWorkspaceFolders {
                    start: 9,
                    delete_count: None,
                    add: vec![],
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Done(false)));
    }

    #[gpui::test]
    async fn a_document_takes_the_language_asked_for_by_its_vscode_id(cx: &mut TestAppContext) {
        let (multi, cx) = window_with(
            cx,
            serde_json::json!({ "w": { "a.txt": "x = 1\n" } }),
            &["/w"],
        )
        .await;
        let registry = multi.update_in(cx, |multi, _, cx| {
            let project = multi.workspace().read(cx).project().clone();
            project.read(cx).languages().clone()
        });
        registry.add(Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "Python".into(),
                ..Default::default()
            },
            None,
        )));
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::SetLanguage {
                    uri: file("/w/a.txt"),
                    language_id: "python".into(),
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Done(true)));
        let name = multi.update_in(cx, |multi, _, cx| {
            let workspace = multi.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                let editor = workspace.active_item_as::<Editor>(cx).expect("an editor");
                let buffer = editor.read(cx).buffer().read(cx).as_singleton().unwrap();
                buffer
                    .read(cx)
                    .language()
                    .map(|language| language.name().to_string())
            })
        });
        assert_eq!(name.as_deref(), Some("Python"));
        // A language that does not exist is refused.
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::SetLanguage {
                    uri: file("/w/a.txt"),
                    language_id: "klingon".into(),
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Done(false)));
    }

    #[gpui::test]
    async fn the_clipboard_is_read_and_written_for_the_extension(cx: &mut TestAppContext) {
        let (written, reply) = capture();
        cx.update(|cx| {
            ask(
                cx,
                Ask::ClipboardWrite {
                    text: "copied".into(),
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*written.borrow(), Some(Answer::Done(true)));
        let (read, reply) = capture();
        cx.update(|cx| ask(cx, Ask::ClipboardRead, reply));
        cx.run_until_parked();
        assert_eq!(*read.borrow(), Some(Answer::Text(Some("copied".into()))));
    }

    #[gpui::test]
    async fn only_web_and_mail_links_are_opened(cx: &mut TestAppContext) {
        for (link, opened) in [
            ("https://example.com/a", true),
            ("mailto:me@example.com", true),
            ("file:///etc/passwd", false),
            ("vscode://some.extension/x", false),
        ] {
            let (answer, reply) = capture();
            let uri = Uri::parse(link).unwrap();
            cx.update(|cx| ask(cx, Ask::OpenExternal { uri }, reply));
            cx.run_until_parked();
            assert_eq!(*answer.borrow(), Some(Answer::Done(opened)), "{link}");
        }
    }

    #[gpui::test]
    async fn the_editors_own_commands_become_actions_or_are_unknown(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        for (command, known) in [
            ("workbench.action.files.save", true),
            ("editor.action.formatDocument", true),
            ("workbench.action.nobodyKnows", false),
        ] {
            let (answer, reply) = capture();
            let command = command.to_string();
            cx.update(|_, cx| {
                ask(
                    cx,
                    Ask::ExecuteCommand {
                        command: command.clone(),
                        arguments: vec![],
                    },
                    reply,
                )
            });
            cx.run_until_parked();
            let expected = known.then(|| "null".to_string());
            assert_eq!(*answer.borrow(), Some(Answer::Text(expected)), "{command}");
        }
    }

    #[test]
    fn every_command_in_the_table_names_an_action_that_exists() {
        // The names are Zed's; a typo here would only show when an extension
        // ran the command. Built against the real registry.
        let app = gpui::TestAppContext::single();
        app.update(|cx| {
            let app_state = AppState::test(cx);
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            workspace::init(app_state, cx);
            for command in [
                "workbench.action.files.save",
                "workbench.action.files.saveAll",
                "workbench.action.files.saveAs",
                "workbench.action.closeActiveEditor",
                "workbench.action.showCommands",
                "workbench.action.quickOpen",
                "workbench.action.findInFiles",
                "workbench.action.openSettings",
                "workbench.action.openSettingsJson",
                "workbench.view.extensions",
                "workbench.action.openGlobalKeybindings",
                "workbench.action.toggleSidebarVisibility",
                "editor.action.formatDocument",
                "editor.action.rename",
                "editor.action.revealDefinition",
                "editor.action.triggerSuggest",
                "editor.action.quickFix",
                "editor.action.commentLine",
                "undo",
                "redo",
            ] {
                let name = action_for(command).expect(command);
                // Actions of crates this test does not initialize are
                // registered anyway (they are `inventory` submissions).
                assert!(cx.build_action(name, None).is_ok(), "{command} -> {name}");
            }
        });
    }

    #[gpui::test]
    async fn a_question_with_no_window_is_dismissed(cx: &mut TestAppContext) {
        let (answer, reply) = capture();
        cx.update(|cx| {
            ask(
                cx,
                Ask::QuickPick {
                    items: vec![],
                    can_pick_many: false,
                    title: None,
                    placeholder: None,
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Choices(vec![])));
    }

    #[gpui::test]
    async fn with_no_window_every_question_gets_the_dismissal_that_fits_it(
        cx: &mut TestAppContext,
    ) {
        let asks = vec![
            Ask::InputBox {
                title: None,
                prompt: None,
                value: None,
                placeholder: None,
                password: false,
                validation_message: None,
            },
            Ask::SaveDocumentAs {
                uri: file("/w/a.txt"),
            },
            Ask::SetLanguage {
                uri: file("/w/a.txt"),
                language_id: "python".into(),
            },
            Ask::UpdateWorkspaceFolders {
                start: 0,
                delete_count: None,
                add: vec![(file("/x"), None)],
            },
            Ask::ShowDocument {
                uri: file("/w/a.txt"),
                selection: None,
                preserve_focus: false,
                preview: false,
            },
        ];
        for each in asks {
            let expected = each.dismissed();
            let (answer, reply) = capture();
            cx.update(|cx| ask(cx, each.clone(), reply));
            cx.run_until_parked();
            assert_eq!(*answer.borrow(), Some(expected), "{each:?}");
        }
    }

    #[gpui::test]
    async fn saving_again_under_the_same_name_is_answered(cx: &mut TestAppContext) {
        let (_multi, cx) = window_with(
            cx,
            serde_json::json!({ "w": { "a.txt": "hello\n" } }),
            &["/w"],
        )
        .await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::SaveDocumentAs {
                    uri: file("/w/a.txt"),
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(std::path::PathBuf::from("/w/a.txt")));
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Uris(vec![file("/w/a.txt")])));
    }

    #[gpui::test]
    async fn workspace_folder_changes_that_vscode_refuses_are_refused(cx: &mut TestAppContext) {
        let (_multi, cx) = window_with(cx, serde_json::json!({ "a": {}, "b": {} }), &["/a"]).await;
        let cases = vec![
            // nothing to do
            (0, Some(0), vec![]),
            // already open
            (1, Some(0), vec![file("/a")]),
            // twice
            (1, Some(0), vec![file("/b"), file("/b")]),
            // not a local folder
            (
                1,
                Some(0),
                vec![Uri::parse("https://example.com/x").unwrap()],
            ),
        ];
        for (start, count, add) in cases {
            let (answer, reply) = capture();
            let add: Vec<_> = add.into_iter().map(|uri| (uri, None)).collect();
            cx.update(|_, cx| {
                ask(
                    cx,
                    Ask::UpdateWorkspaceFolders {
                        start,
                        delete_count: count,
                        add: add.clone(),
                    },
                    reply,
                )
            });
            cx.run_until_parked();
            assert_eq!(*answer.borrow(), Some(Answer::Done(false)), "{add:?}");
        }
    }

    #[gpui::test]
    async fn vscode_ids_that_differ_from_zeds_names_are_mapped(cx: &mut TestAppContext) {
        let (multi, cx) =
            window_with(cx, serde_json::json!({ "w": { "a.txt": "x\n" } }), &["/w"]).await;
        let registry = multi.update_in(cx, |multi, _, cx| {
            multi
                .workspace()
                .read(cx)
                .project()
                .read(cx)
                .languages()
                .clone()
        });
        for name in ["Plain Text", "C++"] {
            registry.add(Arc::new(language::Language::new(
                language::LanguageConfig {
                    name: name.into(),
                    ..Default::default()
                },
                None,
            )));
        }
        for id in ["plaintext", "cpp"] {
            let (answer, reply) = capture();
            cx.update(|_, cx| {
                ask(
                    cx,
                    Ask::SetLanguage {
                        uri: file("/w/a.txt"),
                        language_id: id.into(),
                    },
                    reply,
                )
            });
            cx.run_until_parked();
            assert_eq!(*answer.borrow(), Some(Answer::Done(true)), "{id}");
        }
    }

    #[gpui::test]
    async fn an_input_box_answers_with_what_was_typed(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::InputBox {
                    title: Some("Name".into()),
                    prompt: Some("Your name".into()),
                    value: Some("ab".into()),
                    placeholder: None,
                    password: false,
                    validation_message: Some("too short".into()),
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert!(answer.borrow().is_none(), "still open");
        cx.simulate_input("c");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Text(Some("abc".into()))));
    }

    #[gpui::test]
    async fn cancelling_an_input_box_answers_nothing(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::InputBox {
                    title: None,
                    prompt: None,
                    value: None,
                    placeholder: None,
                    password: true,
                    validation_message: None,
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.simulate_input("secret");
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Text(None)));
    }

    #[gpui::test]
    async fn a_second_question_is_dismissed_and_the_first_stays_open(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let question = || Ask::InputBox {
            title: None,
            prompt: None,
            value: Some("x".into()),
            placeholder: None,
            password: false,
            validation_message: None,
        };
        let (first, reply) = capture();
        cx.update(|_, cx| ask(cx, question(), reply));
        cx.run_until_parked();
        let (second, reply) = capture();
        cx.update(|_, cx| ask(cx, question(), reply));
        cx.run_until_parked();
        assert_eq!(
            *second.borrow(),
            Some(Answer::Text(None)),
            "told, not left waiting"
        );
        assert!(
            first.borrow().is_none(),
            "the user's question is still there"
        );
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(*first.borrow(), Some(Answer::Text(Some("x".into()))));
    }

    fn pick_items(labels: &[&str]) -> Vec<QuickPickItem> {
        labels
            .iter()
            .map(|label| QuickPickItem {
                label: (*label).into(),
                description: None,
                detail: None,
                picked: false,
                separator: false,
            })
            .collect()
    }

    #[gpui::test]
    async fn a_quick_pick_filters_and_answers_with_the_original_index(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::QuickPick {
                    items: pick_items(&["apple", "banana", "cherry"]),
                    can_pick_many: false,
                    title: None,
                    placeholder: Some("fruit".into()),
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.simulate_input("che");
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Choices(vec![2])));
    }

    #[gpui::test]
    async fn enter_on_a_filter_that_matches_nothing_keeps_the_pick_open(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::QuickPick {
                    items: pick_items(&["apple", "banana"]),
                    can_pick_many: false,
                    title: None,
                    placeholder: None,
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.simulate_input("zzzz");
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert!(answer.borrow().is_none(), "still waiting for a choice");
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Choices(vec![])));
    }

    #[gpui::test]
    async fn a_multiple_quick_pick_ticks_and_accepts_together(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::QuickPick {
                    items: pick_items(&["apple", "banana", "cherry"]),
                    can_pick_many: true,
                    title: None,
                    placeholder: None,
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm); // ticks apple
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm); // ticks cherry
        cx.run_until_parked();
        assert!(answer.borrow().is_none(), "not accepted yet");
        cx.dispatch_action(menu::SecondaryConfirm);
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Choices(vec![0, 2])));
    }

    #[gpui::test]
    async fn closing_a_quick_pick_answers_nothing(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::QuickPick {
                    items: pick_items(&["apple"]),
                    can_pick_many: false,
                    title: None,
                    placeholder: None,
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Choices(vec![])));
    }

    #[gpui::test]
    async fn a_message_with_buttons_answers_with_the_button_pressed(cx: &mut TestAppContext) {
        let cx = window(cx).await;
        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::Message {
                    severity: MessageSeverity::Warning,
                    message: "Reload?".into(),
                    detail: None,
                    modal: false,
                    items: vec!["Yes".into(), "No".into()],
                },
                reply,
            )
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("No");
        cx.run_until_parked();
        assert_eq!(*answer.borrow(), Some(Answer::Choices(vec![1])));

        let (answer, reply) = capture();
        cx.update(|_, cx| {
            ask(
                cx,
                Ask::Message {
                    severity: MessageSeverity::Information,
                    message: "Sure?".into(),
                    detail: Some("details".into()),
                    modal: true,
                    items: vec!["Go".into()],
                },
                reply,
            )
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(
            *answer.borrow(),
            Some(Answer::Choices(vec![])),
            "cancel is no choice"
        );
    }
}
