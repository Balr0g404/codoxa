//! What extensions know of Codoxa's editors, and do to them: the active
//! editor, the cursors, and moving them (`TextEditor.selection`).

use std::path::PathBuf;
use std::sync::Arc;

use editor::{Editor, EditorEvent, SelectionEffects, scroll::Autoscroll};
use gpui::{App, Context, Entity, Window};
use language::{Bias, PointUtf16, Unclipped};
use multi_buffer::MultiBufferSnapshot;
use native_osscode_api::workspace::{Position, Selection, Uri};
use native_osscode_lsp::Hub;
use workspace::Workspace;

/// Most cursors extensions are told of (the host takes no more).
const MAX_SELECTIONS: usize = 8_000;

/// The file an editor shows, if it shows one (not a multibuffer, nor an
/// unsaved buffer).
pub(crate) fn uri_of(editor: &Editor, cx: &App) -> Option<Uri> {
    let buffer = editor.buffer().read(cx).as_singleton()?;
    let file = buffer.read(cx).file()?;
    let path = file.as_local()?.abs_path(cx);
    Some(Uri::file(&path.to_string_lossy(), cfg!(windows)))
}

pub(crate) fn point(
    snapshot: &MultiBufferSnapshot,
    position: &Position,
    bias: Bias,
) -> language::Point {
    let clipped = snapshot.clip_point_utf16(
        Unclipped(PointUtf16::new(position.line, position.character)),
        bias,
    );
    snapshot.point_utf16_to_point(clipped)
}

/// The cursors of `editor`, the main one first.
fn selections_of(editor: &Editor, cx: &mut App) -> Vec<Selection> {
    let display = editor.display_snapshot(cx);
    let at = |point: PointUtf16| Position::new(point.row, point.column);
    let newest = editor.selections.newest_anchor().id;
    let mut selections = editor.selections.all::<PointUtf16>(&display);
    if let Some(main) = selections.iter().position(|each| each.id == newest) {
        selections[..=main].rotate_right(1);
    }
    selections
        .into_iter()
        .take(MAX_SELECTIONS)
        .map(|selection| Selection {
            anchor: at(selection.tail()),
            active: at(selection.head()),
        })
        .collect()
}

/// Tells `hub` about the editors of this workspace from now on.
pub(crate) fn observe(hub: Arc<Hub>, window: &mut Window, cx: &mut Context<Workspace>) {
    let this = cx.entity();
    cx.subscribe_in(&this, window, {
        let hub = hub.clone();
        move |workspace, _, event, window, cx| match event {
            workspace::Event::ActiveItemChanged | workspace::Event::PaneRemoved => {
                report(workspace, &hub, window, cx)
            }
            _ => {}
        }
    })
    .detach();
    // Of two windows, the one in front says which editor is active.
    cx.observe_window_activation(window, move |workspace, window, cx| {
        if window.is_window_active() {
            report(workspace, &hub, window, cx);
        }
    })
    .detach();
}

/// Says which files are shown, and which one is active. A tab that is not a
/// file (the settings, a terminal) leaves no active editor, as in VS Code.
fn report(workspace: &mut Workspace, hub: &Hub, window: &mut Window, cx: &mut Context<Workspace>) {
    if !window.is_window_active() {
        return;
    }
    let active = workspace.active_item_as::<Editor>(cx);
    let active_uri = active
        .as_ref()
        .and_then(|editor| uri_of(editor.read(cx), cx));
    let mut visible: Vec<Uri> = Vec::new();
    for pane in workspace.panes() {
        let shown = pane
            .read(cx)
            .active_item()
            .and_then(|item| item.downcast::<Editor>())
            .and_then(|editor| uri_of(editor.read(cx), cx));
        if let Some(uri) = shown
            && !visible.contains(&uri)
        {
            visible.push(uri);
        }
    }
    hub.set_editors(active_uri.clone(), visible);
    if let (Some(editor), Some(uri)) = (active, active_uri) {
        let selections = editor.update(cx, |editor, cx| selections_of(editor, cx));
        hub.set_selections(uri, selections, None);
    }
}

/// Tells `hub` when the cursors of this editor move.
pub(crate) fn observe_editor(hub: Arc<Hub>, window: &mut Window, cx: &mut Context<Editor>) {
    let this = cx.entity();
    cx.subscribe_in(&this, window, move |editor, _, event, window, cx| {
        let moved = matches!(event, EditorEvent::SelectionsChanged { local: true });
        if moved
            && editor.is_focused(window)
            && let Some(uri) = uri_of(editor, cx)
        {
            hub.set_selections(uri, selections_of(editor, cx), None);
        }
    })
    .detach();
}

/// Moves the cursors of the editor that shows `uri`: whether there is one.
pub(crate) fn select(
    workspace: &mut Workspace,
    uri: &Uri,
    selections: &[Selection],
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    let shows =
        |editor: &Entity<Editor>, cx: &App| uri_of(editor.read(cx), cx).as_ref() == Some(uri);
    let editor = workspace
        .active_item_as::<Editor>(cx)
        .filter(|editor| shows(editor, cx))
        .or_else(|| {
            workspace
                .items_of_type::<Editor>(cx)
                .find(|editor| shows(editor, cx))
        });
    let Some(editor) = editor else {
        return false;
    };
    editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        // The last one given to the editor is its main one; a range that ends
        // before it starts is a reversed selection.
        let ranges: Vec<_> = selections
            .iter()
            .rev()
            .map(|selection| {
                point(&snapshot, &selection.anchor, Bias::Left)
                    ..point(&snapshot, &selection.active, Bias::Left)
            })
            .collect();
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::fit()),
            window,
            cx,
            |change| change.select_ranges(ranges),
        );
    });
    true
}

/// The local file a `file:` uri names.
pub(crate) fn path_of(uri: &Uri) -> Option<PathBuf> {
    (uri.scheme() == "file").then(|| PathBuf::from(uri.fs_path(cfg!(windows))))
}
