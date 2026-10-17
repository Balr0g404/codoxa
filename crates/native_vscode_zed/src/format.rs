//! "VS Code: Format Document": the active file is formatted by the first
//! installed VS Code extension that registered a document formatter for its
//! language (Prettier, for one). The extension sees the text of the buffer, the
//! edits it answers are applied to the buffer as one change.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use editor::Editor;
use futures::lock::Mutex;
use gpui::{App, AppContext as _, Entity, SharedString, Window};
use language::Buffer;
use native_osscode_api::MessageSeverity;
use native_osscode_core::ExtensionHost;
use native_osscode_manifest::ActivationEvent;
use native_osscode_workspace::language::{FormattingOptions, ProviderKind};
use native_osscode_workspace::store::WorkspaceFolder;
use native_osscode_workspace::{DocumentEvent, TextDocument, TextEdit, Uri};
use workspace::Workspace;

/// Edits one formatter may answer with, and the total size of their text; a
/// runtime is untrusted.
const MAX_EDITS: usize = 50_000;
const MAX_EDITS_BYTES: usize = 32 * 1024 * 1024;

/// The files being formatted: a second request for one of them is refused, as
/// both would share one document in the runtime.
static IN_FLIGHT: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
    std::sync::Mutex::new(None);

struct InFlight(String);

impl InFlight {
    fn take(uri: &Uri) -> Option<Self> {
        let key = uri.to_string();
        let inserted = IN_FLIGHT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_default()
            .insert(key.clone());
        // Built only once the lock is released: dropping it takes the lock.
        inserted.then(|| Self(key))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut files = IN_FLIGHT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(files) = files.as_mut() {
            files.remove(&self.0);
        }
    }
}

/// A document opened in an extension's runtime, closed when this is dropped
/// (also when the task is cancelled).
struct Opened {
    host: Arc<ExtensionHost>,
    uri: Uri,
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.host
            .notify_document(&DocumentEvent::Close {
                uri: self.uri.clone(),
            })
            .ok();
    }
}

/// A running extension, as formatting needs it.
pub(crate) struct Formatter {
    pub host: Arc<ExtensionHost>,
    /// Activation is one request at a time (see `ExtensionHost::activate_on`).
    pub activation: Arc<Mutex<()>>,
}

/// What is formatted: a snapshot of the buffer.
struct Document {
    uri: Uri,
    language_id: String,
    text: String,
    version: clock::Global,
    options: FormattingOptions,
    folders: Vec<WorkspaceFolder>,
    /// A language server session has this document open in the runtimes:
    /// formatting uses it as it is, and does not close it afterwards.
    already_open: bool,
}

/// Language names whose VS Code id is not the name in lower case.
pub(crate) const SPECIAL_LANGUAGE_IDS: &[(&str, &str)] = &[
    ("TSX", "typescriptreact"),
    ("JSX", "javascriptreact"),
    ("JSONC", "jsonc"),
    ("Shell Script", "shellscript"),
    ("C++", "cpp"),
    ("C#", "csharp"),
    ("Plain Text", "plaintext"),
];

/// The VS Code language id for a Codoxa language name: the name, lower-cased,
/// except where VS Code says otherwise. The language server sends the same ids
/// (see `VsCodeBridge::language_ids`).
pub(crate) fn language_id(name: &str) -> String {
    SPECIAL_LANGUAGE_IDS
        .iter()
        .find(|(special, _)| *special == name)
        .map_or_else(|| name.to_lowercase(), |(_, id)| (*id).to_string())
}

/// Whether the runtimes' copy of a document a language server has open is
/// the buffer's text: edits are computed on the runtimes' copy and applied by
/// position to the buffer.
fn check_in_step(runtime_copy: Option<&str>, buffer_text: &str) -> Result<()> {
    match runtime_copy {
        Some(text) if text == buffer_text => Ok(()),
        Some(_) => Err(anyhow!(
            "the language server has not caught up with the latest edits; try again"
        )),
        None => Err(anyhow!(
            "the document was closed in the language server; try again"
        )),
    }
}

fn file_uri(path: &Path) -> Result<Uri> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow!("the path of the file is not valid UTF-8"))?;
    Ok(Uri::file(path, cfg!(windows)))
}

/// Edits (byte ranges of `document`'s text and their replacements), checked:
/// in bounds, in order, not overlapping.
pub(crate) fn byte_edits(
    document: &TextDocument,
    edits: &[TextEdit],
) -> Result<Vec<(std::ops::Range<usize>, String)>> {
    if edits.len() > MAX_EDITS {
        return Err(anyhow!("the formatter answered {} edits", edits.len()));
    }
    let total: usize = edits.iter().map(|edit| edit.new_text.len()).sum();
    if total > MAX_EDITS_BYTES {
        return Err(anyhow!("the formatter answered {total} bytes of text"));
    }
    let mut ranges = Vec::with_capacity(edits.len());
    for edit in edits {
        let range = document.byte_offset(edit.range.start)..document.byte_offset(edit.range.end);
        if range.start > range.end {
            return Err(anyhow!("the formatter answered an inverted range"));
        }
        ranges.push((range, edit.new_text.clone()));
    }
    // A stable sort keeps the order VS Code applies edits that insert at the
    // same place.
    ranges.sort_by_key(|(range, _)| (range.start, range.end));
    let mut end = 0;
    for (range, _) in &ranges {
        if range.start < end {
            return Err(anyhow!("the formatter answered overlapping edits"));
        }
        end = range.end;
    }
    Ok(ranges)
}

/// Formats the active editor's file; shows the outcome as a toast.
pub(crate) fn run(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut gpui::Context<Workspace>,
) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))
    else {
        return;
    };
    let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    let mut document = match snapshot(workspace, &buffer, cx) {
        Ok(document) => document,
        Err(error) => {
            return crate::show_message(
                cx,
                MessageSeverity::Error,
                format!("Cannot format: {error:#}"),
            );
        }
    };
    let Some(in_flight) = InFlight::take(&document.uri) else {
        return crate::show_message(
            cx,
            MessageSeverity::Information,
            "This file is already being formatted".into(),
        );
    };
    let extensions = cx.global::<crate::GlobalVsCodeExtensions>().0.read(cx);
    document.already_open = extensions.hub().is_open(&document.uri);
    if document.already_open {
        let runtime_copy = extensions.hub().document_text(&document.uri);
        if let Err(error) = check_in_step(runtime_copy.as_deref(), &document.text) {
            return crate::show_message(cx, MessageSeverity::Information, format!("{error:#}"));
        }
    }
    let formatters = extensions.formatters();
    if formatters.is_empty() {
        return crate::show_message(
            cx,
            MessageSeverity::Information,
            "No VS Code extension is running to format this file".into(),
        );
    }
    let language = SharedString::from(document.language_id.clone());
    let version = document.version.clone();
    let task = cx.background_spawn(async move {
        let _in_flight = in_flight;
        format(formatters, document).await
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let outcome = task.await;
        workspace
            .update(cx, |_, cx| {
                let severity = if outcome.is_err() {
                    MessageSeverity::Error
                } else {
                    MessageSeverity::Information
                };
                let message = match outcome {
                    Ok(Some((_, edits))) => match apply(&buffer, &version, edits, cx) {
                        Ok(0) => format!("Already formatted ({language})"),
                        Ok(count) => format!("Formatted ({count} changes)"),
                        Err(error) => format!("Cannot apply the formatting: {error:#}"),
                    },
                    Ok(None) => format!("No installed VS Code extension formats {language} files"),
                    Err(error) => format!("Formatting failed: {error:#}"),
                };
                crate::show_message(cx, severity, message);
            })
            .ok();
    })
    .detach();
}

fn snapshot(workspace: &Workspace, buffer: &Entity<Buffer>, cx: &App) -> Result<Document> {
    let buffer = buffer.read(cx);
    let path = buffer
        .file()
        .and_then(|file| file.as_local())
        .map(|file| file.abs_path(cx))
        .context("this buffer is not a file on disk")?;
    let language = buffer
        .language()
        .context("the language of the file is unknown")?;
    let settings = buffer.snapshot().settings_at(0, cx);
    let folders = workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .filter_map(|worktree| {
            let worktree = worktree.read(cx);
            Some((
                file_uri(worktree.abs_path().as_ref()).ok()?,
                worktree.root_name_str().to_string(),
            ))
        })
        .enumerate()
        .map(|(index, (uri, name))| WorkspaceFolder { uri, name, index })
        .collect();
    Ok(Document {
        uri: file_uri(&path)?,
        language_id: language_id(language.name().as_ref()),
        text: buffer.text(),
        version: buffer.version(),
        options: FormattingOptions {
            tab_size: settings.tab_size.get(),
            insert_spaces: !settings.hard_tabs,
        },
        folders,
        already_open: false,
    })
}

/// The edits of the first extension with a formatter for `document`.
async fn format(
    formatters: Vec<Formatter>,
    document: Document,
) -> Result<Option<(TextDocument, Vec<(std::ops::Range<usize>, String)>)>> {
    let text_document = TextDocument::new(
        document.uri.clone(),
        document.language_id.clone(),
        1,
        document.text.clone(),
    );
    let mut activation_error = None;
    for Formatter { host, activation } in formatters {
        // Activation comes first: the extension must be listening when it is
        // told about the document.
        let activated = {
            let _one_at_a_time = activation.lock().await;
            host.activate_on(&ActivationEvent::OnLanguage(document.language_id.clone()))
                .await
        };
        if let Err(error) = activated {
            log::error!(
                "activating an extension for {}: {error:#}",
                document.language_id
            );
            activation_error.get_or_insert(error);
            continue;
        }
        // A language server session may already have the document open in the
        // runtimes, kept up to date as the person types.
        let _opened = if document.already_open {
            None
        } else {
            host.set_workspace_folders(&document.folders)?;
            host.notify_document(&DocumentEvent::Open {
                uri: document.uri.clone(),
                language_id: document.language_id.clone(),
                version: 1,
                text: document.text.clone(),
            })?;
            Some(Opened {
                host: host.clone(),
                uri: document.uri.clone(),
            })
        };
        if !host.has_provider(ProviderKind::Formatting, &text_document) {
            continue;
        }
        if let Some(edits) = host
            .provide_formatting(&text_document, document.options)
            .await?
        {
            let edits = byte_edits(&text_document, &edits)?;
            return Ok(Some((text_document, edits)));
        }
    }
    if let Some(error) = activation_error {
        return Err(anyhow::Error::from(error).context("an extension could not be activated"));
    }
    Ok(None)
}

/// Applies `edits` to `buffer`, unless the buffer changed since `version`.
fn apply(
    buffer: &Entity<Buffer>,
    version: &clock::Global,
    edits: Vec<(std::ops::Range<usize>, String)>,
    cx: &mut App,
) -> Result<usize> {
    buffer.update(cx, |buffer, cx| {
        if buffer.version() != *version {
            return Err(anyhow!("the file changed while it was being formatted"));
        }
        let text = buffer.text();
        let changes: Vec<_> = edits
            .into_iter()
            .filter(|(range, new_text)| text.get(range.clone()) != Some(new_text.as_str()))
            .collect();
        let count = changes.len();
        if count > 0 {
            buffer.edit(changes, None, cx);
        }
        Ok(count)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use native_osscode_platform::NativePlatform;
    use native_osscode_runtime::NodeRuntime;
    use native_osscode_workspace::{Position, Range};

    fn host_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../native-osscode-host")
    }

    /// The host's `language-features` fixture, running: it formats plain text
    /// by upper-casing it and indenting it with the tab size asked for.
    fn running_fixture() -> Vec<Formatter> {
        let (host, _notifications) = ExtensionHost::launch(
            &NodeRuntime::new(host_dir().join("runtimes/node/host.js")),
            &NativePlatform,
            &host_dir().join("fixtures/language-features"),
        )
        .unwrap();
        let host = Arc::new(host);
        // Keep the notifications alive (and drained) as long as the host.
        std::mem::forget(_notifications);
        futures::executor::block_on(host.activate()).unwrap();
        vec![Formatter {
            host,
            activation: Arc::new(Mutex::new(())),
        }]
    }

    fn document(language: &str, text: &str) -> Document {
        Document {
            uri: Uri::file("/project/notes.txt", false),
            language_id: language.into(),
            text: text.into(),
            version: clock::Global::new(),
            options: FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
            },
            folders: Vec::new(),
            already_open: false,
        }
    }

    fn applied(text: &str, edits: &[(std::ops::Range<usize>, String)]) -> String {
        let mut result = text.to_string();
        for (range, new_text) in edits.iter().rev() {
            result.replace_range(range.clone(), new_text);
        }
        result
    }

    #[test]
    fn an_extension_formatter_formats_a_document_with_the_tab_size_asked_for() {
        let formatters = running_fixture();
        let outcome =
            futures::executor::block_on(format(formatters, document("plaintext", "hello\nworld")));
        let (_, edits) = outcome.unwrap().expect("the fixture formats plain text");
        assert_eq!(applied("hello\nworld", &edits), "  HELLO\nWORLD");
    }

    #[test]
    fn a_language_no_extension_formats_is_not_an_error() {
        let formatters = running_fixture();
        let outcome =
            futures::executor::block_on(format(formatters, document("rust", "fn main() {}")));
        assert!(outcome.unwrap().is_none());
    }

    #[test]
    fn language_ids_follow_vs_code() {
        assert_eq!(language_id("TSX"), "typescriptreact");
        assert_eq!(language_id("TypeScript"), "typescript");
        assert_eq!(language_id("Markdown"), "markdown");
    }

    #[test]
    fn overlapping_or_excessive_edits_are_refused() {
        let text = TextDocument::new(Uri::file("/a", false), "plaintext", 1, "hello world".into());
        let edit = |from: u32, to: u32, new_text: &str| TextEdit {
            range: Range::new(Position::new(0, from), Position::new(0, to)),
            new_text: new_text.into(),
        };
        let ordered = byte_edits(&text, &[edit(6, 11, "there"), edit(0, 5, "bye")]).unwrap();
        assert_eq!(applied("hello world", &ordered), "bye there");
        assert!(byte_edits(&text, &[edit(0, 6, "x"), edit(4, 8, "y")]).is_err());
        let many = vec![edit(0, 0, "x"); MAX_EDITS + 1];
        assert!(byte_edits(&text, &many).is_err());
    }

    #[gpui::test]
    fn edits_apply_unless_the_file_changed_meanwhile(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("hello world", cx));
        let version = buffer.read_with(cx, |buffer, _| buffer.version());
        // An edit that changes nothing is not counted.
        let none = cx.update(|cx| apply(&buffer, &version, vec![(0..5, "hello".into())], cx));
        assert_eq!(none.unwrap(), 0);
        let count = cx.update(|cx| apply(&buffer, &version, vec![(0..5, "bye".into())], cx));
        assert_eq!(count.unwrap(), 1);
        assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), "bye world");
        // `version` is now stale: the buffer changed.
        let stale = cx.update(|cx| apply(&buffer, &version, vec![(0..3, "x".into())], cx));
        assert!(stale.is_err());
        assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), "bye world");
    }

    #[test]
    fn inverted_ranges_and_oversized_answers_are_refused() {
        let text = TextDocument::new(
            Uri::file("/a", false),
            "plaintext",
            1,
            "héllo 😀 world".into(),
        );
        let at = |from: u32, to: u32, new_text: &str| TextEdit {
            range: Range::new(Position::new(0, from), Position::new(0, to)),
            new_text: new_text.into(),
        };
        // `Range::new` orders its ends: an inverted range can only come from
        // the wire, so build one by hand.
        let inverted = TextEdit {
            range: Range {
                start: Position::new(0, 5),
                end: Position::new(0, 1),
            },
            new_text: "x".into(),
        };
        assert!(byte_edits(&text, &[inverted]).is_err());
        let big = at(0, 0, &"x".repeat(MAX_EDITS_BYTES + 1));
        assert!(byte_edits(&text, &[big]).is_err());
        // Columns are UTF-16: an end in the middle of the emoji rounds down
        // to a character boundary.
        let edits = byte_edits(&text, &[at(7, 8, "!")]).unwrap();
        assert!(text.text().is_char_boundary(edits[0].0.start));
        assert!(text.text().is_char_boundary(edits[0].0.end));
        // Touching edits are not overlapping.
        assert!(byte_edits(&text, &[at(0, 2, "a"), at(2, 4, "b")]).is_ok());
    }

    #[test]
    fn a_file_is_formatted_by_one_request_at_a_time() {
        let uri = Uri::file("/project/one.txt", false);
        let first = InFlight::take(&uri).expect("free");
        assert!(InFlight::take(&uri).is_none());
        assert!(InFlight::take(&Uri::file("/project/two.txt", false)).is_some());
        drop(first);
        assert!(InFlight::take(&uri).is_some());
    }

    #[test]
    fn a_language_server_copy_that_lags_is_not_formatted() {
        assert!(check_in_step(Some("same"), "same").is_ok());
        assert!(check_in_step(Some("older"), "newer").is_err());
        assert!(check_in_step(None, "text").is_err());
    }
}
