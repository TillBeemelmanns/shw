//! Syntax highlighting (syntect) for code blocks and source files.

use std::sync::OnceLock;

use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color, FontStyle, ScopeSelectors, StyleModifier, Theme as SynTheme, ThemeItem, ThemeSettings,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

use crate::doc::{hard_wrap, Doc};
use crate::ui::{Rgb, Span, Style, Theme};

pub fn syntaxes() -> &'static SyntaxSet {
    static S: OnceLock<SyntaxSet> = OnceLock::new();
    S.get_or_init(two_face::syntax::extra_newlines)
}

/// A colour in the dark and in the light theme.
type DarkLight = (u32, u32);

/// GitHub's syntax colours: dark, light (text and, for diffs, background)
/// and the scopes they apply to. For scopes matched by several rules the
/// most specific selector wins, then the last one.
#[rustfmt::skip]
const COLORS: &[(DarkLight, Option<DarkLight>, bool, &str)] = &[
    (TEXT, None, false, "source, text"),
    (COMMENT, None, false, "comment, punctuation.definition.comment"),
    (STRING, None, false, "string, punctuation.definition.string, constant.character.escape"),
    (CONSTANT, None, false, "constant, support.constant, variable.other.constant, variable.language.constant, \
        entity.other.attribute-name, meta.annotation"),
    (KEYWORD, None, false, "keyword, storage"),
    (FUNCTION, None, false, "entity.name.function, support.function, variable.function"),
    (TAG, None, false, "entity.name.tag, meta.mapping.key string"),
    (VARIABLE, None, false, "entity.name.class, entity.other.inherited-class"),
    // where GitHub's grammar for a language differs from the rules above
    (TEXT, None, false, "entity.name.tag.toml, variable.function.shell, \
        meta.group.expansion.parameter.shell variable, meta.group.expansion.parameter.shell punctuation"),
    (STRING, None, false, "comment.block.documentation.python, \
        comment.block.documentation.python punctuation.definition.comment"),
    (CONSTANT, None, false, "source.rust keyword.operator, source.python keyword.operator, \
        source.js keyword.operator, variable.other.member.rust, support.function.echo.shell, \
        support.function.cd.shell, variable.function.member.c++, variable.function.python"),
    (FUNCTION, None, false, "support.macro.rust, meta.annotation.python, entity.name.table.toml"),
    (VARIABLE, None, false, "constant.other.rust, meta.annotation.parameters.rust"),
    (HEADING, None, true, "markup.heading"),
    ((0xffdcd7, 0x82071e), Some((0x67060c, 0xffebe9)), false, "markup.deleted"),
    ((0xaff5b4, 0x116329), Some((0x033a16, 0xdafbe1)), false, "markup.inserted"),
    ((0xd2a8ff, 0x8250df), None, true, "meta.diff.range, meta.diff.header"),
];
const TEXT: DarkLight = (0xf0f6fc, 0x1f2328);
const COMMENT: DarkLight = (0x9198a1, 0x59636e);
const STRING: DarkLight = (0xa5d6ff, 0x0a3069);
const CONSTANT: DarkLight = (0x79c0ff, 0x0550ae);
const KEYWORD: DarkLight = (0xff7b72, 0xcf222e);
const FUNCTION: DarkLight = (0xd2a8ff, 0x6639ba);
const TAG: DarkLight = (0x7ee787, 0x0550ae);
const VARIABLE: DarkLight = (0xffa657, 0x953800);
const HEADING: DarkLight = (0x1f6feb, 0x0550ae);

fn theme(dark: bool) -> &'static SynTheme {
    static DARK: OnceLock<SynTheme> = OnceLock::new();
    static LIGHT: OnceLock<SynTheme> = OnceLock::new();
    let color = |(d, l): DarkLight| {
        let Rgb(r, g, b) = Rgb::hex(if dark { d } else { l });
        Color { r, g, b, a: 255 }
    };
    let cell = if dark { &DARK } else { &LIGHT };
    cell.get_or_init(|| SynTheme {
        settings: ThemeSettings {
            foreground: Some(color(TEXT)),
            // transparent: the code block's own background shows
            background: Some(Color {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            }),
            ..Default::default()
        },
        scopes: COLORS
            .iter()
            .map(|(fg, bg, bold, scopes)| ThemeItem {
                scope: scopes.parse::<ScopeSelectors>().expect("valid selectors"),
                style: StyleModifier {
                    foreground: Some(color(*fg)),
                    background: bg.map(color),
                    font_style: Some(if *bold {
                        FontStyle::BOLD
                    } else {
                        FontStyle::empty()
                    }),
                },
            })
            .collect(),
        ..Default::default()
    })
}

/// Load the grammars in the background, so that they are ready by the time
/// the first document is laid out.
pub fn warm() {
    std::thread::spawn(syntaxes);
}

/// Resolve a fenced-code language token or file name to a syntax.
pub fn find_syntax(token: &str) -> Option<&'static SyntaxReference> {
    let ss = syntaxes();
    let t = token.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let alias = match t.as_str() {
        "sh" | "shell" | "zsh" | "console" | "shellsession" | "bash" => "bash",
        "js" | "javascript" | "jsx" | "mjs" | "cjs" => "js",
        // the TypeScript grammar takes 0.1 s to compile
        "ts" | "typescript" | "tsx" => "js",
        "py" | "python" | "python3" => "py",
        "rs" | "rust" => "rs",
        "yml" | "yaml" => "yaml",
        "md" | "markdown" => "md",
        "c++" | "cpp" | "cxx" | "hpp" => "cpp",
        "cs" | "csharp" | "c#" => "cs",
        "ini" | "cfg" | "conf" => "ini",
        "dockerfile" | "docker" => "dockerfile",
        "json" | "jsonc" | "json5" => "json",
        "golang" | "go" => "go",
        "objc" | "objective-c" => "m",
        other => other,
    };
    ss.find_syntax_by_token(alias)
        .or_else(|| ss.find_syntax_by_extension(alias))
        .or_else(|| ss.find_syntax_by_name(token))
        .or_else(|| {
            std::path::Path::new(&t)
                .extension()
                .and_then(|e| ss.find_syntax_by_extension(&e.to_string_lossy()))
        })
}

/// Highlight text into one span list per line (tabs expanded, newlines stripped).
pub fn highlight(
    text: &str,
    syntax: Option<&SyntaxReference>,
    colors: &Theme,
    max_lines: usize,
) -> Vec<Vec<Span>> {
    let ss = syntaxes();
    let syntax = syntax.unwrap_or_else(|| ss.find_syntax_plain_text());
    let mut h = HighlightLines::new(syntax, theme(colors.dark));
    let mut out = Vec::new();
    for (i, line) in LinesWithEndings::from(text).enumerate() {
        let line_trim = line.trim_end_matches(['\n', '\r']);
        if i >= max_lines {
            out.push(vec![Span::plain(line_trim.replace('\t', "    "))]);
            continue;
        }
        let ranges = match h.highlight_line(line, ss) {
            Ok(r) => r,
            Err(_) => {
                out.push(vec![Span::plain(line_trim.replace('\t', "    "))]);
                continue;
            }
        };
        let mut spans = Vec::new();
        for (st, piece) in ranges {
            let piece = piece.trim_end_matches(['\n', '\r']);
            if piece.is_empty() {
                continue;
            }
            let (c, bg) = (st.foreground, st.background);
            spans.push(Span::new(
                piece.replace('\t', "    "),
                Style {
                    fg: Some(Rgb(c.r, c.g, c.b)),
                    bg: (bg.a > 0).then_some(Rgb(bg.r, bg.g, bg.b)),
                    bold: st.font_style.contains(FontStyle::BOLD),
                    italic: st.font_style.contains(FontStyle::ITALIC),
                    ..Default::default()
                },
            ));
        }
        out.push(spans);
    }
    if text.is_empty() {
        out.push(Vec::new());
    }
    out
}

/// Lay out a whole source file with a line number gutter.
pub fn layout_file(text: &str, name: &str, lang: Option<&str>, width: usize, theme: &Theme) -> Doc {
    let ss = syntaxes();
    let syntax = lang
        .and_then(find_syntax)
        .or_else(|| find_syntax(name))
        .or_else(|| {
            text.lines()
                .next()
                .and_then(|l| ss.find_syntax_by_first_line(l))
        });
    let lines = highlight(text, syntax, theme, 50_000);
    let gw = lines.len().to_string().len().max(3);
    let mut doc = Doc::default();
    let content_w = width.saturating_sub(gw + 3).max(10);
    for (i, line) in lines.iter().enumerate() {
        for (j, part) in hard_wrap(line, content_w).into_iter().enumerate() {
            let num = if j == 0 {
                format!("{:>gw$}", i + 1)
            } else {
                " ".repeat(gw)
            };
            let mut spans = vec![
                Span::new(num, Style::fg(theme.muted)),
                Span::new(" │ ", Style::fg(theme.border)),
            ];
            spans.extend(part);
            doc.text(spans);
        }
    }
    doc
}

pub fn syntax_name(name: &str, lang: Option<&str>) -> String {
    lang.and_then(find_syntax)
        .or_else(|| find_syntax(name))
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "Text".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Colour and background of `word` in highlighted `text`.
    fn style_of(text: &str, lang: &str, word: &str, dark: bool) -> (Option<Rgb>, Option<Rgb>) {
        let syntax = find_syntax(lang);
        assert!(syntax.is_some(), "no syntax for {lang}");
        let lines = highlight(text, syntax, &Theme::new(dark), 100);
        let span = lines.iter().flatten().find(|s| s.text.contains(word));
        let style = &span.expect("word is in the text").style;
        (style.fg, style.bg)
    }

    #[test]
    fn github_colors() {
        let fg = |text, lang, word| style_of(text, lang, word, true).0.unwrap();
        assert_eq!(fg("let x = 1; // c", "rust", "let"), Rgb::hex(KEYWORD.0));
        assert_eq!(fg("let x = 1; // c", "rust", "c"), Rgb::hex(COMMENT.0));
        assert_eq!(
            fg("[package]\nname = \"a\"", "toml", "package"),
            Rgb::hex(FUNCTION.0)
        );
        assert_eq!(fg("FROM alpine", "dockerfile", "FROM"), Rgb::hex(KEYWORD.0));
        assert_eq!(fg("{\"a\": null}", "json", "a"), Rgb::hex(TAG.0));
        // removed lines have their own background, other code none
        let (fg, bg) = style_of("-gone\n+new\n", "diff", "gone", false);
        assert_eq!(
            (fg, bg),
            (Some(Rgb::hex(0x82071e)), Some(Rgb::hex(0xffebe9)))
        );
        assert_eq!(style_of("let x = 1;", "rust", "let", false).1, None);
    }
}
