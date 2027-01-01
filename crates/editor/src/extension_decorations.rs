//! What VS Code extensions draw over the text
//! (`window.createTextEditorDecorationType`): styled ranges, whole-line
//! backgrounds, text before and after a range, and icons in the gutter. The
//! adapter (`native_vscode_zed`) resolves styles and positions; here they are
//! only kept and drawn.

use std::ops::Range;

use collections::{BTreeMap, HashMap};
use gpui::{Context, HighlightStyle, Hsla, ImageSource};
use multi_buffer::Anchor;
use project::InlayId;
use text::Rope;

use crate::{
    DisplayRow, Editor, HighlightKey, Inlay, LineHighlight, ToDisplayPoint as _,
    display_map::DisplaySnapshot, inlays::InlayContent,
};

/// A text drawn in the line but not in the document.
#[derive(Debug, Clone)]
pub struct ExtensionDecorationText {
    pub position: Anchor,
    pub text: String,
    pub style: HighlightStyle,
}

/// What one decoration type draws in an editor.
#[derive(Clone, Default)]
pub struct ExtensionDecorations {
    /// In the order of the document.
    pub ranges: Vec<Range<Anchor>>,
    pub style: HighlightStyle,
    /// The background of the whole lines the ranges are on.
    pub line_background: Option<Hsla>,
    /// Shown in the gutter of the first line of each range.
    pub gutter_icon: Option<ImageSource>,
    pub texts: Vec<ExtensionDecorationText>,
}

impl ExtensionDecorations {
    /// The ranges that touch `anchors`: a document may have thousands, and
    /// this runs at every frame.
    fn ranges_in<'a>(
        &'a self,
        anchors: &'a Range<Anchor>,
        snapshot: &'a DisplaySnapshot,
    ) -> impl Iterator<Item = &'a Range<Anchor>> {
        let buffer = snapshot.buffer_snapshot();
        let end = self
            .ranges
            .partition_point(|range| range.start.cmp(&anchors.end, buffer).is_le());
        self.ranges[..end]
            .iter()
            .filter(move |range| range.end.cmp(&anchors.start, buffer).is_ge())
    }
}

#[derive(Default)]
pub(crate) struct ExtensionDecorationState {
    types: BTreeMap<usize, ShownDecorations>,
    next_inlay: usize,
}

struct ShownDecorations {
    decorations: ExtensionDecorations,
    inlays: Vec<InlayId>,
}

impl Editor {
    /// Replaces what the decoration type `key` draws in this editor; the
    /// default draws nothing.
    pub fn set_extension_decorations(
        &mut self,
        key: usize,
        decorations: ExtensionDecorations,
        cx: &mut Context<Self>,
    ) {
        let previous = self.extension_decorations.types.remove(&key);
        let to_remove = previous.map_or_else(Vec::new, |shown| shown.inlays);
        let to_insert: Vec<Inlay> = decorations
            .texts
            .iter()
            .map(|text| {
                self.extension_decorations.next_inlay += 1;
                Inlay {
                    id: InlayId::ExtensionDecoration(self.extension_decorations.next_inlay),
                    position: text.position,
                    content: InlayContent::Styled(Rope::from(text.text.as_str()), text.style),
                }
            })
            .collect();
        let inlays: Vec<InlayId> = to_insert.iter().map(|inlay| inlay.id).collect();
        if !to_remove.is_empty() || !to_insert.is_empty() {
            self.splice_inlays(&to_remove, to_insert, cx);
        }

        let highlight = HighlightKey::ExtensionDecoration(key);
        let snapshot = self.buffer().read(cx).snapshot(cx);
        let highlighted: Vec<Range<Anchor>> = decorations
            .ranges
            .iter()
            .filter(|range| range.start.cmp(&range.end, &snapshot).is_lt())
            .cloned()
            .collect();
        if highlighted.is_empty() || decorations.style == HighlightStyle::default() {
            self.clear_highlights(highlight, cx);
        } else {
            self.highlight_text(highlight, highlighted, decorations.style, cx);
        }

        if !decorations.ranges.is_empty() || !inlays.is_empty() {
            self.extension_decorations.types.insert(
                key,
                ShownDecorations {
                    decorations,
                    inlays,
                },
            );
        }
        cx.notify();
    }

    /// What the type `key` draws here, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn extension_decorations(&self, key: usize) -> Option<&ExtensionDecorations> {
        let shown = self.extension_decorations.types.get(&key)?;
        Some(&shown.decorations)
    }

    /// Adds the whole-line backgrounds to `rows`, under the highlights the
    /// editor itself puts on a line.
    pub(crate) fn add_extension_line_backgrounds(
        &self,
        rows: &mut BTreeMap<DisplayRow, LineHighlight>,
        anchors: &Range<Anchor>,
        visible: Range<DisplayRow>,
        snapshot: &DisplaySnapshot,
    ) {
        for shown in self.extension_decorations.types.values() {
            let Some(background) = shown.decorations.line_background else {
                continue;
            };
            for range in shown.decorations.ranges_in(anchors, snapshot) {
                let start = range.start.to_display_point(snapshot).row();
                let end = range.end.to_display_point(snapshot).row();
                let first = start.0.max(visible.start.0);
                let last = end.0.min(visible.end.0.saturating_sub(1));
                for row in first..=last {
                    rows.entry(DisplayRow(row)).or_insert(LineHighlight {
                        background: background.into(),
                        border: None,
                        include_gutter: false,
                        type_id: None,
                    });
                }
            }
        }
    }

    /// The icon of each visible line that has one.
    pub(crate) fn extension_gutter_icons(
        &self,
        anchors: &Range<Anchor>,
        visible: Range<DisplayRow>,
        snapshot: &DisplaySnapshot,
    ) -> HashMap<DisplayRow, ImageSource> {
        let mut icons = HashMap::default();
        for shown in self.extension_decorations.types.values() {
            let Some(icon) = &shown.decorations.gutter_icon else {
                continue;
            };
            for range in shown.decorations.ranges_in(anchors, snapshot) {
                let row = range.start.to_display_point(snapshot).row();
                if visible.contains(&row) {
                    icons.entry(row).or_insert_with(|| icon.clone());
                }
            }
        }
        icons
    }
}
