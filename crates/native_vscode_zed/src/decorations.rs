//! What extensions draw over the text (`window.createTextEditorDecorationType`,
//! `TextEditor.setDecorations`), turned into what Codoxa's editors can draw:
//! colors, weights, lines under and through the text, whole-line backgrounds,
//! text before and after a range, and gutter icons.
//!
//! VS Code makes a style sheet of a decoration. What Codoxa has no equivalent
//! of is left out: borders and outlines, letter spacing, cursors, icons inside
//! a line, the scroll bar's marks, and the hover messages.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::Arc;

use editor::{Editor, ExtensionDecorationText, ExtensionDecorations};
use gpui::{
    App, AppContext as _, Entity, EntityId, FontStyle, FontWeight, Global, HighlightStyle, Hsla,
    Image, ImageFormat, ImageSource, StrikethroughStyle, UnderlineStyle, WeakEntity, px,
};
use language::Bias;
use multi_buffer::Anchor;
use native_osscode_api::decoration::{
    Decoration, DecorationAppearance, DecorationAttachment, DecorationAttachments, DecorationColor,
    DecorationRangeBehavior, DecorationStyle,
};
use native_osscode_api::workspace::Uri;
use native_osscode_manifest::Manifest;
use native_osscode_theme::color::Color;
use theme::{ActiveTheme as _, GlobalTheme, Theme};

use crate::editors::{path_of, point, uri_of};

/// Most characters of a text drawn in a line, and most spaces a margin makes.
const MAX_TEXT: usize = 500;
const MAX_MARGIN: usize = 40;
/// Largest icon read from a `data:` uri.
const MAX_ICON_BYTES: usize = 256 * 1024;
/// A theme color may name another one, and so on, this many times.
const MAX_COLOR_ALIASES: usize = 4;

/// `contributes.colors`: a color's value (`#rrggbb`, or another color's id) in
/// dark and in light themes.
#[derive(Clone, Default)]
struct ContributedColor {
    dark: Option<String>,
    light: Option<String>,
}

struct DecorationType {
    extension: String,
    name: String,
    style: DecorationStyle,
    gutter_icon: Option<ImageSource>,
    /// By document.
    drawn: HashMap<String, Drawn>,
}

struct Drawn {
    decorations: Vec<Decoration>,
    /// Where they are in this buffer, which moves them along with the text:
    /// an editor opened on it later (a split) draws them there.
    anchors: Option<(EntityId, Vec<Range<Anchor>>)>,
}

#[derive(Default)]
struct Decorations {
    types: BTreeMap<usize, DecorationType>,
    next_type: usize,
    editors: Vec<WeakEntity<Editor>>,
    /// extension → color id → its defaults.
    colors: HashMap<String, HashMap<String, ContributedColor>>,
}

struct GlobalDecorations(Entity<Decorations>);

impl Global for GlobalDecorations {}

pub(crate) fn init(cx: &mut App) {
    let decorations = cx.new(|_| Decorations::default());
    cx.set_global(GlobalDecorations(decorations));
    // Colors depend on the theme.
    cx.observe_global::<GlobalTheme>(|cx| {
        let all = state(cx);
        let drawn: Vec<(usize, String)> = all
            .read(cx)
            .types
            .iter()
            .flat_map(|(id, kind)| kind.drawn.keys().map(|uri| (*id, uri.clone())))
            .collect();
        for (id, uri) in drawn {
            redraw(id, &uri, cx);
        }
    })
    .detach();
}

fn state(cx: &App) -> Entity<Decorations> {
    cx.global::<GlobalDecorations>().0.clone()
}

/// An editor was created: it draws what its document has, and its document is
/// forgotten with its last editor.
pub(crate) fn add_editor(editor: &Entity<Editor>, cx: &mut App) {
    let uri = uri_of(editor.read(cx), cx).map(|uri| uri.to_string());
    let ids: Vec<usize> = state(cx).update(cx, |state, _| {
        state.editors.retain(|editor| editor.upgrade().is_some());
        state.editors.push(editor.downgrade());
        let uri = uri.as_ref();
        state
            .types
            .iter()
            .filter(|(_, kind)| uri.is_some_and(|uri| kind.drawn.contains_key(uri)))
            .map(|(id, _)| *id)
            .collect()
    });
    for id in ids {
        redraw(id, uri.as_deref().unwrap_or_default(), cx);
    }
    cx.observe_release(editor, |editor, cx| {
        // Maybe not the one it was created on: a file saved under a name.
        let Some(uri) = uri_of(editor, cx).map(|uri| uri.to_string()) else {
            return;
        };
        if editors_of(&uri, cx).is_empty() {
            state(cx).update(cx, |state, _| {
                for kind in state.types.values_mut() {
                    kind.drawn.remove(&uri);
                }
            });
        }
    })
    .detach();
}

fn editors_of(uri: &str, cx: &App) -> Vec<Entity<Editor>> {
    state(cx)
        .read(cx)
        .editors
        .iter()
        .filter_map(WeakEntity::upgrade)
        .filter(|editor| uri_of(editor.read(cx), cx).is_some_and(|shown| shown.to_string() == uri))
        .collect()
}

/// Remembers the colors `extension` contributes, which its decorations name.
pub(crate) fn add_extension(extension: &str, manifest: &Manifest, cx: &mut App) {
    let contributions = manifest
        .contributes
        .get("colors")
        .and_then(|value| value.as_array());
    let colors = contributions
        .into_iter()
        .flatten()
        .filter_map(|color| {
            let value = |theme: &str| Some(color["defaults"][theme].as_str()?.to_string());
            Some((
                color["id"].as_str()?.to_string(),
                ContributedColor {
                    dark: value("dark"),
                    light: value("light"),
                },
            ))
        })
        .collect();
    state(cx).update(cx, |state, _| {
        state.colors.insert(extension.to_string(), colors);
    });
}

/// `extension` stopped: nothing it drew stays.
pub(crate) fn remove_extension(extension: &str, cx: &mut App) {
    let ids: Vec<usize> = state(cx).update(cx, |state, _| {
        state.colors.remove(extension);
        state
            .types
            .iter()
            .filter(|(_, kind)| kind.extension == extension)
            .map(|(id, _)| *id)
            .collect()
    });
    for id in ids {
        remove(id, cx);
    }
}

pub(crate) fn create_type(extension: &str, name: &str, style: &DecorationStyle, cx: &mut App) {
    remove_type(extension, name, cx);
    state(cx).update(cx, |state, _| {
        state.next_type += 1;
        state.types.insert(
            state.next_type,
            DecorationType {
                extension: extension.to_string(),
                name: name.to_string(),
                style: style.clone(),
                gutter_icon: None,
                drawn: HashMap::new(),
            },
        );
    });
}

pub(crate) fn remove_type(extension: &str, name: &str, cx: &mut App) {
    if let Some(id) = type_id(extension, name, cx) {
        remove(id, cx);
    }
}

fn type_id(extension: &str, name: &str, cx: &App) -> Option<usize> {
    let state = state(cx);
    let (id, _) = state
        .read(cx)
        .types
        .iter()
        .find(|(_, kind)| kind.extension == extension && kind.name == name)?;
    Some(*id)
}

fn remove(id: usize, cx: &mut App) {
    let removed = state(cx).update(cx, |state, _| state.types.remove(&id));
    for uri in removed.iter().flat_map(|kind| kind.drawn.keys()) {
        clear(id, uri, cx);
    }
}

fn clear(id: usize, uri: &str, cx: &mut App) {
    for editor in editors_of(uri, cx) {
        editor.update(cx, |editor, cx| {
            editor.set_extension_decorations(id, ExtensionDecorations::default(), cx)
        });
    }
}

pub(crate) fn set(
    extension: &str,
    name: &str,
    uri: &Uri,
    decorations: &[Decoration],
    cx: &mut App,
) {
    let Some(id) = type_id(extension, name, cx) else {
        return;
    };
    let uri = uri.to_string();
    let shown = !editors_of(&uri, cx).is_empty();
    state(cx).update(cx, |state, _| {
        let Some(kind) = state.types.get_mut(&id) else {
            return;
        };
        if decorations.is_empty() || !shown {
            kind.drawn.remove(&uri);
        } else {
            let mut decorations = decorations.to_vec();
            // What the editor searches by position.
            decorations.sort_by_key(|decoration| (decoration.range.start, decoration.range.end));
            kind.drawn.insert(
                uri.clone(),
                Drawn {
                    decorations,
                    anchors: None,
                },
            );
        }
    });
    if decorations.is_empty() {
        clear(id, &uri, cx);
    } else {
        redraw(id, &uri, cx);
    }
}

fn redraw(id: usize, uri: &str, cx: &mut App) {
    let editors = editors_of(uri, cx);
    let state = state(cx);
    let theme = cx.theme().clone();
    for editor in editors {
        let drawing = state.update(cx, |state, cx| {
            let kind = state.types.get_mut(&id)?;
            let empty = HashMap::new();
            let colors = state.colors.get(&kind.extension).unwrap_or(&empty);
            let palette = Palette {
                theme: &theme,
                contributed: colors,
            };
            let appearance = palette.appearance_of(&kind.style);
            if kind.gutter_icon.is_none() {
                kind.gutter_icon = appearance.gutter_icon.as_ref().and_then(image);
            }
            let drawn = kind.drawn.get_mut(uri)?;
            let buffer = editor.read(cx).buffer().clone();
            let snapshot = buffer.read(cx).snapshot(cx);
            let (known, anchors) = drawn.anchors.get_or_insert_with(|| {
                let anchors = drawn
                    .decorations
                    .iter()
                    .map(|decoration| anchors(&snapshot, decoration, kind.style.range_behavior))
                    .collect();
                (buffer.entity_id(), anchors)
            });
            // Another project's buffer of the same file: from the positions.
            let elsewhere: Vec<Range<Anchor>>;
            let ranges = if *known == buffer.entity_id() {
                &*anchors
            } else {
                elsewhere = drawn
                    .decorations
                    .iter()
                    .map(|decoration| {
                        self::anchors(&snapshot, decoration, kind.style.range_behavior)
                    })
                    .collect();
                &elsewhere
            };
            Some(palette.drawing(
                &kind.style,
                &appearance,
                kind.gutter_icon.clone(),
                &drawn.decorations,
                ranges,
                &snapshot,
            ))
        });
        if let Some(drawing) = drawing {
            editor.update(cx, |editor, cx| {
                editor.set_extension_decorations(id, drawing, cx)
            });
        }
    }
}

fn anchors(
    snapshot: &multi_buffer::MultiBufferSnapshot,
    decoration: &Decoration,
    behavior: DecorationRangeBehavior,
) -> Range<Anchor> {
    let start = point(snapshot, &decoration.range.start, Bias::Left);
    let end = point(snapshot, &decoration.range.end, Bias::Right).max(start);
    use DecorationRangeBehavior::*;
    let start = match behavior {
        OpenOpen | OpenClosed => snapshot.anchor_before(start),
        ClosedClosed | ClosedOpen => snapshot.anchor_after(start),
    };
    let end = match behavior {
        OpenOpen | ClosedOpen => snapshot.anchor_after(end),
        ClosedClosed | OpenClosed => snapshot.anchor_before(end),
    };
    start..end
}

/// The colors decorations name.
struct Palette<'a> {
    theme: &'a Theme,
    contributed: &'a HashMap<String, ContributedColor>,
}

impl Palette<'_> {
    fn is_light(&self) -> bool {
        self.theme.appearance().is_light()
    }

    fn color(&self, color: &DecorationColor) -> Option<Hsla> {
        match color {
            DecorationColor::Value(color) => Some(hsla(*color)),
            DecorationColor::Theme(id) => self.theme_color(id, MAX_COLOR_ALIASES),
        }
    }

    fn theme_color(&self, id: &str, aliases: usize) -> Option<Hsla> {
        if let Some(contributed) = self.contributed.get(id) {
            let value = if self.is_light() {
                contributed.light.as_deref()
            } else {
                contributed.dark.as_deref()
            }?;
            return match Color::from_hex(value) {
                Some(color) => Some(hsla(color)),
                None if aliases > 0 => self.theme_color(value, aliases - 1),
                None => None,
            };
        }
        let (colors, status) = (self.theme.colors(), self.theme.status());
        // VS Code's ids extensions use most, and Codoxa's closest color.
        Some(match id {
            "foreground" | "editor.foreground" => colors.editor_foreground,
            "editor.background" => colors.editor_background,
            "descriptionForeground" | "disabledForeground" => colors.text_muted,
            "editorCodeLens.foreground" | "editorInlayHint.foreground" => status.hint,
            "editorGhostText.foreground" => status.predictive,
            "editorLineNumber.foreground" => colors.editor_line_number,
            "editorLineNumber.activeForeground" => colors.editor_active_line_number,
            "errorForeground"
            | "editorError.foreground"
            | "problemsErrorIcon.foreground"
            | "list.errorForeground"
            | "charts.red" => status.error,
            "editorWarning.foreground"
            | "problemsWarningIcon.foreground"
            | "list.warningForeground"
            | "charts.yellow" => status.warning,
            "editorInfo.foreground" | "problemsInfoIcon.foreground" | "charts.blue" => status.info,
            "editorHint.foreground" => status.hint,
            "charts.green" => status.success,
            "editor.findMatchBackground" | "editor.findMatchHighlightBackground" => {
                colors.search_match_background
            }
            "editor.selectionBackground"
            | "editor.selectionHighlightBackground"
            | "editor.wordHighlightBackground" => colors.editor_document_highlight_read_background,
            "editor.wordHighlightStrongBackground" => {
                colors.editor_document_highlight_write_background
            }
            "editor.lineHighlightBackground" | "editor.rangeHighlightBackground" => {
                colors.editor_highlighted_line_background
            }
            "gitDecoration.addedResourceForeground" | "editorGutter.addedBackground" => {
                colors.version_control_added
            }
            "gitDecoration.modifiedResourceForeground" | "editorGutter.modifiedBackground" => {
                colors.version_control_modified
            }
            "gitDecoration.deletedResourceForeground" | "editorGutter.deletedBackground" => {
                colors.version_control_deleted
            }
            "terminal.ansiBlack" => colors.terminal_ansi_black,
            "terminal.ansiRed" => colors.terminal_ansi_red,
            "terminal.ansiGreen" => colors.terminal_ansi_green,
            "terminal.ansiYellow" => colors.terminal_ansi_yellow,
            "terminal.ansiBlue" => colors.terminal_ansi_blue,
            "terminal.ansiMagenta" => colors.terminal_ansi_magenta,
            "terminal.ansiCyan" => colors.terminal_ansi_cyan,
            "terminal.ansiWhite" => colors.terminal_ansi_white,
            _ => return None,
        })
    }

    /// What `style` says for the kind of theme in use.
    fn appearance_of(&self, style: &DecorationStyle) -> DecorationAppearance {
        let themed = if self.is_light() {
            &style.light
        } else {
            &style.dark
        };
        match themed {
            Some(themed) => over_appearance(themed, &style.appearance),
            None => style.appearance.clone(),
        }
    }

    fn drawing(
        &self,
        style: &DecorationStyle,
        appearance: &DecorationAppearance,
        gutter_icon: Option<ImageSource>,
        decorations: &[Decoration],
        ranges: &[Range<Anchor>],
        snapshot: &multi_buffer::MultiBufferSnapshot,
    ) -> ExtensionDecorations {
        let mut highlight = self.highlight(
            appearance.color.as_ref(),
            appearance.background_color.as_ref(),
            appearance.font_style.as_deref(),
            appearance.font_weight.as_deref(),
            appearance.text_decoration.as_deref(),
        );
        highlight.fade_out = appearance
            .opacity
            .as_deref()
            .and_then(|opacity| opacity.trim().parse::<f32>().ok())
            .filter(|opacity| (0. ..1.).contains(opacity))
            .map(|opacity| 1. - opacity);
        let line_background = style
            .whole_line
            .then(|| highlight.background_color.take())
            .flatten();

        let mut texts = Vec::new();
        for (decoration, range) in decorations.iter().zip(ranges) {
            let themed = if self.is_light() {
                &decoration.light
            } else {
                &decoration.dark
            };
            type Side = fn(&DecorationAttachments) -> Option<&DecorationAttachment>;
            let sides: [(Option<&DecorationAttachment>, Side, bool); 2] = [
                (appearance.before.as_ref(), |own| own.before.as_ref(), true),
                (appearance.after.as_ref(), |own| own.after.as_ref(), false),
            ];
            for (of_type, own, before) in sides {
                let layers = [
                    themed.as_ref().and_then(own),
                    own(&decoration.attachments),
                    of_type,
                ];
                let attachment = layers
                    .into_iter()
                    .flatten()
                    .cloned()
                    .reduce(|over, under| over_attachment(&over, &under));
                let Some((text, style)) = attachment.and_then(|each| self.text(&each)) else {
                    continue;
                };
                use multi_buffer::ToPoint as _;
                // What is typed at a text stays on the range's side of it.
                let position = if before {
                    snapshot.anchor_before(range.start.to_point(snapshot))
                } else {
                    snapshot.anchor_after(range.end.to_point(snapshot))
                };
                texts.push(ExtensionDecorationText {
                    position,
                    text,
                    style,
                });
            }
        }
        ExtensionDecorations {
            ranges: ranges.to_vec(),
            style: highlight,
            line_background,
            gutter_icon,
            texts,
        }
    }

    fn highlight(
        &self,
        color: Option<&DecorationColor>,
        background: Option<&DecorationColor>,
        font_style: Option<&str>,
        font_weight: Option<&str>,
        text_decoration: Option<&str>,
    ) -> HighlightStyle {
        let line = text_decoration.unwrap_or_default();
        let line_color = line.split_whitespace().find_map(Color::from_hex).map(hsla);
        HighlightStyle {
            color: color.and_then(|color| self.color(color)),
            background_color: background.and_then(|color| self.color(color)),
            font_style: match font_style.map(str::trim) {
                Some("italic") => Some(FontStyle::Italic),
                Some("oblique") => Some(FontStyle::Oblique),
                Some("normal") => Some(FontStyle::Normal),
                _ => None,
            },
            font_weight: match font_weight.map(str::trim) {
                Some("bold" | "bolder") => Some(FontWeight::BOLD),
                Some("normal") => Some(FontWeight::NORMAL),
                Some("lighter") => Some(FontWeight::LIGHT),
                Some(weight) => weight
                    .parse::<f32>()
                    .ok()
                    .filter(|weight| (1. ..=1000.).contains(weight))
                    .map(FontWeight),
                None => None,
            },
            underline: line.contains("underline").then(|| UnderlineStyle {
                thickness: px(1.),
                color: line_color,
                wavy: line.contains("wavy"),
            }),
            strikethrough: line.contains("line-through").then(|| StrikethroughStyle {
                thickness: px(1.),
                color: line_color,
            }),
            fade_out: None,
        }
    }

    /// The text of an attachment with its margins, and its style.
    fn text(&self, attachment: &DecorationAttachment) -> Option<(String, HighlightStyle)> {
        let content = attachment.content_text.as_deref()?;
        if content.is_empty() {
            return None;
        }
        let (left, right) = margins(attachment.margin.as_deref().unwrap_or_default());
        let mut text = " ".repeat(left);
        // One line: a line break would break the editor's rows.
        text.extend(
            content
                .chars()
                .take(MAX_TEXT)
                .map(|each| if each.is_control() { ' ' } else { each }),
        );
        text.extend(std::iter::repeat_n(' ', right));
        let style = self.highlight(
            attachment.color.as_ref(),
            attachment.background_color.as_ref(),
            attachment.font_style.as_deref(),
            attachment.font_weight.as_deref(),
            attachment.text_decoration.as_deref(),
        );
        Some((text, style))
    }
}

/// The left and right of a CSS margin, in characters.
fn margins(margin: &str) -> (usize, usize) {
    let characters = |length: &str| -> usize {
        let split = length
            .find(|each: char| !(each.is_ascii_digit() || each == '.'))
            .unwrap_or(length.len());
        let (number, unit) = length.split_at(split);
        let number: f32 = number.parse().unwrap_or(0.);
        let count = match unit {
            // A character is about 0.6em wide.
            "em" | "rem" => number / 0.6,
            "ch" => number,
            "px" => number / 8.,
            _ => 0.,
        };
        (count.round() as usize).min(MAX_MARGIN)
    };
    let parts: Vec<&str> = margin.split_whitespace().collect();
    match parts.as_slice() {
        [all] => (characters(all), characters(all)),
        [_, sides] | [_, sides, _] => (characters(sides), characters(sides)),
        [_, right, _, left, ..] => (characters(left), characters(right)),
        [] => (0, 0),
    }
}

fn hsla(color: Color) -> Hsla {
    gpui::Rgba {
        r: f32::from(color.r) / 255.,
        g: f32::from(color.g) / 255.,
        b: f32::from(color.b) / 255.,
        a: f32::from(color.a) / 255.,
    }
    .into()
}

/// The image a uri names: a local file, or a `data:` uri (what an extension
/// makes to color an icon as the person set it).
fn image(uri: &Uri) -> Option<ImageSource> {
    if let Some(path) = path_of(uri) {
        return Some(ImageSource::from(path));
    }
    if uri.scheme() != "data" {
        return None;
    }
    let (media, data) = uri.path().split_once(',')?;
    if data.len() > MAX_ICON_BYTES {
        return None;
    }
    let mut parameters = media.split(';');
    let format = match parameters.next()? {
        "image/svg+xml" => ImageFormat::Svg,
        "image/png" => ImageFormat::Png,
        _ => return None,
    };
    let bytes = if parameters.any(|parameter| parameter == "base64") {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .ok()?
    } else {
        // The uri's path is decoded already.
        data.as_bytes().to_vec()
    };
    Some(ImageSource::Image(Arc::new(Image::from_bytes(
        format, bytes,
    ))))
}

/// `over`, and what it does not say from `under`.
macro_rules! merged {
    ($type:ident, $over:expr, $under:expr, $($field:ident),+) => {
        $type { $($field: $over.$field.clone().or_else(|| $under.$field.clone())),+ }
    };
}

fn over_attachment(
    over: &DecorationAttachment,
    under: &DecorationAttachment,
) -> DecorationAttachment {
    merged!(
        DecorationAttachment,
        over,
        under,
        content_text,
        content_icon,
        color,
        background_color,
        border_color,
        border,
        font_style,
        font_weight,
        text_decoration,
        margin,
        width,
        height
    )
}

fn over_appearance(
    over: &DecorationAppearance,
    under: &DecorationAppearance,
) -> DecorationAppearance {
    let side = |over: &Option<DecorationAttachment>, under: &Option<DecorationAttachment>| match (
        over, under,
    ) {
        (Some(over), Some(under)) => Some(over_attachment(over, under)),
        (one, other) => one.clone().or_else(|| other.clone()),
    };
    let mut appearance = merged!(
        DecorationAppearance,
        over,
        under,
        color,
        background_color,
        border_color,
        outline_color,
        overview_ruler_color,
        opacity,
        border,
        border_radius,
        border_spacing,
        border_style,
        border_width,
        outline,
        outline_style,
        outline_width,
        font_style,
        font_weight,
        text_decoration,
        letter_spacing,
        cursor,
        gutter_icon,
        gutter_icon_size,
        before,
        after
    );
    appearance.before = side(&over.before, &under.before);
    appearance.after = side(&over.after, &under.after);
    appearance
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_margins_become_spaces() {
        assert_eq!(margins(""), (0, 0));
        assert_eq!(margins("0 0 0 3em"), (5, 0));
        assert_eq!(margins("0 1ch 0 0"), (0, 1));
        assert_eq!(margins("0 16px"), (2, 2));
        assert_eq!(margins("1ch"), (1, 1));
        assert_eq!(margins("0 0 0 9999em"), (MAX_MARGIN, 0));
        assert_eq!(margins("auto -3px"), (0, 0));
    }

    #[test]
    fn a_data_uri_is_an_icon_when_it_is_an_image() {
        let icon = |uri: &str| image(&Uri::parse(uri).unwrap());
        let bytes = |source| match source {
            Some(ImageSource::Image(image)) => image.bytes().to_vec(),
            _ => panic!("not an image"),
        };
        assert_eq!(bytes(icon("data:image/svg+xml,%3Csvg%2F%3E")), b"<svg/>");
        assert_eq!(bytes(icon("data:image/svg+xml;base64,PHN2Zy8+")), b"<svg/>");
        assert!(icon("data:text/html,x").is_none());
        assert!(icon("https://example.com/icon.svg").is_none());
        let huge = format!("data:image/png,{}", "a".repeat(MAX_ICON_BYTES + 1));
        assert!(icon(&huge).is_none());
    }

    #[test]
    fn the_theme_s_values_win_one_by_one() {
        let attachment = |text: Option<&str>, margin: Option<&str>| DecorationAttachment {
            content_text: text.map(Into::into),
            margin: margin.map(Into::into),
            ..Default::default()
        };
        let base = DecorationAppearance {
            opacity: Some("0.5".into()),
            after: Some(attachment(Some("a"), Some("1ch"))),
            ..Default::default()
        };
        let themed = DecorationAppearance {
            after: Some(attachment(Some("b"), None)),
            ..Default::default()
        };
        let merged = over_appearance(&themed, &base);
        assert_eq!(merged.opacity.as_deref(), Some("0.5"));
        assert_eq!(merged.after, Some(attachment(Some("b"), Some("1ch"))));
    }
}
