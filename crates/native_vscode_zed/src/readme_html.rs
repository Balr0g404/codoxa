//! READMEs are Markdown with HTML mixed in (`<h3 align="center">`, `<img>`,
//! `<br/>`, `<details>`…): the Markdown renderer shows tags it does not know as
//! text. This turns the common ones into Markdown, outside code, and leaves
//! alone what is not plainly HTML (`Array<string>`, `<https://autolinks>`).

/// Tags that are converted or dropped; any other `<x>` is text.
const KNOWN_TAGS: &[&str] = &[
    "a",
    "abbr",
    "article",
    "aside",
    "audio",
    "b",
    "big",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "dd",
    "del",
    "details",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "font",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "i",
    "iframe",
    "img",
    "ins",
    "kbd",
    "li",
    "main",
    "mark",
    "nav",
    "ol",
    "p",
    "picture",
    "pre",
    "s",
    "section",
    "small",
    "source",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "svg",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "u",
    "ul",
    "video",
];

/// Longest tag looked at: a `<` with no `>` soon is not a tag.
const MAX_TAG: usize = 2000;

/// `value` of attribute `name` in the text of a tag (`<a href="x" title=y>`).
fn attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(name) {
        let start = from + found;
        from = start + name.len();
        let before_ok = start == 0
            || !lower.as_bytes()[start - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[start - 1] != b'-';
        let rest = tag[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let value = rest[1..].trim_start();
        return Some(match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or("").to_string(),
            _ => value
                .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .next()
                .unwrap_or("")
                .to_string(),
        });
    }
    None
}

fn is_web_link(link: &str) -> bool {
    link.starts_with("https://") || link.starts_with("http://")
}

struct Converter {
    out: String,
    /// Inside a heading or a summary: a line break in the text is a space.
    /// Each entry is what closes it if the document never does.
    inline: Vec<&'static str>,
    /// For each open `<a>`: the link, and where its text starts in `out`,
    /// when it was written as a web link.
    links: Vec<Option<(String, usize)>>,
    /// Inside `<pre>`: the text is code, copied as it is.
    in_pre: bool,
    /// A `<!--` was found with no `-->` after it: none will follow either.
    no_comment_end: bool,
}

impl Converter {
    fn block(&mut self) {
        if !self.out.ends_with("\n\n") && !self.out.is_empty() {
            while !self.out.ends_with('\n') || !self.out.ends_with("\n\n") {
                self.out.push('\n');
            }
        }
    }

    /// Text between tags.
    fn text(&mut self, text: &str) {
        if self.in_pre {
            self.out.push_str(
                &text
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&#39;", "'")
                    .replace("&amp;", "&"),
            );
            return;
        }
        if !self.inline.is_empty() {
            if let Some(at) = blank_line_at(text) {
                // A heading or summary nobody closed ends at the first blank line.
                self.text(&text[..at]);
                while !self.inline.is_empty() {
                    self.end_inline();
                }
                self.out.push_str("\n\n");
                self.text(&text[at..]);
                return;
            }
        }
        if self.inline.is_empty() {
            self.out.push_str(text);
        } else {
            let mut previous_space = self.out.ends_with(' ') || self.out.ends_with('\n');
            for character in text.chars() {
                let space = character.is_whitespace();
                if !(space && previous_space) {
                    self.out.push(if space { ' ' } else { character });
                }
                previous_space = space;
            }
        }
    }

    fn end_inline(&mut self) {
        let closer = self.inline.pop().unwrap_or("");
        let kept = self.out.trim_end().len();
        self.out.truncate(kept);
        self.out.push_str(closer);
    }

    fn tag(&mut self, name: &str, closing: bool, source: &str) {
        if name == "pre" {
            if closing && self.in_pre {
                self.in_pre = false;
                if !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
                self.out.push_str("```\n\n");
            } else if !closing && !self.in_pre {
                self.block();
                self.out.push_str("```\n");
                self.in_pre = true;
            }
            return;
        }
        if self.in_pre {
            return;
        }
        match name {
            "a" => {
                if closing {
                    if let Some(Some((href, start))) = self.links.pop() {
                        if self.out[start..].trim().is_empty() {
                            // A link that held only an image: nothing to click.
                            self.out.truncate(start - 1);
                        } else {
                            self.out.push_str(&format!("]({href})"));
                        }
                    }
                } else {
                    let href = attribute(source, "href")
                        .filter(|href| is_web_link(href))
                        .map(|href| {
                            href.replace(' ', "%20")
                                .replace('(', "%28")
                                .replace(')', "%29")
                        });
                    let link = href.map(|href| {
                        self.out.push('[');
                        (href, self.out.len())
                    });
                    self.links.push(link);
                }
            }
            "img" => {
                // Not loaded by the renderer: its description stands for it.
                if let Some(alt) = attribute(source, "alt").filter(|alt| !alt.trim().is_empty()) {
                    let alt: String = alt
                        .trim()
                        .chars()
                        .filter(|c| !matches!(c, '[' | ']' | '(' | ')'))
                        .collect();
                    self.out.push_str(&alt);
                }
            }
            "br" => self.out.push_str("  \n"),
            "hr" => {
                self.block();
                self.out.push_str("---\n\n");
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if closing {
                    self.end_inline();
                    self.out.push_str("\n\n");
                } else {
                    self.block();
                    let level = name[1..].parse::<usize>().unwrap_or(1);
                    self.out.push_str(&"#".repeat(level));
                    self.out.push(' ');
                    self.inline.push("");
                }
            }
            "p" | "div" | "center" | "section" | "article" | "header" | "footer" | "main"
            | "nav" | "aside" | "figure" | "figcaption" | "blockquote" | "table" | "details"
            | "dl" | "ul" | "ol" | "tr" | "caption" | "thead" | "tbody" | "tfoot" => {
                self.block();
                if name == "blockquote" && !closing {
                    self.out.push_str("> ");
                }
            }
            "li" | "dt" | "dd" => {
                if !closing {
                    if !self.out.ends_with('\n') {
                        self.out.push('\n');
                    }
                    self.out.push_str("- ");
                }
            }
            "td" | "th" => {
                if closing {
                    self.out.push_str("  ");
                }
            }
            "summary" => {
                if closing {
                    self.end_inline();
                    self.out.push_str("\n\n");
                } else {
                    self.block();
                    self.out.push_str("**");
                    self.inline.push("**");
                }
            }
            "b" | "strong" => self.out.push_str("**"),
            "i" | "em" | "cite" => self.out.push('*'),
            "s" | "strike" | "del" => self.out.push_str("~~"),
            "code" | "kbd" | "mark" if matches!(name, "code" | "kbd") => self.out.push('`'),
            // `span`, `picture`, `source`, `sup`, `sub`, `small`, `u`, `font`…
            // keep their text and lose their tags.
            _ => {}
        }
    }

    /// Converts `text` (no code in it).
    fn run(&mut self, text: &str) {
        let mut rest = text;
        while let Some(at) = rest.find('<') {
            self.text(&rest[..at]);
            let after = &rest[at..];
            let consumed = self.try_tag(after);
            match consumed {
                Some(length) => rest = &after[length..],
                None => {
                    self.out.push('<');
                    rest = &after[1..];
                }
            }
        }
        self.text(rest);
    }

    /// If `text` starts with a tag we know (or a comment), handles it and says
    /// how long it was.
    fn try_tag(&mut self, text: &str) -> Option<usize> {
        if let Some(comment) = text.strip_prefix("<!--") {
            if self.no_comment_end {
                return None;
            }
            let end = comment.find("-->");
            self.no_comment_end = end.is_none();
            return end.map(|end| 4 + end + 3);
        }
        let end = text
            .char_indices()
            .take(MAX_TAG)
            .find(|(_, c)| *c == '>')?
            .0;
        let source = &text[1..end];
        let (closing, body) = match source.strip_prefix('/') {
            Some(body) => (true, body),
            None => (false, source),
        };
        let name: String = body
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        // `<tag` must be followed by a space, `/` or the end: `<a:b>` is not one.
        let after_name = &body[name.len()..];
        let plain = after_name.is_empty()
            || after_name.starts_with(|c: char| c.is_whitespace() || c == '/');
        if name.is_empty() || !plain || !KNOWN_TAGS.contains(&name.as_str()) {
            return None;
        }
        self.tag(&name, closing, source);
        Some(end + 1)
    }
}

/// `markdown` with its HTML turned into Markdown: fenced code and inline code
/// are copied as they are.
pub(crate) fn html_to_markdown(markdown: &str) -> String {
    let mut converter = Converter {
        out: String::new(),
        inline: Vec::new(),
        links: Vec::new(),
        in_pre: false,
        no_comment_end: false,
    };
    // The marker that opened the fence: its character and how many.
    let mut in_fence: Option<(char, usize)> = None;
    let mut pending = String::new();
    let flush = |converter: &mut Converter, pending: &mut String| {
        if !pending.is_empty() {
            let start = converter.out.len();
            convert_outside_code(converter, pending);
            // Only what was converted is tidied: code is left as written.
            let converted = converter.out.split_off(start);
            converter.out.push_str(&tidy(&converted));
            pending.clear();
        }
    };
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = trimmed
            .chars()
            .next()
            .filter(|c| matches!(c, '`' | '~'))
            .map(|c| (c, trimmed.chars().take_while(|d| *d == c).count()))
            .filter(|(_, count)| *count >= 3);
        match (in_fence, marker) {
            (None, Some(open)) => {
                flush(&mut converter, &mut pending);
                in_fence = Some(open);
                converter.out.push_str(line);
            }
            (Some((fence, length)), Some((c, count)))
                if c == fence && count >= length && trimmed.trim_matches(c).trim().is_empty() =>
            {
                in_fence = None;
                converter.out.push_str(line);
            }
            (Some(_), _) => converter.out.push_str(line),
            (None, None) => pending.push_str(line),
        }
    }
    flush(&mut converter, &mut pending);
    while !converter.inline.is_empty() {
        converter.end_inline();
    }
    if converter.in_pre {
        converter.tag("pre", true, "");
    }
    converter.out.trim_matches('\n').to_string()
}

/// Where the first empty line of `text` starts (after a line break).
fn blank_line_at(text: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(newline) = text[start..].find('\n') {
        let line_end = start + newline + 1;
        let next = text[line_end..].find('\n').map(|n| line_end + n);
        match next {
            Some(next) if text[line_end..next].trim().is_empty() => return Some(start + newline),
            Some(_) => start = line_end,
            None => return None,
        }
    }
    None
}

/// Converts HTML in `text`, except inside backtick code spans.
fn convert_outside_code(converter: &mut Converter, text: &str) {
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
            let marker = &text[i..i + run];
            if let Some(close) = text[i + run..].find(marker) {
                converter.run(&text[start..i]);
                let end = i + run + close + run;
                converter.out.push_str(&text[i..end]);
                start = end;
                i = end;
                continue;
            }
            i += run;
        } else {
            i += 1;
        }
    }
    converter.run(&text[start..]);
}

/// No more than one blank line in a row, no trailing spaces; every line ends
/// with a newline.
fn tidy(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines() {
        let line = line.trim_end_matches([' ', '\t']);
        // Two trailing spaces are a Markdown hard break: kept when text follows.
        if line.trim().is_empty() {
            blank += 1;
            if blank <= 1 {
                result.push('\n');
            }
        } else {
            blank = 0;
            result.push_str(line);
            result.push('\n');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_centered_header_with_images_and_a_link_becomes_a_heading() {
        let html = "<h3 align=\"center\">\n  <img src=\"https://x/y.png\" width=\"100\" alt=\"Logo\"/><br/>\n  Catppuccin for <a href=\"https://code.visualstudio.com\">VSCode</a>\n  <img src=\"https://x/t.png\" height=\"30\"/>\n</h3>";
        let markdown = html_to_markdown(html);
        assert!(markdown.starts_with("### "), "{markdown:?}");
        assert!(
            markdown.contains("Catppuccin for [VSCode](https://code.visualstudio.com)"),
            "{markdown:?}"
        );
        assert!(!markdown.contains('<'), "{markdown:?}");
    }

    #[test]
    fn a_link_that_holds_only_an_image_disappears_and_badges_keep_no_html() {
        let html = "<p align=\"center\">\n<a href=\"https://github.com/x/stargazers\"><img src=\"https://img.shields.io/x\" alt=\"\"/></a>\n</p>\n\nText after.";
        let markdown = html_to_markdown(html);
        assert_eq!(markdown, "Text after.", "{markdown:?}");
    }

    #[test]
    fn details_and_summary_become_a_bold_line_and_the_rest_is_text() {
        let html = "<details>\n<summary>🌻 Latte</summary>\n<img src=\"https://x/latte.webp\"/>\n</details>\n<details>\n<summary>Frappé</summary>\n</details>";
        let markdown = html_to_markdown(html);
        assert!(markdown.contains("**🌻 Latte**"), "{markdown:?}");
        assert!(markdown.contains("**Frappé**"), "{markdown:?}");
        assert!(!markdown.contains('<'), "{markdown:?}");
    }

    #[test]
    fn code_is_never_touched_and_what_is_not_html_stays_text() {
        let text = "Use `<br/>` or:\n\n```html\n<h1>kept</h1>\n```\n\nAn Array<string> and <https://example.com> and a < b, <a:b>.";
        let markdown = html_to_markdown(text);
        assert!(markdown.contains("`<br/>`"), "{markdown:?}");
        assert!(markdown.contains("<h1>kept</h1>"), "{markdown:?}");
        assert!(markdown.contains("Array<string>"), "{markdown:?}");
        assert!(markdown.contains("<https://example.com>"), "{markdown:?}");
        assert!(markdown.contains("a < b, <a:b>"), "{markdown:?}");
    }

    #[test]
    fn only_web_links_are_kept_as_links_and_comments_go() {
        let html = "<!-- hidden -->Go <a href=\"javascript:alert(1)\">here</a> or <a href='https://x.test/a'>there</a>.";
        let markdown = html_to_markdown(html);
        assert_eq!(markdown, "Go here or [there](https://x.test/a).");
    }

    #[test]
    fn lists_emphasis_and_a_runaway_angle_bracket_are_handled() {
        let html = "<ul><li><b>one</b></li><li><em>two</em></li></ul>\n<kbd>Ctrl</kbd> + x <a href=\"https://x.test\"";
        let markdown = html_to_markdown(html);
        assert!(markdown.contains("- **one**"), "{markdown:?}");
        assert!(markdown.contains("- *two*"), "{markdown:?}");
        assert!(markdown.contains("`Ctrl`"), "{markdown:?}");
        assert!(
            markdown.ends_with("<a href=\"https://x.test\""),
            "an unfinished tag stays as it was: {markdown:?}"
        );
    }

    #[test]
    fn plain_markdown_is_left_alone() {
        let text = "# Title\n\nSome *text* with a [link](https://x.test) and `code`.\n\n- a\n- b";
        assert_eq!(html_to_markdown(text), text);
    }

    #[test]
    fn hostile_and_broken_text_never_panics() {
        let pieces = [
            "<",
            "<<",
            "<a",
            "<a href=",
            "</",
            "</a>",
            "<!--",
            "-->",
            "<img alt='",
            "é",
            "🌻",
            "`",
            "``",
            "```",
            "\n",
            "<h1>",
            "</h1>",
            "<summary>",
            "<b",
            ">",
            "<br/>",
            "<a href=\"https://x\">",
            "<pre>",
            "</pre>",
            "~~~",
        ];
        // Every pair and triple of pieces, in every order.
        for a in pieces {
            for b in pieces {
                for c in pieces {
                    let text = format!("{a}{b}{c}");
                    let converted = html_to_markdown(&text);
                    assert!(
                        converted.len() <= text.len() * 4 + 16,
                        "{text:?} -> {converted:?}"
                    );
                }
            }
        }
        let huge = "<a href=\"https://x\">".repeat(5000);
        assert!(html_to_markdown(&huge).len() < huge.len() * 2);
    }

    #[test]
    fn code_in_a_fence_is_left_as_written() {
        let markdown =
            "<b>x</b>\n\n```cpp\nauto f = [](int x) { return x; };\n\n\n  trailing   \n```\n";
        let converted = html_to_markdown(markdown);
        assert_eq!(
            converted,
            "**x**\n\n```cpp\nauto f = [](int x) { return x; };\n\n\n  trailing   \n```"
        );
    }

    #[test]
    fn pre_and_code_make_one_fenced_block() {
        let converted =
            html_to_markdown("a\n\n<pre><code>let a = 1 &lt; 2;\n</code></pre>\n\nrest");
        assert_eq!(converted, "a\n\n```\nlet a = 1 < 2;\n```\n\nrest");
        let stray = html_to_markdown("a\n</pre>\n\nrest");
        assert!(!stray.contains("```"), "{stray:?}");
        let unclosed = html_to_markdown("<pre>x");
        assert_eq!(unclosed.matches("```").count(), 2, "{unclosed:?}");
    }

    #[test]
    fn unterminated_comments_do_not_take_quadratic_time() {
        let started = std::time::Instant::now();
        let converted = html_to_markdown(&"<!--".repeat(100_000));
        assert!(converted.starts_with("<!--"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn a_heading_nobody_closes_ends_at_the_blank_line() {
        let converted = html_to_markdown("<h1>Title\n\nmore\nlines");
        assert_eq!(converted, "# Title\n\nmore\nlines");
        let summary = html_to_markdown("<summary>Open\n\nbody");
        assert_eq!(summary, "**Open**\n\nbody");
    }

    #[test]
    fn links_and_descriptions_cannot_break_the_markdown() {
        let converted = html_to_markdown(
            "<a href=\"https://x/a b_(c)\">t</a> <img alt=\"[a](javascript:alert(1))\">",
        );
        assert_eq!(converted, "[t](https://x/a%20b_%28c%29) ajavascript:alert1");
    }

    #[test]
    fn a_fence_closes_only_with_a_marker_as_long_as_its_own() {
        let markdown = "````\n```js\n<b>x</b>\n````\n<b>y</b>";
        assert_eq!(
            html_to_markdown(markdown),
            "````\n```js\n<b>x</b>\n````\n**y**"
        );
    }
}
