//! What the editor answers when a VS Code extension asks the person
//! something: messages with buttons, input boxes, quick picks, file dialogs,
//! the clipboard, links, opening and saving documents.
//!
//! Each question is shown in the active window; with none open, it is
//! dismissed (the extension sees "nothing chosen"), never queued. Questions
//! that cannot be answered here yet (saving a document under another name,
//! changing the workspace folders, a document's language) are dismissed.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    ParentElement, PathPromptOptions, PromptButton, PromptLevel, Render, SharedString, Styled,
    Task, WeakEntity, Window,
};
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
struct Dismissed(Option<Reply>);

impl Drop for Dismissed {
    fn drop(&mut self) {
        if let Some(reply) = self.0.take() {
            reply(Answer::Choices(Vec::new()));
        }
    }
}

/// Shows `ask` and calls `reply` with the answer.
pub(crate) fn ask(cx: &mut App, ask: Ask, reply: Reply) {
    let guard = Dismissed(Some(reply));
    let reply: Reply = Box::new(move |answer| {
        let mut guard = guard;
        if let Some(reply) = guard.0.take() {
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
                // Not on top of what the user is doing: the question is dismissed.
                reply(Answer::Choices(Vec::new()));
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
                // Not on top of what the user is doing: the question is dismissed.
                reply(Answer::Choices(Vec::new()));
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
        Ask::ShowDocument { uri, .. } => {
            if uri.scheme() != "file" {
                return reply(Answer::Done(false));
            }
            let path = PathBuf::from(uri.fs_path(false));
            with_workspace(cx, reply, move |workspace, window, cx, reply| {
                let open = workspace.open_abs_path(path, OpenOptions::default(), window, cx);
                cx.spawn(async move |_, _| reply(Answer::Done(open.await.is_ok())))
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
        // Not answered yet: the extension sees them dismissed.
        other @ (Ask::SaveDocumentAs { .. }
        | Ask::UpdateWorkspaceFolders { .. }
        | Ask::SetLanguage { .. }) => reply(other.dismissed()),
    }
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
        reply(Answer::Choices(Vec::new()));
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
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
            app_state
        });
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (_multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx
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
        assert_eq!(*second.borrow(), Some(Answer::Choices(vec![])), "told, not left waiting");
        assert!(first.borrow().is_none(), "the user's question is still there");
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
