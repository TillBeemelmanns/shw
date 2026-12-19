//! GitHub-flavoured Markdown renderer: typography, tables, alerts, task lists,
//! footnotes, emoji shortcodes, syntax highlighted code, images (local, remote,
//! SVG, HTML `<img>`), diagrams (mermaid, GeoJSON, TopoJSON, STL) and
//! clickable links.

mod assets;
mod diagram;
mod html;

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use unicode_width::UnicodeWidthStr;

use crate::code;
use crate::doc::{hard_wrap, is_space, wrap, Doc, ImageLink, Row, QUOTE_BAR};
use crate::fetch;
use crate::raster::{compose_row, Picture, Raster, Run};
use crate::ui::{spans_width, Rgb, Span, Style, Theme};
use assets::{diagram_key, Assets, Job};
use html::Token;

/// Where relative links and images are resolved from.
#[derive(Clone, Debug)]
pub enum Base {
    Dir(PathBuf),
    Url(String),
}

/// Images higher than this many screens are shrunk, which bounds their memory.
const MAX_SCREENS: f64 = 10.0;

pub struct LayoutOpts<'a> {
    pub width: usize,
    pub cell: (f64, f64),
    pub theme: &'a Theme,
    pub text_sizing: bool,
    pub graphics: bool,
    pub offline: bool,
    /// Wait for downloads instead of showing the document without them first.
    pub wait: bool,
    /// Interactive SSH sessions only upload short strips as they scroll into view.
    pub remote_scroll: bool,
    /// Height of one screen in pixels. Diagrams, animations and pictures in
    /// table cells are shrunk to fit it; other images are cut into strips of it.
    pub max_img_h: f64,
    /// Text colour used for typeset (image) headings.
    pub fg: Rgb,
}

pub struct Markdown {
    src: String,
    base: Base,
    assets: Assets,
}

/// First word of a fenced code block's info string.
fn fence_lang(info: &str) -> &str {
    info.split([' ', ',', '{']).next().unwrap_or("")
}

impl Markdown {
    /// Replace the text (after the file was edited), keeping loaded pictures.
    pub fn set_source(&mut self, src: String) {
        self.src = src;
    }

    pub fn new(src: String, base: Base) -> Self {
        Markdown {
            src,
            base,
            assets: Assets::default(),
        }
    }

    /// True once pictures loaded in the background have arrived: lay out again.
    pub fn poll(&mut self) -> bool {
        self.assets.poll()
    }

    /// Number of pictures still loading in the background.
    pub fn loading(&self) -> usize {
        self.assets.loading()
    }

    pub fn layout(&mut self, o: &LayoutOpts) -> Doc {
        let (events, footnotes) = parse(&self.src);
        crate::app::trace("markdown parsed");
        self.assets.validate(format!(
            "{} {:?} {} {:?}",
            o.width, o.cell, o.theme.dark, o.fg
        ));
        // Highlight the code blocks on other threads while the pictures load:
        // compiling a grammar on first use takes tens of milliseconds.
        let assets = &mut self.assets;
        let code: Vec<(u64, &str, String)> = code_blocks(&events)
            .into_iter()
            .filter(|b| !assets.code.contains_key(&b.0))
            .collect();
        std::thread::scope(|s| {
            let highlight = |(key, lang, text): &(u64, &str, String)| {
                let lines = code::highlight(text, code::find_syntax(lang), o.theme, 5000);
                (*key, Arc::new(lines))
            };
            let chunks = code.chunks(code.len().div_ceil(8).max(1));
            let threads: Vec<_> = chunks
                .map(|c| s.spawn(move || c.iter().map(highlight).collect::<Vec<_>>()))
                .collect();
            if o.graphics {
                assets.load(jobs(&events, &self.base, o), o.wait);
            }
            for t in threads {
                assets.code.extend(t.join().unwrap_or_default());
            }
        });
        crate::app::trace("pictures loaded, code highlighted");
        let mut r = Renderer::new(o, &mut self.assets, &self.base, footnotes);
        for (ev, offset) in events {
            let block_start = matches!(ev, Event::Start(_));
            r.event(ev);
            if block_start {
                r.doc.anchor(offset);
            }
        }
        let doc = r.finish();
        crate::app::trace(format!(
            "markdown laid out ({} rows, {} images)",
            doc.rows.len(),
            doc.images.len()
        ));
        doc
    }
}

/// Parse into events with their source offsets. Footnote definitions move
/// to the end, as on GitHub; also returns each footnote's number.
fn parse(src: &str) -> (Vec<(Event<'_>, usize)>, HashMap<String, usize>) {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
        | Options::ENABLE_MATH
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut body = Vec::new();
    let mut notes: Vec<(String, Vec<(Event, usize)>)> = Vec::new();
    let mut numbers = HashMap::new();
    let mut in_note = false;
    for (ev, range) in Parser::new_ext(src, options).into_offset_iter() {
        match &ev {
            Event::Start(Tag::FootnoteDefinition(label)) => {
                in_note = true;
                notes.push((label.to_string(), Vec::new()));
            }
            Event::FootnoteReference(label) => {
                let n = numbers.len() + 1;
                numbers.entry(label.to_string()).or_insert(n);
            }
            _ => {}
        }
        let end = matches!(ev, Event::End(TagEnd::FootnoteDefinition));
        let out = match notes.last_mut() {
            Some(note) if in_note => &mut note.1,
            _ => &mut body,
        };
        // An HTML block arrives one line per event: join them, so that
        // comments, `<pre>` and tags spanning lines are seen whole.
        match (out.last_mut(), &ev) {
            (Some((Event::Html(prev), _)), Event::Html(h)) => {
                *prev = format!("{prev}{h}").into();
            }
            _ => out.push((ev, range.start)),
        }
        in_note &= !end;
    }
    if !notes.is_empty() {
        for (label, _) in &notes {
            let n = numbers.len() + 1;
            numbers.entry(label.clone()).or_insert(n);
        }
        notes.sort_by_key(|(label, _)| numbers[label]);
        body.push((Event::Rule, src.len()));
        body.extend(notes.into_iter().flat_map(|n| n.1));
    }
    (body, numbers)
}

// ---------------------------------------------------------------------------
// Links and image sources

fn resolve(base: &Base, src: &str) -> Option<String> {
    let src = src.trim();
    if src.is_empty()
        || src.starts_with('#')
        || src.starts_with("data:")
        || src.starts_with("mailto:")
    {
        return None;
    }
    if fetch::is_url(src) {
        return Some(src.to_string());
    }
    if let Some(p) = src.strip_prefix("file://") {
        return Some(p.to_string());
    }
    let clean = src.split(['?', '#']).next().unwrap_or(src);
    match base {
        Base::Dir(d) => {
            let rel = clean.trim_start_matches('/');
            let p = if Path::new(clean).is_absolute() && Path::new(clean).exists() {
                PathBuf::from(clean)
            } else {
                d.join(rel)
            };
            Some(p.to_string_lossy().into_owned())
        }
        Base::Url(u) => {
            let dir = &u[..u.rfind('/').map(|i| i + 1).unwrap_or(u.len())];
            if let Some(stripped) = clean.strip_prefix('/') {
                // scheme://host/
                let host_end = u
                    .find("://")
                    .map(|i| i + 3)
                    .and_then(|s| u[s..].find('/').map(|j| s + j))
                    .unwrap_or(u.len());
                Some(format!("{}/{}", &u[..host_end], stripped))
            } else {
                Some(format!("{dir}{}", clean.trim_start_matches("./")))
            }
        }
    }
}

/// Local files a link may point at: ones the OS opens in a viewer or editor.
/// Anything else (scripts, `.command`, apps, …) could execute when clicked.
const SAFE_LINK_EXT: &[&str] = &[
    "md", "markdown", "mdown", "mkd", "txt", "rst", "adoc", "png", "jpg", "jpeg", "gif", "webp",
    "svg", "bmp", "pdf",
];

/// Target for a clickable link, or None if it should not be clickable.
/// `#name` leads to a place in the document, anything else is an OSC 8 link.
/// Only http(s) and mailto URLs and harmless local file types are allowed;
/// other schemes (`javascript:`, custom app schemes, `file:` to scripts) are dropped.
fn link_target(base: &Base, url: &str) -> Option<Arc<str>> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) {
        return None;
    }
    if url.starts_with('#') {
        return (url.len() > 1).then(|| url.into());
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
    {
        return Some(url.into());
    }
    let has_scheme = url.split_once(':').is_some_and(|(s, _)| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    if has_scheme && !lower.starts_with("file:") {
        return None;
    }
    let r = resolve(base, url)?;
    if fetch::is_url(&r) {
        return Some(r.into());
    }
    let ext = Path::new(&r)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !SAFE_LINK_EXT.contains(&ext.as_str()) {
        return None;
    }
    let abs = std::fs::canonicalize(&r)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(r);
    Some(format!("file://{abs}").into())
}

fn code_key(lang: &str, text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (lang, text).hash(&mut h);
    h.finish()
}

/// The code blocks to highlight: (cache key, language, text).
fn code_blocks<'a>(events: &'a [(Event, usize)]) -> Vec<(u64, &'a str, String)> {
    let mut out = Vec::new();
    let mut block: Option<(&str, String)> = None;
    for (ev, _) in events {
        match ev {
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => fence_lang(info),
                    CodeBlockKind::Indented => "",
                };
                block = (!diagram::is_diagram(lang)).then_some((lang, String::new()));
            }
            Event::Text(t) => {
                if let Some((_, text)) = &mut block {
                    text.push_str(t);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, mut text)) = block.take() {
                    text.truncate(text.strip_suffix('\n').unwrap_or(&text).len());
                    out.push((code_key(lang, &text), lang, text));
                }
            }
            _ => {}
        }
    }
    out
}

/// Every picture the document refers to: images and diagram code blocks.
fn jobs(events: &[(Event, usize)], base: &Base, o: &LayoutOpts) -> Vec<Job> {
    let mut jobs = Vec::new();
    let image = |src: &str| {
        resolve(base, src)
            .filter(|k| !(o.offline && fetch::is_url(k)))
            .map(Job::Image)
    };
    let mut diagram: Option<(&str, String)> = None;
    // inside <picture>: the <source> chosen for the theme
    let mut picture: Option<Option<String>> = None;
    for (ev, _) in events {
        match ev {
            Event::Start(Tag::Image { dest_url, .. }) => jobs.extend(image(dest_url)),
            // as in the renderer: an unclosed <picture> ends with its HTML
            Event::End(TagEnd::HtmlBlock | TagEnd::Paragraph) => picture = None,
            Event::Html(h) | Event::InlineHtml(h) => {
                for t in html::tokenize(h) {
                    match t {
                        Token::Open {
                            name,
                            attrs,
                            self_closing,
                        } => match name.as_str() {
                            "picture" if !self_closing => picture = Some(None),
                            "source" => {
                                if let Some(chosen @ None) = &mut picture {
                                    *chosen = picture_source(&attrs, o.theme.dark);
                                }
                            }
                            "img" => {
                                let src = match &picture {
                                    Some(Some(src)) => Some(src.as_str()),
                                    _ => Token::attr(&attrs, "src"),
                                };
                                jobs.extend(src.and_then(image));
                            }
                            _ => {}
                        },
                        Token::Close(name) if name == "picture" => picture = None,
                        _ => {}
                    }
                }
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info)))
                if diagram::is_diagram(fence_lang(info)) =>
            {
                diagram = Some((fence_lang(info), String::new()));
            }
            Event::Text(t) => {
                if let Some((_, src)) = &mut diagram {
                    src.push_str(t);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, src)) = diagram.take() {
                    jobs.push(Job::Diagram {
                        lang: lang.to_string(),
                        src,
                        dark: o.theme.dark,
                    });
                }
            }
            _ => {}
        }
    }
    jobs
}

// ---------------------------------------------------------------------------
// Layout

#[derive(Clone, Copy, Debug)]
enum Dim {
    Px(f64),
    Pct(f64),
}

fn parse_dim(s: Option<&str>) -> Option<Dim> {
    let s = s?.trim();
    if let Some(p) = s.strip_suffix('%') {
        return p.trim().parse().ok().map(Dim::Pct);
    }
    s.trim_end_matches("px")
        .trim()
        .parse()
        .ok()
        .filter(|v: &f64| *v > 0.0)
        .map(Dim::Px)
}

#[derive(Clone, Debug)]
struct ImgRef {
    key: Option<String>,
    alt: String,
    width: Option<Dim>,
    height: Option<Dim>,
    link: Option<Arc<str>>,
}

enum Inline {
    Text(Span),
    Img(ImgRef),
}

enum Block {
    Quote {
        color: Rgb,
    },
    List {
        next: Option<u64>,
        depth: usize,
        /// Its items are paragraphs, set apart by blank lines.
        loose: bool,
    },
    Item {
        marker: Option<Span>,
        indent: usize,
    },
}

/// Indent of list items: 2 em, as on GitHub.
const ITEM_INDENT: usize = 4;
/// Markers of task list items (the box is drawn as a picture if possible).
const TASK_OPEN: &str = "  ☐ ";
const TASK_DONE: &str = "  ☑ ";

/// What sets one kind of alert apart.
struct Alert {
    color: Rgb,
    bar: Rgb,
    title: &'static str,
    /// Title icon where pictures cannot be shown.
    symbol: &'static str,
    /// Title icon (Octicons, MIT license).
    icon: &'static str,
}

fn alert(kind: BlockQuoteKind, t: &Theme) -> Alert {
    let (i, color, title, symbol, icon) = match kind {
        BlockQuoteKind::Note => (0, t.note, "Note", "ⓘ ", OCTICON_INFO),
        BlockQuoteKind::Tip => (1, t.tip, "Tip", "💡", OCTICON_LIGHT_BULB),
        BlockQuoteKind::Important => (2, t.important, "Important", "📢", OCTICON_REPORT),
        BlockQuoteKind::Warning => (3, t.warning, "Warning", "⚠ ", OCTICON_ALERT),
        BlockQuoteKind::Caution => (4, t.caution, "Caution", "⛔", OCTICON_STOP),
    };
    Alert {
        color,
        bar: t.alert_bars[i],
        title,
        symbol,
        icon,
    }
}

const OCTICON_INFO: &str = "M0 8a8 8 0 1 1 16 0A8 8 0 0 1 0 8Zm8-6.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13ZM6.5 7.75A.75.75 0 0 1 7.25 7h1a.75.75 0 0 1 .75.75v2.75h.25a.75.75 0 0 1 0 1.5h-2a.75.75 0 0 1 0-1.5h.25v-2h-.25a.75.75 0 0 1-.75-.75ZM8 6a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z";
const OCTICON_LIGHT_BULB: &str = "M8 1.5c-2.363 0-4 1.69-4 3.75 0 .984.424 1.625.984 2.304l.214.253c.223.264.47.556.673.848.284.411.537.896.621 1.49a.75.75 0 0 1-1.484.211c-.04-.282-.163-.547-.37-.847a8.456 8.456 0 0 0-.542-.68c-.084-.1-.173-.205-.268-.32C3.201 7.75 2.5 6.766 2.5 5.25 2.5 2.31 4.863 0 8 0s5.5 2.31 5.5 5.25c0 1.516-.701 2.5-1.328 3.259-.095.115-.184.22-.268.319-.207.245-.383.453-.541.681-.208.3-.33.565-.37.847a.751.751 0 0 1-1.485-.212c.084-.593.337-1.078.621-1.489.203-.292.45-.584.673-.848.075-.088.147-.173.213-.253.561-.679.985-1.32.985-2.304 0-2.06-1.637-3.75-4-3.75ZM5.75 12h4.5a.75.75 0 0 1 0 1.5h-4.5a.75.75 0 0 1 0-1.5ZM6 15.25a.75.75 0 0 1 .75-.75h2.5a.75.75 0 0 1 0 1.5h-2.5a.75.75 0 0 1-.75-.75Z";
const OCTICON_REPORT: &str = "M0 1.75C0 .784.784 0 1.75 0h12.5C15.216 0 16 .784 16 1.75v9.5A1.75 1.75 0 0 1 14.25 13H8.06l-2.573 2.573A1.458 1.458 0 0 1 3 14.543V13H1.75A1.75 1.75 0 0 1 0 11.25Zm1.75-.25a.25.25 0 0 0-.25.25v9.5c0 .138.112.25.25.25h2a.75.75 0 0 1 .75.75v2.19l2.72-2.72a.749.749 0 0 1 .53-.22h6.5a.25.25 0 0 0 .25-.25v-9.5a.25.25 0 0 0-.25-.25Zm7 2.25v2.5a.75.75 0 0 1-1.5 0v-2.5a.75.75 0 0 1 1.5 0ZM9 9a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z";
const OCTICON_ALERT: &str = "M6.457 1.047c.659-1.234 2.427-1.234 3.086 0l6.082 11.378A1.75 1.75 0 0 1 14.082 15H1.918a1.75 1.75 0 0 1-1.543-2.575Zm1.763.707a.25.25 0 0 0-.44 0L1.698 13.132a.25.25 0 0 0 .22.368h12.164a.25.25 0 0 0 .22-.368Zm.53 3.996v2.5a.75.75 0 0 1-1.5 0v-2.5a.75.75 0 0 1 1.5 0ZM9 11a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z";
const OCTICON_STOP: &str = "M4.47.22A.749.749 0 0 1 5 0h6c.199 0 .389.079.53.22l4.25 4.25c.141.14.22.331.22.53v6a.749.749 0 0 1-.22.53l-4.25 4.25A.749.749 0 0 1 11 16H5a.749.749 0 0 1-.53-.22L.22 11.53A.749.749 0 0 1 0 11V5c0-.199.079-.389.22-.53Zm.84 1.28L1.5 5.31v5.38l3.81 3.81h5.38l3.81-3.81V5.31L10.69 1.5ZM8 4a.75.75 0 0 1 .75.75v3.5a.75.75 0 0 1-1.5 0v-3.5A.75.75 0 0 1 8 4Zm0 8a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z";

/// A table cell: text, and pictures shown in a row above or below it.
#[derive(Default)]
struct Cell {
    text: Vec<Span>,
    images: Vec<(String, Arc<Picture>, ImgRef)>,
    images_first: bool,
}

/// A laid-out cell: wrapped text lines, the picture with its size in cells
/// (columns, rows), and whether the picture comes first.
type CellLayout = (Vec<Vec<Span>>, Option<Arc<Raster>>, usize, usize, bool);

struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Cell>>,
    cur: Vec<Cell>,
    header_rows: usize,
}

struct Renderer<'a> {
    o: &'a LayoutOpts<'a>,
    t: &'a Theme,
    assets: &'a mut Assets,
    base: &'a Base,
    /// Footnote label -> number.
    footnotes: HashMap<String, usize>,
    doc: Doc,
    blocks: Vec<Block>,
    inline: Vec<Inline>,
    styles: Vec<Style>,
    html_styles: Vec<String>,
    links: Vec<Option<Arc<str>>>,
    heading: Option<u8>,
    /// Source text of the open heading, which names its link target.
    heading_text: String,
    code: Option<(String, String)>,
    table: Option<Table>,
    image: Option<ImgRef>,
    in_code_span: bool,
    center: Vec<bool>,
    /// Task list checkboxes and alert icons to draw: (row, column, icon).
    icons: Vec<(usize, u32, Icon)>,
    /// Open HTML `<dd>` elements (each one is an indented block).
    html_dd: usize,
    /// Open HTML `<ul>`/`<ol>` elements: the block depth each started at.
    html_lists: Vec<usize>,
    /// Inside an HTML `<pre>`: text goes verbatim into `code`.
    html_pre: bool,
    /// The HTML `<table>` being collected (into `table`).
    html_table: Option<HtmlTable>,
    /// Open `<sup>` (true) / `<sub>` (false) with where their text starts
    /// in `inline`.
    scripts: Vec<(bool, usize)>,
    /// Open HTML `<blockquote>` elements: the block depth each started at.
    html_quotes: Vec<usize>,
    /// A `<video>`/`<audio>` without `src`, waiting for its `<source>`.
    media: Option<String>,
    /// Inside `<picture>`: the `<source>` chosen for the theme, if any.
    picture: Option<Option<String>>,
}

/// A picture two cells wide in a line of text.
#[derive(Clone, Copy)]
enum Icon {
    Checkbox { checked: bool },
    Octicon { path: &'static str, color: Rgb },
}

struct HtmlTable {
    /// In a cell: the `html_styles` depth at its start.
    cell: Option<usize>,
    row_open: bool,
    /// Every cell of the current row so far is a `<th>`.
    row_th: bool,
    /// Tables nested inside this one, flattened into its cells.
    nested: usize,
    /// Markdown containers (lists, quotes, tables) open inside a cell,
    /// flattened into it.
    md_open: usize,
}

/// Where an HTML tag inside a table is.
enum CellCtx {
    /// In a table nested in an HTML table cell.
    Nested,
    /// In an HTML table: inside a cell or between cells.
    Html { in_cell: bool },
    /// In a cell of a Markdown table.
    Pipe,
}

impl<'a> Renderer<'a> {
    fn new(
        o: &'a LayoutOpts<'a>,
        assets: &'a mut Assets,
        base: &'a Base,
        footnotes: HashMap<String, usize>,
    ) -> Self {
        Renderer {
            o,
            t: o.theme,
            assets,
            base,
            footnotes,
            doc: Doc::default(),
            blocks: Vec::new(),
            inline: Vec::new(),
            styles: vec![Style::default()],
            html_styles: Vec::new(),
            links: Vec::new(),
            heading: None,
            heading_text: String::new(),
            code: None,
            table: None,
            image: None,
            in_code_span: false,
            center: Vec::new(),
            icons: Vec::new(),
            html_dd: 0,
            html_lists: Vec::new(),
            html_pre: false,
            html_table: None,
            scripts: Vec::new(),
            html_quotes: Vec::new(),
            media: None,
            picture: None,
        }
    }

    fn style(&self) -> Style {
        self.styles.last().cloned().unwrap_or_default()
    }

    fn push_style(&mut self, f: impl FnOnce(&mut Style)) {
        let mut s = self.style();
        f(&mut s);
        self.styles.push(s);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn centered(&self) -> bool {
        self.center.last().copied().unwrap_or(false)
    }

    fn dpr(&self) -> f64 {
        (self.o.cell.1 / 18.0).round().clamp(1.0, 4.0)
    }

    /// Prefix spans for the current block nesting. With `consume`, the
    /// innermost pending list marker is emitted (once).
    fn prefix(&mut self, consume: bool) -> Vec<Span> {
        let mut out = Vec::new();
        for b in self.blocks.iter_mut() {
            match b {
                Block::Quote { color } => {
                    out.push(Span::new(format!("{QUOTE_BAR} "), Style::fg(*color)))
                }
                Block::Item { marker, indent } => {
                    if consume {
                        if let Some(mut m) = marker.take() {
                            let pad = indent.saturating_sub(m.width());
                            if self.o.graphics && (m.text == TASK_OPEN || m.text == TASK_DONE) {
                                let checked = m.text == TASK_DONE;
                                let col = spans_width(&out) as u32 + 1;
                                let icon = Icon::Checkbox { checked };
                                self.icons.push((self.doc.rows.len(), col, icon));
                                m.text = " ".repeat(ITEM_INDENT);
                            }
                            out.push(m);
                            if pad > 0 {
                                out.push(Span::plain(" ".repeat(pad)));
                            }
                            continue;
                        }
                    }
                    out.push(Span::plain(" ".repeat(*indent)));
                }
                Block::List { .. } => {}
            }
        }
        out
    }

    fn prefix_width(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| match b {
                Block::Quote { .. } => 2,
                Block::Item { indent, .. } => *indent,
                Block::List { .. } => 0,
            })
            .sum()
    }

    fn content_width(&self) -> usize {
        self.o.width.saturating_sub(self.prefix_width()).max(8)
    }

    fn at_item_start(&self) -> bool {
        matches!(
            self.blocks.last(),
            Some(Block::Item {
                marker: Some(_),
                ..
            })
        )
    }

    fn block_gap(&mut self) {
        if self.table.is_some() {
            return;
        }
        if self.at_item_start() || self.doc.rows.is_empty() || self.doc.last_is_blank() {
            return;
        }
        let p = self.prefix(false);
        self.doc.blank(p);
    }

    /// The gap before a paragraph, which makes the list it starts an item of
    /// a loose one: its items are set apart like paragraphs.
    fn paragraph_gap(&mut self) {
        if self.table.is_none() && self.at_item_start() {
            let list = self.blocks.iter_mut().rev().nth(1);
            if let Some(Block::List { loose, .. }) = list {
                // not before the first item: the list itself has a gap
                if std::mem::replace(loose, true) && !self.doc.last_is_blank() {
                    let p = self.prefix(false);
                    self.doc.blank(p);
                }
            }
        }
        self.block_gap();
    }

    /// Inline code: padded with no-break spaces, which keep its background
    /// when the text around it wraps.
    fn push_code(&mut self, code: &str) {
        self.in_code_span = true;
        self.push_text(&format!("\u{a0}{code}\u{a0}"));
        self.in_code_span = false;
    }

    fn push_text(&mut self, text: &str) {
        if let Some(img) = &mut self.image {
            img.alt.push_str(text);
            return;
        }
        if let Some((_, buf)) = &mut self.code {
            buf.push_str(text);
            return;
        }
        if self.heading.is_some() {
            self.heading_text.push_str(text);
        }
        let st = self.style();
        if self.in_code_span {
            self.inline.push(Inline::Text(Span::new(text, st)));
            return;
        }
        // bare URLs become links, like GitHub's autolinks
        let linkify = self.links.is_empty();
        for (part, url) in autolinks(text, linkify) {
            let mut st = st.clone();
            if let Some(target) = url.and_then(|u| link_target(self.base, &u)) {
                st.fg = Some(self.t.link);
                st.underline = true;
                st.link = Some(target);
            }
            self.inline.push(Inline::Text(Span::new(emojify(part), st)));
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.push_text(&t),
            Event::Code(c) => {
                let bg = self.t.inline_code_bg;
                self.push_style(|s| {
                    s.bg = Some(bg);
                });
                self.push_code(&c);
                self.pop_style();
            }
            Event::InlineMath(m) => {
                self.push_style(|s| s.italic = true);
                self.in_code_span = true;
                self.push_text(&m);
                self.in_code_span = false;
                self.pop_style();
            }
            Event::DisplayMath(m) => {
                self.flush_inline();
                self.block_gap();
                self.center.push(true);
                self.push_style(|s| s.italic = true);
                self.in_code_span = true;
                self.push_text(&m);
                self.in_code_span = false;
                self.pop_style();
                self.flush_inline();
                self.center.pop();
            }
            Event::Html(h) | Event::InlineHtml(h) => self.html(&h),
            Event::FootnoteReference(label) => {
                let link = self.t.link;
                let n = self.footnotes.get(&*label).copied().unwrap_or(0);
                self.push_style(|s| {
                    s.fg = Some(link);
                    s.link = Some(format!("#fn-{n}").into());
                });
                self.in_code_span = true; // literal text
                self.push_text(&superscript(n));
                self.in_code_span = false;
                self.pop_style();
            }
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.push_text("\n"),
            Event::Rule => {
                self.flush_inline();
                self.block_gap();
                let mut p = self.prefix(true);
                p.push(Span::new(
                    "━".repeat(self.content_width()),
                    Style::fg(self.t.border),
                ));
                self.doc.text(p);
            }
            Event::TaskListMarker(done) => {
                let txt = if done { TASK_DONE } else { TASK_OPEN };
                if let Some(Block::Item { marker, .. }) = self.blocks.last_mut() {
                    *marker = Some(Span::new(
                        txt,
                        Style {
                            fg: Some(self.t.muted),
                            bold: true,
                            ..Default::default()
                        },
                    ));
                }
            }
        }
    }

    fn start(&mut self, tag: Tag) {
        if let Some(t) = &mut self.html_table {
            if t.cell.is_some() || t.nested > 0 {
                // Markdown blocks inside an HTML table cell: lines of the cell
                let lead = match tag {
                    Tag::Paragraph => return self.html_cell_break(""),
                    Tag::Heading { .. } => return self.start_cell_heading(tag),
                    Tag::Item => "• ",
                    Tag::TableCell => " ",
                    Tag::List(_)
                    | Tag::BlockQuote(_)
                    | Tag::Table(_)
                    | Tag::TableHead
                    | Tag::TableRow => "",
                    _ => return self.start_block(tag),
                };
                t.md_open += 1;
                if lead == " " {
                    return self.push_text(lead);
                }
                return self.html_cell_break(lead);
            }
            if is_block(&tag) {
                // Markdown after an unclosed <table>: the table ends here
                self.html_table_end();
            }
        }
        self.start_block(tag)
    }

    fn start_cell_heading(&mut self, tag: Tag) {
        self.html_cell_break("");
        self.start_block(tag)
    }

    fn start_block(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {
                self.flush_inline();
                self.paragraph_gap();
            }
            Tag::Heading { level, .. } => {
                self.flush_inline();
                self.block_gap();
                self.begin_heading(heading_num(level));
            }
            Tag::BlockQuote(kind) => {
                self.flush_inline();
                self.block_gap();
                let Some(kind) = kind else {
                    let (color, muted) = (self.t.border, self.t.muted);
                    self.blocks.push(Block::Quote { color });
                    self.push_style(|s| s.fg = Some(muted));
                    return;
                };
                let a = alert(kind, self.t);
                self.blocks.push(Block::Quote { color: a.bar });
                self.push_style(|_| {});
                let mut p = self.prefix(true);
                let mut symbol = a.symbol;
                if self.o.graphics {
                    let (path, color) = (a.icon, a.color);
                    let icon = Icon::Octicon { path, color };
                    let col = spans_width(&p) as u32;
                    self.icons.push((self.doc.rows.len(), col, icon));
                    symbol = "  ";
                }
                p.push(Span::new(
                    format!("{symbol} {}", a.title),
                    Style {
                        fg: Some(a.color),
                        bold: true,
                        ..Default::default()
                    },
                ));
                self.doc.text(p);
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                self.block_gap();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => fence_lang(&info).to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::HtmlBlock => {}
            Tag::List(start) => {
                self.flush_inline();
                let outer = self.blocks.iter().rev().find_map(|b| match b {
                    Block::List { loose, .. } => Some(*loose),
                    _ => None,
                });
                // a list in an item of a tight list follows without a gap
                let in_item = matches!(self.blocks.last(), Some(Block::Item { .. }));
                if !in_item || outer != Some(false) {
                    self.block_gap();
                }
                let depth = self
                    .blocks
                    .iter()
                    .filter(|b| matches!(b, Block::List { .. }))
                    .count();
                self.blocks.push(Block::List {
                    next: start,
                    depth,
                    loose: false,
                });
            }
            Tag::Item => {
                self.flush_inline();
                let (marker, indent) = match self.blocks.last_mut() {
                    Some(Block::List {
                        next: Some(n),
                        depth,
                        ..
                    }) => {
                        let m = format!("{:>3} ", format!("{}.", ordinal(*n, *depth)));
                        *n += 1;
                        let w = m.width();
                        (Span::plain(m), w)
                    }
                    Some(Block::List { depth, .. }) => {
                        let bullet = ["•", "◦", "▪"][(*depth).min(2)];
                        (Span::plain(format!("  {bullet} ")), ITEM_INDENT)
                    }
                    _ => (Span::plain("  • "), ITEM_INDENT),
                };
                self.blocks.push(Block::Item {
                    marker: Some(marker),
                    indent,
                });
            }
            Tag::FootnoteDefinition(label) => {
                self.flush_inline();
                self.block_gap();
                let n = self.footnotes.get(&*label).copied().unwrap_or(0);
                self.doc
                    .targets
                    .insert(format!("fn-{n}"), self.doc.rows.len());
                let m = format!("{:>3} ", format!("{n}."));
                let w = m.width();
                self.blocks.push(Block::Item {
                    marker: Some(Span::new(m, Style::fg(self.t.muted))),
                    indent: w,
                });
                let muted = self.t.muted;
                self.push_style(|s| s.fg = Some(muted));
            }
            Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {
                self.flush_inline();
            }
            Tag::Table(aligns) => {
                self.flush_inline();
                self.block_gap();
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                    cur: Vec::new(),
                    header_rows: 0,
                });
            }
            Tag::TableHead => self.push_style(|s| s.bold = true),
            Tag::TableRow | Tag::TableCell => {}
            Tag::Emphasis => self.push_style(|s| s.italic = true),
            Tag::Strong => self.push_style(|s| s.bold = true),
            Tag::Strikethrough => self.push_style(|s| s.strike = true),
            Tag::Superscript | Tag::Subscript => self.push_style(|_| {}),
            Tag::Link { dest_url, .. } => {
                let target = link_target(self.base, &dest_url);
                let link = self.t.link;
                let t2 = target.clone();
                self.push_style(|s| {
                    s.fg = Some(link);
                    s.underline = true;
                    s.link = t2;
                });
                self.links.push(target);
            }
            Tag::Image { dest_url, .. } => {
                self.image = Some(ImgRef {
                    key: resolve(self.base, &dest_url),
                    alt: String::new(),
                    width: None,
                    height: None,
                    link: self.links.last().cloned().flatten(),
                });
            }
            Tag::MetadataBlock(_) => {
                self.flush_inline();
                self.code = Some(("yaml".into(), String::new()));
            }
        }
    }

    fn end(&mut self, tag: TagEnd) {
        let container = matches!(
            tag,
            TagEnd::List(_)
                | TagEnd::Item
                | TagEnd::BlockQuote(_)
                | TagEnd::Table
                | TagEnd::TableHead
                | TagEnd::TableRow
                | TagEnd::TableCell
                | TagEnd::FootnoteDefinition
        );
        if let Some(t) = self.html_table.as_mut().filter(|_| container) {
            if t.md_open > 0 {
                // flattened into the cell when it started
                t.md_open -= 1;
                return;
            }
            // a container from outside ends: so does the unclosed <table>
            self.html_table_end();
        }
        match tag {
            TagEnd::Paragraph => {
                self.close_pre();
                self.picture = None;
                self.flush_inline();
            }
            TagEnd::Heading(_) => self.end_heading(),
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.pop_style();
                self.blocks.pop();
            }
            TagEnd::CodeBlock | TagEnd::MetadataBlock(_) => {
                if let Some((lang, text)) = self.code.take() {
                    if self.table.is_some() {
                        self.code_in_cell(&text);
                    } else {
                        self.code_block(&lang, &text);
                    }
                }
            }
            TagEnd::HtmlBlock => {
                self.close_pre();
                self.picture = None;
                self.flush_inline();
            }
            TagEnd::List(_) => {
                self.flush_inline();
                self.blocks.pop();
            }
            TagEnd::Item => {
                self.flush_inline();
                if self.at_item_start() {
                    let p = self.prefix(true);
                    self.doc.text(p);
                }
                self.blocks.pop();
            }
            TagEnd::FootnoteDefinition => {
                self.flush_inline();
                self.pop_style();
                self.blocks.pop();
            }
            TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => self.flush_inline(),
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.render_table(t);
                }
            }
            TagEnd::TableHead => {
                self.pop_style();
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.cur);
                    t.rows.push(row);
                    t.header_rows = t.rows.len();
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.cur);
                    t.rows.push(row);
                }
            }
            TagEnd::TableCell => self.finish_cell(false),
            TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Superscript
            | TagEnd::Subscript => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                self.links.pop();
            }
            TagEnd::Image => {
                if let Some(img) = self.image.take() {
                    self.inline.push(Inline::Img(img));
                }
            }
        }
    }

    /// End the current table cell: its text and pictures join the row.
    fn finish_cell(&mut self, trim: bool) {
        let mut cell = Cell::default();
        for item in std::mem::take(&mut self.inline) {
            match item {
                Inline::Text(s) => cell.text.push(s),
                Inline::Img(r) => {
                    let key = r.key.clone().filter(|_| self.o.graphics);
                    match key.and_then(|k| Some((self.assets.get(&k)?, k))) {
                        Some((pic, key)) => {
                            cell.images_first |= cell.text.iter().all(|s| s.text.trim().is_empty());
                            cell.images.push((key, pic, r));
                        }
                        // not loaded (yet): the alt text stands in
                        None => cell.text.push(self.alt_span(&r)),
                    }
                }
            }
        }
        // HTML cells carry the whitespace around their tags
        if trim {
            while cell
                .text
                .last()
                .is_some_and(|s| s.text.chars().all(is_space))
            {
                cell.text.pop();
            }
            while cell
                .text
                .first()
                .is_some_and(|s| s.text.chars().all(is_space))
            {
                cell.text.remove(0);
            }
            if let Some(l) = cell.text.last_mut() {
                l.text = l.text.trim_end_matches(is_space).to_string();
            }
        }
        if let Some(t) = &mut self.table {
            t.cur.push(cell);
        }
    }

    // -- HTML tables ---------------------------------------------------------

    fn html_cell_open(&mut self, th: bool) {
        self.html_cell_close();
        let Some(t) = &mut self.html_table else {
            return;
        };
        t.row_open = true;
        t.cell = Some(self.html_styles.len());
        t.row_th &= th;
        // whatever came before the first cell is not part of it
        self.inline.clear();
        if th {
            self.html_style("th", |s| s.bold = true);
        }
    }

    fn html_cell_close(&mut self) {
        let Some(depth) = self.html_table.as_mut().and_then(|t| t.cell.take()) else {
            return;
        };
        // close what the cell left open (e.g. a missing </b>)
        while self.html_styles.len() > depth {
            let name = self.html_styles.last().cloned().unwrap_or_default();
            self.close_html_style(&name);
        }
        self.finish_cell(true);
    }

    fn html_row_close(&mut self) {
        self.html_cell_close();
        let Some(ht) = &mut self.html_table else {
            return;
        };
        if !std::mem::take(&mut ht.row_open) {
            return;
        }
        let all_th = std::mem::replace(&mut ht.row_th, true);
        if let Some(t) = &mut self.table {
            let row = std::mem::take(&mut t.cur);
            // header rows: rows of <th> at the top
            if all_th && t.header_rows == t.rows.len() {
                t.header_rows += 1;
            }
            t.rows.push(row);
        }
    }

    /// Where a tag is relative to a table being collected, if one is.
    fn cell_ctx(&self) -> Option<CellCtx> {
        match &self.html_table {
            Some(t) if t.nested > 0 => Some(CellCtx::Nested),
            Some(t) => Some(CellCtx::Html {
                in_cell: t.cell.is_some(),
            }),
            None if self.table.is_some() => Some(CellCtx::Pipe),
            None => None,
        }
    }

    /// A tag inside a table (HTML or Markdown); true if it is handled here.
    /// Cells hold inline content only: block tags in them become line breaks.
    fn html_table_open(&mut self, name: &str) -> bool {
        let Some(ctx) = self.cell_ctx() else {
            return false;
        };
        let in_cell = match ctx {
            CellCtx::Html { in_cell } => match name {
                "table" if in_cell => {
                    if let Some(t) = &mut self.html_table {
                        t.nested += 1;
                    }
                    self.html_cell_break("");
                    return true;
                }
                "tr" | "thead" | "tbody" | "tfoot" => {
                    self.html_row_close();
                    return true;
                }
                "td" | "th" => {
                    self.html_cell_open(name == "th");
                    return true;
                }
                _ => in_cell,
            },
            // a table inside a cell: its rows and cells flatten into the cell
            CellCtx::Nested | CellCtx::Pipe => {
                match name {
                    "table" => {
                        if let Some(t) = &mut self.html_table {
                            t.nested += 1;
                        }
                        self.html_cell_break("");
                    }
                    "tr" => self.html_cell_break(""),
                    "td" | "th" => self.push_text(" "),
                    _ => return self.cell_block_open(name),
                }
                return true;
            }
        };
        // anything between cells (<caption>, whitespace) is dropped
        !in_cell || self.cell_block_open(name)
    }

    /// Block tags in a cell; true if handled.
    fn cell_block_open(&mut self, name: &str) -> bool {
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.html_cell_break("");
                self.html_style(name, |s| s.bold = true);
            }
            "p" | "div" | "center" | "section" | "ul" | "ol" | "dl" | "dt" | "dd" | "pre"
            | "blockquote" | "details" | "summary" | "hr" | "figure" | "video" | "audio"
            | "iframe" => self.html_cell_break(""),
            "li" => self.html_cell_break("• "),
            _ => return false,
        }
        true
    }

    fn html_table_close(&mut self, name: &str) -> bool {
        let Some(ctx) = self.cell_ctx() else {
            return false;
        };
        let in_cell = match ctx {
            CellCtx::Html { in_cell } => match name {
                "table" => {
                    self.html_table_end();
                    return true;
                }
                "tr" | "thead" | "tbody" | "tfoot" => {
                    self.html_row_close();
                    return true;
                }
                "td" | "th" => {
                    self.html_cell_close();
                    return true;
                }
                _ => in_cell,
            },
            CellCtx::Nested | CellCtx::Pipe => match name {
                "table" => {
                    if let Some(t) = &mut self.html_table {
                        t.nested -= 1;
                    }
                    return true;
                }
                "tr" | "td" | "th" => return true,
                _ => true,
            },
        };
        !in_cell || self.cell_block_close(name)
    }

    fn cell_block_close(&mut self, name: &str) -> bool {
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => self.close_html_style(name),
            "p" | "div" | "center" | "section" | "ul" | "ol" | "dl" | "dt" | "dd" | "pre"
            | "blockquote" | "details" | "summary" | "li" | "figure" | "video" | "audio"
            | "iframe" => {}
            _ => return false,
        }
        true
    }

    /// A code block inside a table cell: its lines, as code, in the cell.
    fn code_in_cell(&mut self, text: &str) {
        self.html_cell_break("");
        let bg = self.t.inline_code_bg;
        self.push_style(|s| s.bg = Some(bg));
        self.in_code_span = true;
        for (i, line) in text.trim_end_matches('\n').split('\n').enumerate() {
            if i > 0 {
                self.push_text("\n");
            }
            self.push_text(line);
        }
        self.in_code_span = false;
        self.pop_style();
    }

    /// Start a new line in the cell (if it has text) and add `lead`.
    fn html_cell_break(&mut self, lead: &str) {
        // after text, and not right after a line break
        let last = self.inline.iter().rev().find_map(|i| match i {
            Inline::Text(s) if s.text.trim_matches(' ').is_empty() => None,
            Inline::Text(s) => Some(!s.text.ends_with('\n')),
            Inline::Img(_) => Some(true),
        });
        if last == Some(true) {
            self.push_text("\n");
        }
        if !lead.is_empty() {
            self.push_text(lead);
        }
    }

    fn html_table_end(&mut self) {
        self.html_row_close();
        self.html_table = None;
        self.inline.clear();
        if let Some(t) = self.table.take() {
            self.render_table(t);
        }
    }

    // -- headings ----------------------------------------------------------

    fn begin_heading(&mut self, level: u8) {
        self.heading = Some(level);
        self.heading_text.clear();
        let muted = self.t.muted;
        self.push_style(|s| {
            s.bold = true;
            if level == 6 {
                s.fg = Some(muted);
            }
        });
    }

    fn end_heading(&mut self) {
        let Some(level) = self.heading.take() else {
            return;
        };
        if self.table.is_some() {
            // a heading in a table cell: bold text in the cell
            self.pop_style();
            return;
        }
        // numbered if the name is taken
        let name = slug(&self.heading_text);
        let row = self.doc.rows.len();
        let mut unique = name.clone();
        let mut n = 0;
        while self.doc.targets.contains_key(&unique) {
            n += 1;
            unique = format!("{name}-{n}");
        }
        self.doc.targets.insert(unique, row);
        let items = std::mem::take(&mut self.inline);
        self.pop_style();
        let mut spans = Vec::new();
        let mut imgs = Vec::new();
        for i in items {
            match i {
                Inline::Text(s) => spans.push(s),
                Inline::Img(r) => imgs.push(r),
            }
        }
        let has_imgs = !imgs.is_empty();
        if has_imgs {
            self.emit_images(imgs);
        }
        if spans.iter().all(|s| s.text.trim().is_empty()) {
            if has_imgs && level <= 2 {
                self.heading_rule("─");
            }
            return;
        }
        if level <= 3 && self.o.graphics && self.heading_image(&spans, level) {
            return;
        }
        let top_level = self.blocks.is_empty();
        let scale: u8 = if level == 1 && self.o.text_sizing && top_level {
            2
        } else {
            1
        };
        let cw = self.content_width();
        for line in wrap(&spans, cw / scale as usize) {
            let mut p = self.prefix(true);
            let lw = spans_width(&line) * scale as usize;
            if self.centered() && lw < cw {
                p.push(Span::plain(" ".repeat((cw - lw) / 2)));
            }
            p.extend(line);
            if scale > 1 {
                self.doc.scaled(p, scale);
            } else {
                self.doc.text(p);
            }
        }
        if level <= 2 {
            self.heading_rule(if level == 1 { "━" } else { "─" });
        }
    }

    fn heading_rule(&mut self, line: &str) {
        let mut p = self.prefix(false);
        let line = line.repeat(self.content_width());
        p.push(Span::new(line, Style::fg(self.t.border)));
        self.doc.text(p);
    }

    /// GitHub-style large heading typeset with a real font and shown as an
    /// image (works in every kitty-graphics terminal, unlike text sizing).
    fn heading_image(&mut self, spans: &[Span], level: u8) -> bool {
        let (cw_px, ch_px) = self.o.cell;
        // terminal body text is roughly cell height / 1.22; GitHub: h1 2em, h2 1.5em, h3 1.25em
        let body = ch_px / 1.22;
        let size = body * [2.0, 1.5, 1.25][(level - 1) as usize];
        let rows = ((size * 1.18) / ch_px).ceil().max(1.0) as u32;
        let h = (rows as f64 * ch_px).round() as u32;
        let cw = self.content_width();
        let avail = cw as f64 * cw_px - 2.0;

        let code_bg = Some(self.t.inline_code_bg);
        let runs: Vec<Run> = spans
            .iter()
            .map(|s| Run {
                text: s.text.clone(),
                color: rgb(s.style.fg.unwrap_or(self.o.fg)),
                bg: s.style.bg.map(rgb),
                mono: s.style.bg == code_bg,
                italic: s.style.italic,
                underline: s.style.underline,
            })
            .collect();
        let key = format!("{level} {cw} {runs:?}");
        let lines = match self.assets.headings.get(&key) {
            Some(lines) => lines.clone(),
            None => {
                let lines = crate::raster::typeset(&runs, size, h, avail).map(|lines| {
                    Arc::new(lines.into_iter().map(|(r, t)| (Arc::new(r), t)).collect())
                });
                self.assets.headings.insert(key, lines.clone());
                lines
            }
        };
        let Some(lines) = lines else {
            return false;
        };
        for (raster, alt) in lines.iter() {
            let cols = ((raster.w as f64 / cw_px).ceil() as u32)
                .min(cw as u32)
                .max(1);
            self.place(raster.clone(), cols, rows, alt.clone());
        }
        if level <= 2 {
            self.heading_rule("─");
        }
        true
    }

    /// Where an image `cols` cells wide starts.
    fn image_col(&self, cols: u32) -> u32 {
        let cw = self.content_width() as u32;
        let free = if self.centered() {
            cw.saturating_sub(cols)
        } else {
            0
        };
        self.prefix_width() as u32 + free / 2
    }

    /// Put an image on its own rows, centred if the context asks for it.
    fn place(&mut self, raster: Arc<Raster>, cols: u32, rows: u32, alt: String) {
        let col = self.image_col(cols);
        // keep quote bars, drop list markers for image rows
        let prefix = self.prefix(true);
        let prefix = prefix
            .into_iter()
            .filter(|s| s.text.contains(QUOTE_BAR))
            .collect();
        self.doc.image(raster, col, cols, rows, prefix, alt);
    }

    // -- inline flow --------------------------------------------------------

    fn flush_inline(&mut self) {
        if self.heading.is_some() || self.table.is_some() {
            return;
        }
        let items = std::mem::take(&mut self.inline);
        let mut text: Vec<Span> = Vec::new();
        let mut imgs: Vec<ImgRef> = Vec::new();
        for it in items {
            match it {
                Inline::Text(s) => {
                    if !imgs.is_empty() {
                        if s.text.trim().is_empty() {
                            continue;
                        }
                        self.emit_images(std::mem::take(&mut imgs));
                    }
                    text.push(s);
                }
                Inline::Img(r) => {
                    if text.iter().any(|s| !s.text.trim().is_empty()) {
                        self.emit_text(std::mem::take(&mut text));
                    }
                    text.clear();
                    imgs.push(r);
                }
            }
        }
        if !imgs.is_empty() {
            self.emit_images(imgs);
        }
        self.emit_text(text);
    }

    fn emit_text(&mut self, spans: Vec<Span>) {
        if spans.iter().all(|s| s.text.trim().is_empty()) {
            return;
        }
        // Trim leading whitespace of the paragraph (common after HTML tags).
        let mut spans = spans;
        while let Some(f) = spans.first_mut() {
            let t = f.text.trim_start_matches([' ', '\n']).to_string();
            if t.is_empty() {
                spans.remove(0);
            } else {
                f.text = t;
                break;
            }
        }
        let cw = self.content_width();
        for line in wrap(&spans, cw) {
            let mut p = self.prefix(true);
            let lw = spans_width(&line);
            if self.centered() && lw < cw {
                p.push(Span::plain(" ".repeat((cw - lw) / 2)));
            }
            p.extend(line);
            self.doc.text(p);
        }
    }

    fn alt_span(&self, r: &ImgRef) -> Span {
        let alt = if r.alt.trim().is_empty() {
            "image"
        } else {
            r.alt.trim()
        };
        Span::new(
            format!("🖼  {alt}"),
            Style {
                fg: Some(self.t.muted),
                italic: true,
                link: r.link.clone(),
                ..Default::default()
            },
        )
    }

    fn img_size(&self, pic: &Picture, r: &ImgRef, avail_px: f64, max_h: f64) -> (u32, u32) {
        let dpr = self.dpr();
        let (nw, nh) = (pic.width.max(1) as f64, pic.height.max(1) as f64);
        let (mut w, mut h) = match (r.width, r.height) {
            (Some(w), Some(Dim::Px(h))) => (dim_px(w, avail_px, dpr), h * dpr),
            (Some(w), _) => {
                let w = dim_px(w, avail_px, dpr);
                (w, w * nh / nw)
            }
            (None, Some(Dim::Px(h))) => (h * dpr * nw / nh, h * dpr),
            _ => (nw * dpr, nh * dpr),
        };
        if w > avail_px {
            h *= avail_px / w;
            w = avail_px;
        }
        if h > max_h {
            w *= max_h / h;
            h = max_h;
        }
        if h > self.o.max_img_h {
            // Cut into strips later: whole rows, or terminals would centre the
            // last strip in its cells and leave a seam.
            let ch = self.o.cell.1;
            h = (h / ch).round() * ch;
        }
        (w.round().max(1.0) as u32, h.round().max(1.0) as u32)
    }

    fn emit_images(&mut self, refs: Vec<ImgRef>) {
        let (cw_px, ch_px) = self.o.cell;
        let cw = self.content_width();
        let avail_px = cw as f64 * cw_px;
        let mut fallback: Vec<Span> = Vec::new();
        let mut group: Vec<Arc<Raster>> = Vec::new();
        let mut links: Vec<Option<Arc<str>>> = Vec::new();
        // the picture of a group that holds a single animated one
        let mut anim: Option<Arc<Picture>> = None;
        let gap = (cw_px / 2.0).round() as u32;
        let mut group_w = 0u32;

        for r in refs {
            let key = r.key.as_ref().filter(|_| self.o.graphics);
            let Some((key, pic)) = key.and_then(|k| Some((k, self.assets.get(k)?))) else {
                if !fallback.is_empty() {
                    fallback.push(Span::plain(" "));
                }
                fallback.push(self.alt_span(&r));
                continue;
            };
            // Like on GitHub, tall images keep their width and are scrolled.
            // Animations are sent frame by frame, so those stay on one screen.
            let screens = if pic.is_animated() { 1.0 } else { MAX_SCREENS };
            let (w, h) = self.img_size(&pic, &r, avail_px, self.o.max_img_h * screens);
            let raster = self.scaled(key, &pic, w, h);
            if !group.is_empty() && (group_w + gap + raster.w) as f64 > avail_px {
                let at = self.doc.rows.len();
                self.link_group(at, &group, std::mem::take(&mut links), gap);
                self.place_group(std::mem::take(&mut group), anim.take(), gap, ch_px, cw_px);
                group_w = 0;
            }
            // pictures side by side are composed into one still image
            anim = (group.is_empty() && pic.is_animated()).then(|| pic.clone());
            group_w += if group.is_empty() {
                raster.w
            } else {
                gap + raster.w
            };
            group.push(raster);
            links.push(r.link);
        }
        if !group.is_empty() {
            self.link_group(self.doc.rows.len(), &group, links, gap);
            let anim = anim.filter(|_| group.len() == 1);
            self.place_group(group, anim, gap, ch_px, cw_px);
        }
        if !fallback.is_empty() {
            self.emit_text(fallback);
        }
    }

    /// Note the links of pictures about to be placed side by side at `row`.
    fn link_group(
        &mut self,
        row: usize,
        group: &[Arc<Raster>],
        links: Vec<Option<Arc<str>>>,
        gap: u32,
    ) {
        let (cw_px, ch_px) = self.o.cell;
        let cells = |px: u32| (px as f64 / cw_px).ceil() as usize;
        let total = group.iter().map(|r| r.w).sum::<u32>() + gap * (group.len() as u32 - 1);
        let height = group.iter().map(|r| r.h).max().unwrap_or(0);
        let rows = (height as f64 / ch_px).ceil().max(1.0) as usize;
        let left = self.image_col(cells(total).max(1) as u32) as usize;
        let mut x = 0;
        for (raster, link) in group.iter().zip(links) {
            if let Some(link) = link {
                let start = (x as f64 / cw_px).round() as usize;
                self.doc.image_links.push(ImageLink {
                    rows: row..row + rows,
                    cols: left + start..left + cells(x + raster.w),
                    link,
                });
            }
            x += raster.w + gap;
        }
    }

    /// The picture resampled to `w` x `h` px; kept for the next layout.
    fn scaled(&mut self, key: &str, pic: &Picture, w: u32, h: u32) -> Arc<Raster> {
        let cached = self.assets.scaled.entry((key.to_string(), w, h));
        cached.or_insert_with(|| Arc::new(pic.render(w, h))).clone()
    }

    fn place_group(
        &mut self,
        group: Vec<Arc<Raster>>,
        anim: Option<Arc<Picture>>,
        gap: u32,
        ch_px: f64,
        cw_px: f64,
    ) {
        let raster = match &group[..] {
            [one] => one.clone(),
            _ => Arc::new(compose_row(&group, gap)),
        };
        let cols = (raster.w as f64 / cw_px).ceil().max(1.0) as u32;
        let rows = (raster.h as f64 / ch_px).ceil().max(1.0) as u32;
        // Only send strips that intersect the viewport. Keep local and inline
        // strips large and within the terminal's placeholder limits.
        let strip = (self.o.max_img_h / ch_px).floor().clamp(1.0, 250.0) as u32;
        if rows > strip && anim.is_none() {
            // A single visible line should not cost a screenful over SSH.
            // Slice the finished raster on cell boundaries, never resample it.
            let strip = if self.o.remote_scroll {
                strip.div_ceil(6).clamp(4, 12).min(strip)
            } else {
                strip
            };
            let y = |row: u32| (row as f64 * ch_px).round() as u32;
            for top in (0..rows).step_by(strip as usize) {
                let n = strip.min(rows - top);
                let part = raster.strip(y(top), y(top + n));
                self.place(Arc::new(part), cols, n, String::new());
            }
            return;
        }
        self.place(raster, cols, rows, String::new());
        if let Some(pic) = anim.filter(|_| group.len() == 1) {
            self.doc.animate(pic);
        }
    }

    // -- code ----------------------------------------------------------------

    fn code_block(&mut self, lang: &str, text: &str) {
        if diagram::is_diagram(lang) {
            let key = diagram_key(lang, text, self.t.dark);
            if let Some(pic) = self.assets.get(&key).filter(|_| self.o.graphics) {
                let avail = self.content_width() as f64 * self.o.cell.0;
                let r = ImgRef {
                    key: None,
                    alt: String::new(),
                    width: None,
                    height: None,
                    link: None,
                };
                let (w, h) = self.img_size(&pic, &r, avail, self.o.max_img_h);
                let raster = self.scaled(&key, &pic, w, h);
                self.center.push(true);
                self.place_group(vec![raster], None, 0, self.o.cell.1, self.o.cell.0);
                self.center.pop();
                return;
            }
        }
        let bg = self.t.code_bg;
        let cw = self.content_width();
        let pad = if cw < 40 { " " } else { "  " };
        let inner = cw.saturating_sub(2 * pad.len()).max(4);
        let text = text.strip_suffix('\n').unwrap_or(text);
        let theme = self.t;
        let highlighted = self.assets.code.entry(code_key(lang, text));
        let lines = highlighted
            .or_insert_with(|| {
                Arc::new(code::highlight(text, code::find_syntax(lang), theme, 5000))
            })
            .clone();

        let top = self.prefix(true);
        self.push_code_row(top, cw);
        for line in lines.iter() {
            for part in hard_wrap(line, inner) {
                let mut row = self.prefix(false);
                row.push(Span::new(
                    pad,
                    Style {
                        bg: Some(bg),
                        ..Default::default()
                    },
                ));
                for mut s in part {
                    s.style.bg.get_or_insert(bg);
                    row.push(s);
                }
                self.push_code_row(row, cw);
            }
        }
        let p = self.prefix(false);
        self.push_code_row(p, cw);
    }

    fn push_code_row(&mut self, mut spans: Vec<Span>, cw: usize) {
        let pw = self.prefix_width();
        let w = spans_width(&spans);
        let target = pw + cw;
        if w < target {
            spans.push(Span::new(
                " ".repeat(target - w),
                Style {
                    bg: Some(self.t.code_bg),
                    ..Default::default()
                },
            ));
        }
        self.doc.text(spans);
    }

    // -- tables ----------------------------------------------------------------

    fn render_table(&mut self, t: Table) {
        let ncols = t
            .rows
            .iter()
            .map(|r| r.len())
            .max()
            .unwrap_or(0)
            .max(t.aligns.len());
        if ncols == 0 {
            return;
        }
        let cw = self.content_width();
        let overhead = ncols * 3 + 1;
        let avail = cw.saturating_sub(overhead).max(ncols * 3);
        let natural: Vec<usize> = (0..ncols)
            .map(|c| {
                let cells = t.rows.iter().filter_map(|r| r.get(c));
                cells
                    .map(|cell| lines_width(&cell.text).max(self.cell_images(cell, avail).1))
                    .max()
                    .unwrap_or(0)
                    .max(1)
            })
            .collect();
        let widths = fit_columns(&natural, avail);

        let b = Style::fg(self.t.border);
        let stripe = self.t.code_bg;
        let line = |l: &str, m: &str, r: &str, widths: &[usize]| -> Span {
            let mut s = String::from(l);
            for (i, w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                s.push_str(if i + 1 < widths.len() { m } else { r });
            }
            Span::new(s, b.clone())
        };

        let mut p = self.prefix(true);
        p.push(line("┌", "┬", "┐", &widths));
        self.doc.text(p);
        for (ri, row) in t.rows.iter().enumerate() {
            let is_head = ri < t.header_rows;
            let striped = !is_head && (ri - t.header_rows) % 2 == 1;
            let cell_bg = if striped { Some(stripe) } else { None };
            // each cell: its wrapped text and the rows its pictures take
            let empty = Cell::default();
            let cells: Vec<CellLayout> = (0..ncols)
                .map(|c| {
                    let cell = row.get(c).unwrap_or(&empty);
                    let mut text = cell.text.clone();
                    if let Some(f) = text.first_mut() {
                        f.text = f.text.trim_start_matches(is_space).to_string();
                    }
                    let blank = text.iter().all(|s| s.text.trim().is_empty());
                    let (picture, cols) = self.cell_images(cell, widths[c]);
                    let rows = picture
                        .as_ref()
                        .map_or(0, |p| (p.h as f64 / self.o.cell.1).ceil().max(1.0) as usize);
                    let lines = match blank && picture.is_some() {
                        true => Vec::new(),
                        false => wrap(&text, widths[c]),
                    };
                    (lines, picture, cols, rows, cell.images_first)
                })
                .collect();
            let height = cells.iter().map(|c| c.0.len() + c.3).max().unwrap_or(1);
            for li in 0..height {
                let mut p = self.prefix(false);
                p.push(Span::new("│", b.clone()));
                let mut x = self.prefix_width() + 1;
                for (c, (lines, picture, pic_cols, pic_rows, pic_first)) in cells.iter().enumerate()
                {
                    // rows `pic_at..pic_at + pic_rows` of the cell are left blank for the picture
                    let pic_at = if *pic_first { 0 } else { lines.len() };
                    let in_picture = (pic_at..pic_at + pic_rows).contains(&li);
                    let text_line = if li < pic_at {
                        li
                    } else {
                        li.saturating_sub(*pic_rows)
                    };
                    let content = match in_picture {
                        true => Vec::new(),
                        false => lines.get(text_line).cloned().unwrap_or_default(),
                    };
                    let w = match in_picture {
                        true => *pic_cols,
                        false => spans_width(&content),
                    };
                    let free = widths[c].saturating_sub(w);
                    let align = t.aligns.get(c).copied().unwrap_or(Alignment::None);
                    let (lp, rp) = match align {
                        Alignment::Right => (free, 0),
                        Alignment::Center => (free / 2, free - free / 2),
                        _ if is_head => (free / 2, free - free / 2),
                        _ => (0, free),
                    };
                    if let Some(picture) = picture.as_ref().filter(|_| li == pic_at) {
                        let (row, col) = (self.doc.rows.len(), (x + 1 + lp) as u32);
                        self.doc.overlay(
                            picture.clone(),
                            row,
                            col,
                            *pic_cols as u32,
                            *pic_rows as u32,
                        );
                    }
                    let pad_style = Style {
                        bg: cell_bg,
                        ..Default::default()
                    };
                    p.push(Span::new(" ".repeat(lp + 1), pad_style.clone()));
                    if in_picture {
                        p.push(Span::new(" ".repeat(w), pad_style.clone()));
                    }
                    for mut s in content {
                        if cell_bg.is_some() && s.style.bg.is_none() {
                            s.style.bg = cell_bg;
                        }
                        p.push(s);
                    }
                    p.push(Span::new(" ".repeat(rp + 1), pad_style));
                    // the stripe runs through the lines between cells
                    let bg = cell_bg.filter(|_| c + 1 < ncols);
                    p.push(Span::new("│", Style { bg, ..b.clone() }));
                    x += widths[c] + 3;
                }
                self.doc.text(p);
            }
            if ri + 1 < t.rows.len() {
                let mut p = self.prefix(false);
                p.push(line("├", "┼", "┤", &widths));
                self.doc.text(p);
            }
        }
        let mut p = self.prefix(false);
        p.push(line("└", "┴", "┘", &widths));
        self.doc.text(p);
    }

    /// The pictures of a table cell side by side, scaled to fit `width`
    /// cells, and the number of cells they take.
    fn cell_images(&mut self, cell: &Cell, width: usize) -> (Option<Arc<Raster>>, usize) {
        if cell.images.is_empty() {
            return (None, 0);
        }
        let cw_px = self.o.cell.0;
        let avail = width as f64 * cw_px;
        let gap = (cw_px / 2.0).round() as u32;
        let gaps = (gap as usize * (cell.images.len() - 1)) as f64;
        let sizes: Vec<(u32, u32)> = cell
            .images
            .iter()
            .map(|(_, pic, r)| self.img_size(pic, r, avail, self.o.max_img_h))
            .collect();
        let total: f64 = sizes.iter().map(|s| s.0 as f64).sum();
        let shrink = ((avail - gaps).max(1.0) / total).min(1.0);
        let scale = |v: u32| ((v as f64 * shrink).round() as u32).max(1);
        let rasters: Vec<Arc<Raster>> = cell
            .images
            .iter()
            .zip(&sizes)
            .map(|((key, pic, _), &(w, h))| self.scaled(key, pic, scale(w), scale(h)))
            .collect();
        let raster = match &rasters[..] {
            [one] => one.clone(),
            _ => Arc::new(compose_row(&rasters, gap)),
        };
        let cols = ((raster.w as f64 / cw_px).ceil() as usize).clamp(1, width.max(1));
        (Some(raster), cols)
    }

    // -- html --------------------------------------------------------------------

    fn html(&mut self, h: &str) {
        for tok in html::tokenize(h) {
            match tok {
                Token::Text(t) if self.html_pre => self.push_text(&t),
                Token::Text(t) => {
                    let collapsed = collapse_ws(&t);
                    if !collapsed.is_empty() {
                        self.push_text(&collapsed);
                    }
                }
                Token::Open {
                    name,
                    attrs,
                    self_closing,
                } => self.html_open(&name, &attrs, self_closing),
                Token::Close(name) => self.html_close(&name),
            }
        }
    }

    fn html_open(&mut self, name: &str, attrs: &[(String, String)], self_closing: bool) {
        let id = Token::attr(attrs, "id");
        let id = id.or_else(|| Token::attr(attrs, "name").filter(|_| name == "a"));
        if let Some(id) = id {
            let row = self.doc.rows.len();
            self.doc.targets.entry(id.to_string()).or_insert(row);
        }
        if self_closing && STYLE_TAGS.contains(&name) {
            // `<b/>`, `<q/>`: nothing opens, so nothing must stay open
            return;
        }
        if self.table.is_some() {
            if self.html_table_open(name) {
                return;
            }
        } else if name == "table" && !self_closing {
            self.flush_inline();
            self.block_gap();
            self.table = Some(Table {
                aligns: Vec::new(),
                rows: Vec::new(),
                cur: Vec::new(),
                header_rows: 0,
            });
            self.html_table = Some(HtmlTable {
                cell: None,
                row_open: false,
                row_th: true,
                nested: 0,
                md_open: 0,
            });
            return;
        }
        let align_center = Token::attr(attrs, "align")
            .map(|a| a.eq_ignore_ascii_case("center"))
            .unwrap_or(false);
        match name {
            "img" => {
                let src = match &self.picture {
                    Some(Some(src)) => Some(src.as_str()),
                    _ => Token::attr(attrs, "src"),
                };
                let r = ImgRef {
                    key: src.and_then(|s| resolve(self.base, s)),
                    alt: Token::attr(attrs, "alt").unwrap_or("").to_string(),
                    width: parse_dim(Token::attr(attrs, "width")),
                    height: parse_dim(Token::attr(attrs, "height")),
                    link: self.links.last().cloned().flatten(),
                };
                if let Some(img) = &mut self.image {
                    // nested inside markdown image alt; ignore
                    img.alt.push_str(&r.alt);
                } else {
                    self.inline.push(Inline::Img(r));
                }
            }
            "br" => self.push_text("\n"),
            "sup" | "sub" if !self_closing => self.scripts.push((name == "sup", self.inline.len())),
            "hr" => self.event(Event::Rule),
            "picture" if !self_closing => self.picture = Some(None),
            "source" => {
                if let Some(chosen @ None) = &mut self.picture {
                    *chosen = picture_source(attrs, self.t.dark);
                } else if let Some(media) = self.media.take() {
                    self.html_media(&media, attrs);
                }
            }
            "blockquote" if !self_closing => {
                self.html_quotes.push(self.blocks.len());
                self.start(Tag::BlockQuote(None));
            }
            "video" | "audio" if !self_closing && Token::attr(attrs, "src").is_none() => {
                // the file comes in a <source> inside
                self.media = Some(name.to_string());
            }
            "video" | "audio" | "iframe" => self.html_media(name, attrs),
            "mark" => {
                let bg = self.t.search_bg;
                self.html_style(name, |s| s.bg = Some(bg));
            }
            "small" => self.html_style(name, |s| s.dim = true),
            "q" => {
                self.push_text("“");
                self.html_style(name, |_| {});
            }
            "p" | "div" | "center" | "section" | "figure" => {
                if name == "figure" {
                    return;
                }
                self.flush_inline();
                if name == "p" {
                    self.paragraph_gap();
                } else {
                    self.block_gap();
                }
                if !self_closing {
                    let c = align_center || name == "center" || self.centered();
                    self.center.push(c);
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush_inline();
                self.block_gap();
                self.center.push(align_center || self.centered());
                self.begin_heading(name[1..].parse().unwrap_or(1));
            }
            "a" => {
                let target = Token::attr(attrs, "href").and_then(|h| link_target(self.base, h));
                let link = self.t.link;
                let t2 = target.clone();
                self.push_style(|s| {
                    s.fg = Some(link);
                    s.underline = true;
                    s.link = t2;
                });
                self.html_styles.push("a".into());
                self.links.push(target);
            }
            "b" | "strong" => self.html_style(name, |s| s.bold = true),
            "i" | "em" | "var" | "cite" | "dfn" => self.html_style(name, |s| s.italic = true),
            "s" | "del" | "strike" => self.html_style(name, |s| s.strike = true),
            "u" | "ins" => self.html_style(name, |s| s.underline = true),
            "code" | "kbd" | "samp" | "tt" if !self.html_pre => {
                let bg = self.t.inline_code_bg;
                self.html_style(name, |s| s.bg = Some(bg));
                self.push_text("\u{a0}");
            }
            "summary" => {
                self.flush_inline();
                self.push_text("▼ ");
                self.html_style(name, |_| {});
            }
            "pre" if !self_closing && self.code.is_none() => {
                self.flush_inline();
                self.block_gap();
                self.code = Some((String::new(), String::new()));
                self.html_pre = true;
            }
            "code" if self.html_pre => {
                // <pre><code class="language-rust">
                let lang = Token::attr(attrs, "class")
                    .and_then(|c| {
                        c.split_whitespace()
                            .find_map(|c| c.strip_prefix("language-"))
                    })
                    .unwrap_or("");
                if let Some((l, _)) = &mut self.code {
                    if l.is_empty() {
                        *l = lang.to_string();
                    }
                }
            }
            "ul" | "ol" if !self_closing => {
                let start = (name == "ol").then(|| {
                    Token::attr(attrs, "start")
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(1)
                });
                self.html_lists.push(self.blocks.len());
                self.start(Tag::List(start));
            }
            "li" if !self.html_lists.is_empty() => {
                // `</li>` is optional: a new item ends the previous one
                let list = self.html_lists[self.html_lists.len() - 1];
                self.close_blocks_to(list + 1);
                if matches!(self.blocks.last(), Some(Block::List { .. })) {
                    self.start(Tag::Item);
                }
            }
            "table" | "tr" => self.flush_inline(),
            "dl" | "details" => {
                self.flush_inline();
                self.block_gap();
            }
            "dt" => {
                self.flush_inline();
                self.block_gap();
                self.html_style(name, |s| {
                    s.bold = true;
                    s.italic = true;
                });
            }
            "dd" => {
                self.flush_inline();
                self.html_dd += 1;
                self.blocks.push(Block::Item {
                    marker: None,
                    indent: 2,
                });
            }
            "li" => {
                self.flush_inline();
                self.push_text("• ");
            }
            "td" | "th" => self.push_text(" "),
            _ => {}
        }
    }

    /// `<video>`, `<audio>`, `<iframe>`: a line with a link to the source.
    fn html_media(&mut self, name: &str, attrs: &[(String, String)]) {
        let Some(src) = Token::attr(attrs, "src").filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let label = Token::attr(attrs, "title")
            .map(str::to_string)
            .unwrap_or_else(|| {
                let path = src.split(['?', '#']).next().unwrap_or(src);
                let file = path
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(path);
                match name {
                    "iframe" => src.split('/').nth(2).unwrap_or(src).to_string(),
                    _ => file.to_string(),
                }
            });
        let icon = if name == "iframe" { "⧉ " } else { "▶ " };
        self.flush_inline();
        self.block_gap();
        let target = link_target(self.base, src);
        let (muted, link) = (self.t.muted, self.t.link);
        self.inline
            .push(Inline::Text(Span::new(icon, Style::fg(muted))));
        self.inline.push(Inline::Text(Span::new(
            label,
            Style {
                fg: Some(link),
                underline: true,
                link: target,
                ..Default::default()
            },
        )));
        self.flush_inline();
    }

    /// `</sup>` / `</sub>`: the text since the opening tag in Unicode
    /// super-/subscript letters, or muted where those do not exist for it.
    fn end_script(&mut self, sup: bool) {
        let Some(i) = self.scripts.iter().rposition(|(s, _)| *s == sup) else {
            return;
        };
        let start = self.scripts[i].1.min(self.inline.len());
        self.scripts.truncate(i);
        let items = &mut self.inline[start..];
        let mapped: Option<Vec<String>> = items
            .iter()
            .filter_map(|it| match it {
                Inline::Text(s) => Some(script_text(&s.text, sup)),
                Inline::Img(_) => None,
            })
            .collect();
        let muted = self.t.muted;
        let mut mapped = mapped.map(Vec::into_iter);
        for it in items.iter_mut() {
            let Inline::Text(s) = it else { continue };
            match &mut mapped {
                Some(m) => s.text = m.next().unwrap_or_default(),
                None if s.style.link.is_none() => s.style.fg = Some(muted),
                None => {}
            }
        }
    }

    fn html_style(&mut self, name: &str, f: impl FnOnce(&mut Style)) {
        self.push_style(f);
        self.html_styles.push(name.to_string());
    }

    fn html_close(&mut self, name: &str) {
        if self.table.is_some() && self.html_table_close(name) {
            return;
        }
        match name {
            "p" | "div" | "center" | "section" => {
                self.flush_inline();
                self.center.pop();
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.end_heading();
                self.center.pop();
            }
            "pre" => self.close_pre(),
            "code" if self.html_pre => {}
            "code" | "kbd" | "samp" | "tt"
                if self.html_styles.last().is_some_and(|s| s == name) =>
            {
                self.push_text("\u{a0}");
                self.close_html_style(name);
            }
            "sup" | "sub" => self.end_script(name == "sup"),
            "picture" => self.picture = None,
            "video" | "audio" => self.media = None,
            "blockquote" if !self.html_quotes.is_empty() => {
                let depth = self.html_quotes[self.html_quotes.len() - 1];
                self.close_blocks_to(depth);
            }
            "q" if self.html_styles.last().is_some_and(|s| s == "q") => {
                self.push_text("”");
                self.close_html_style(name);
            }
            "li" if !self.html_lists.is_empty() => {
                let list = self.html_lists[self.html_lists.len() - 1];
                self.close_blocks_to(list + 1);
            }
            "ul" | "ol" if !self.html_lists.is_empty() => {
                let depth = self.html_lists[self.html_lists.len() - 1];
                self.close_blocks_to(depth);
            }
            "summary" | "dt" | "li" | "tr" | "details" | "ul" | "ol" | "table" | "dl" => {
                if name == "summary" || name == "dt" {
                    self.close_html_style(name);
                }
                self.flush_inline();
            }
            "dd" if self.html_dd > 0 => {
                self.flush_inline();
                self.html_dd -= 1;
                if matches!(self.blocks.last(), Some(Block::Item { .. })) {
                    self.blocks.pop();
                }
            }
            _ => self.close_html_style(name),
        }
    }

    /// Close the blocks (items, lists, quotes) above `depth`, also those
    /// whose HTML end tag is missing, and forget the HTML ones among them.
    fn close_blocks_to(&mut self, depth: usize) {
        while self.blocks.len() > depth {
            match self.blocks.last() {
                Some(Block::Item { .. }) => self.end(TagEnd::Item),
                Some(Block::List { next, .. }) => {
                    let ordered = next.is_some();
                    self.end(TagEnd::List(ordered));
                }
                Some(Block::Quote { .. }) => self.end(TagEnd::BlockQuote(None)),
                None => break,
            }
        }
        let n = self.blocks.len();
        self.html_lists.retain(|&d| d < n);
        self.html_quotes.retain(|&d| d < n);
    }

    /// End an open `<pre>`: at `</pre>`, or where its HTML ends without one.
    fn close_pre(&mut self) {
        if !std::mem::take(&mut self.html_pre) {
            return;
        }
        if let Some((lang, text)) = self.code.take() {
            // a newline right after <pre> is not content
            let text = text.strip_prefix('\n').unwrap_or(&text);
            self.code_block(&lang, text);
        }
    }

    fn close_html_style(&mut self, name: &str) {
        if self.html_styles.last().map(|s| s == name).unwrap_or(false) {
            self.html_styles.pop();
            self.pop_style();
            if name == "a" {
                self.links.pop();
            }
        }
    }

    fn finish(mut self) -> Doc {
        if self.html_table.is_some() {
            self.html_table_end();
        }
        self.close_pre();
        self.flush_inline();
        let (cw, ch) = self.o.cell;
        let (w, h) = ((cw * 2.0).round() as u32, ch.round() as u32);
        let page = Rgb::hex(if self.t.dark { 0x0d1117 } else { 0xffffff });
        for (row, col, icon) in std::mem::take(&mut self.icons) {
            if matches!(self.doc.rows.get(row), Some(Row::Text { .. })) {
                let raster = match icon {
                    Icon::Checkbox { checked } => {
                        crate::raster::checkbox(checked, w, h, rgb(self.t.muted), rgb(page))
                    }
                    Icon::Octicon { path, color } => crate::raster::icon(path, w, h, rgb(color)),
                };
                self.doc.overlay(Arc::new(raster), row, col, 2, 1);
            }
        }
        if self.heading.is_some() {
            self.end_heading();
        }
        while self.doc.rows.len() > 1 && self.doc.last_is_blank() {
            self.doc.rows.pop();
        }
        self.doc
    }
}

/// Tags that only style their content (a self-closing one does nothing).
const STYLE_TAGS: &[&str] = &[
    "a", "b", "strong", "i", "em", "var", "cite", "dfn", "s", "del", "strike", "u", "ins", "code",
    "kbd", "samp", "tt", "mark", "small", "q", "sup", "sub",
];

/// A Markdown block that cannot be part of an HTML table between its cells.
fn is_block(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::CodeBlock(_)
            | Tag::List(_)
            | Tag::Table(_)
            | Tag::DefinitionList
    )
}

/// The image of a `<picture>` `<source>` meant for this theme: one whose
/// `media` asks for `prefers-color-scheme` dark or light.
fn picture_source(attrs: &[(String, String)], dark: bool) -> Option<String> {
    let media = Token::attr(attrs, "media")?.to_ascii_lowercase();
    if !media.contains("prefers-color-scheme") || media.contains("dark") != dark {
        return None;
    }
    // srcset: "a.png 1x, b.png 2x": the first candidate
    let srcset = Token::attr(attrs, "srcset")?;
    let first = srcset.split(',').next()?.split_whitespace().next()?;
    Some(first.to_string())
}

/// Width of the widest line of the spans (cells may hold line breaks;
/// those lines are trimmed, as wrapping does).
fn lines_width(spans: &[Span]) -> usize {
    if !spans.iter().any(|s| s.text.contains('\n')) {
        return spans_width(spans);
    }
    let text: String = spans.iter().map(|s| s.text.as_str()).collect();
    text.split('\n')
        .map(|l| l.trim_matches(is_space).width())
        .max()
        .unwrap_or(0)
}

/// Name of a heading in links, as GitHub makes it.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .flat_map(char::to_lowercase)
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn rgb(c: Rgb) -> (u8, u8, u8) {
    (c.0, c.1, c.2)
}

/// Number of an ordered list item at a list nesting depth, as on GitHub:
/// decimal, then roman numerals, then letters.
fn ordinal(n: u64, depth: usize) -> String {
    match depth {
        1 if (1..4000).contains(&n) => roman(n),
        2.. if n > 0 => letters(n),
        _ => n.to_string(),
    }
}

fn roman(mut n: u64) -> String {
    const DIGITS: &[(u64, &str)] = &[
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut out = String::new();
    for &(value, digit) in DIGITS {
        while n >= value {
            out.push_str(digit);
            n -= value;
        }
    }
    out
}

/// a, b, … z, aa, ab, …
fn letters(mut n: u64) -> String {
    let mut out = Vec::new();
    while n > 0 {
        n -= 1;
        out.push(b'a' + (n % 26) as u8);
        n /= 26;
    }
    out.iter().rev().map(|&b| b as char).collect()
}

fn heading_num(l: HeadingLevel) -> u8 {
    match l {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn dim_px(d: Dim, avail: f64, dpr: f64) -> f64 {
    match d {
        Dim::Px(v) => v * dpr,
        Dim::Pct(p) => avail * p / 100.0,
    }
}

/// Water-filling column widths: narrow columns keep their natural width,
/// wide ones share the remaining space.
fn fit_columns(natural: &[usize], avail: usize) -> Vec<usize> {
    let total: usize = natural.iter().sum();
    if total <= avail {
        return natural.to_vec();
    }
    let n = natural.len();
    let mut widths = vec![0; n];
    let mut fixed = vec![false; n];
    let mut remaining = avail;
    loop {
        let open: Vec<usize> = (0..n).filter(|&i| !fixed[i]).collect();
        if open.is_empty() {
            break;
        }
        let share = (remaining / open.len()).max(3);
        let mut changed = false;
        for &i in &open {
            if natural[i] <= share {
                widths[i] = natural[i];
                fixed[i] = true;
                remaining = remaining.saturating_sub(natural[i]);
                changed = true;
            }
        }
        if !changed {
            for &i in &open {
                widths[i] = share;
            }
            break;
        }
    }
    widths
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut ws = false;
    for c in s.chars() {
        if c.is_whitespace() && c != '\u{a0}' {
            ws = true;
        } else {
            if ws {
                out.push(' ');
            }
            ws = false;
            out.push(c);
        }
    }
    if ws && !out.is_empty() {
        out.push(' ');
    }
    if out.trim().is_empty() {
        return String::new();
    }
    out
}

fn superscript(n: usize) -> String {
    script_text(&n.to_string(), true).unwrap_or_default()
}

/// `s` in Unicode superscript (`sup`) or subscript letters, if all of it
/// has them; spaces, commas and marks such as `*` `†` stay as they are.
fn script_text(s: &str, sup: bool) -> Option<String> {
    s.chars()
        .map(|c| {
            if matches!(c, ' ' | ',' | '\u{a0}')
                || (sup && matches!(c, '*' | '†' | '‡' | '§' | '′' | '″'))
            {
                return Some(c);
            }
            let (from, to) = if sup {
                (
                    "0123456789+-−=()abcdefghijklmnoprstuvwxyzABDEGHIJKLMNOPRTUVW",
                    "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁻⁼⁽⁾ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻᴬᴮᴰᴱᴳᴴᴵᴶᴷᴸᴹᴺᴼᴾᴿᵀᵁⱽᵂ",
                )
            } else {
                (
                    "0123456789+-−=()aehijklmnoprstuvx",
                    "₀₁₂₃₄₅₆₇₈₉₊₋₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓ",
                )
            };
            from.chars()
                .position(|f| f == c)
                .and_then(|i| to.chars().nth(i))
        })
        .collect()
}

/// Split text into plain parts and bare URLs (`https://…`, `www.…`), each
/// with the link target for URLs. With `linkify` off the text stays whole.
fn autolinks(text: &str, linkify: bool) -> Vec<(&str, Option<String>)> {
    let mut out = Vec::new();
    let mut rest = text;
    if !linkify {
        rest = "";
        out.push((text, None));
    }
    loop {
        let found = ["https://", "http://", "www."]
            .iter()
            .filter_map(|p| {
                rest.match_indices(p)
                    .map(|m| m.0)
                    .find(|&i| word_start(rest, i))
            })
            .min();
        let Some(start) = found else {
            break;
        };
        let len = rest[start..]
            .find(|c: char| c.is_whitespace() || c == '<')
            .unwrap_or(rest.len() - start);
        let mut url = &rest[start..start + len];
        // trailing punctuation belongs to the sentence, not the URL
        while let Some(last) = url.chars().last() {
            let unbalanced = last == ')' && url.matches(')').count() > url.matches('(').count();
            if !unbalanced && !".,;:!?'\"*_~".contains(last) {
                break;
            }
            url = &url[..url.len() - last.len_utf8()];
        }
        let host = url
            .split("//")
            .last()
            .unwrap_or("")
            .trim_start_matches("www.");
        if host.is_empty() {
            // not a link after all: keep the prefix as text
            let cut = start + rest[start..].chars().next().map_or(1, char::len_utf8);
            out.push((&rest[..cut], None));
            rest = &rest[cut..];
            continue;
        }
        if start > 0 {
            out.push((&rest[..start], None));
        }
        let target = match url.starts_with("www.") {
            true => format!("http://{url}"),
            false => url.to_string(),
        };
        out.push((url, Some(target)));
        rest = &rest[start + url.len()..];
    }
    if !rest.is_empty() {
        out.push((rest, None));
    }
    out
}

/// Is byte `i` the start of a word (not preceded by a letter or digit)?
fn word_start(s: &str, i: usize) -> bool {
    !s[..i]
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric)
}

/// Replace GitHub emoji shortcodes such as `:rocket:`.
pub fn emojify(s: &str) -> String {
    if !s.contains(':') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(':') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(j) = after.find(':') {
            let name = &after[..j];
            if !name.is_empty()
                && name.len() <= 40
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '+' || c == '-')
            {
                if let Some(e) = emojis::get_by_shortcode(name) {
                    out.push_str(e.as_str());
                    rest = &after[j + 1..];
                    continue;
                }
            }
        }
        out.push(':');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(md: &str, width: usize) -> Vec<String> {
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: false,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let mut m = Markdown::new(md.to_string(), Base::Dir(".".into()));
        let doc = m.layout(&o);
        (0..doc.rows.len()).map(|i| doc.plain(i)).collect()
    }

    #[test]
    fn emoji() {
        assert_eq!(emojify("ship it :rocket: now: ok"), "ship it 🚀 now: ok");
        assert_eq!(emojify("12:30:45"), "12:30:45");
    }

    #[test]
    fn basic_blocks() {
        let rows = render(
            "# Title\n\nHello *world* :tada:\n\n- [x] done\n- [ ] todo\n\n> [!NOTE]\n> careful\n",
            40,
        );
        assert_eq!(rows[0], "Title");
        assert!(rows[1].starts_with("━━━"));
        assert!(rows.iter().any(|r| r == "Hello world 🎉"));
        assert!(rows.iter().any(|r| r == "  ☑ done"));
        assert!(rows.iter().any(|r| r == "  ☐ todo"));
        assert!(rows.iter().any(|r| r.contains("Note")));
        assert!(rows.iter().any(|r| r == "▌ careful"));
    }

    #[test]
    fn table_layout() {
        let rows = render("| a | b |\n|---|--:|\n| 1 | 22 |\n", 40);
        assert_eq!(rows[0], "┌───┬────┐");
        assert_eq!(rows[2], "├───┼────┤");
        assert_eq!(rows[3], "│ 1 │ 22 │");
        assert_eq!(rows[4], "└───┴────┘");
    }

    #[test]
    fn html_center_and_img_alt() {
        let rows = render("<p align=\"center\"><img src=\"missing.png\" alt=\"Logo\"></p>\n\n<h1 align=\"center\">Proj</h1>\n", 20);
        assert!(rows.iter().any(|r| r.contains("Logo")));
        assert!(rows
            .iter()
            .any(|r| r.trim() == "Proj" && r.starts_with(' ')));
    }

    #[test]
    fn footnotes_are_numbered_and_last() {
        let rows = render(
            "A[^x] and B[^y].\n\n[^y]: second\n[^x]: first\n\nAfter.\n",
            40,
        );
        assert_eq!(rows[0], "A¹ and B².");
        let after = rows.iter().position(|r| r == "After.").unwrap();
        let first = rows.iter().position(|r| r == " 1. first").unwrap();
        let second = rows.iter().position(|r| r == " 2. second").unwrap();
        assert!(after < first && first < second);
    }

    #[test]
    fn bare_urls_become_links() {
        let parts = autolinks("see https://a.io/x(1), www.b.org. or http:// x", true);
        let urls: Vec<_> = parts.iter().filter_map(|p| p.1.as_deref()).collect();
        assert_eq!(urls, ["https://a.io/x(1)", "http://www.b.org"]);
        let text: String = parts.iter().map(|p| p.0).collect();
        assert_eq!(text, "see https://a.io/x(1), www.b.org. or http:// x");
        assert_eq!(autolinks("xhttps://a.io", true).len(), 1);
        assert_eq!(autolinks("https://a.io", false), [("https://a.io", None)]);
    }

    #[test]
    fn lists_like_github() {
        // blank lines between the items of a loose list only
        let rows = render("- a\n- b\n\ntext\n\n- c\n\n- d\n\n  e\n  - f\n", 40);
        let want = [
            "  • a",
            "  • b",
            "",
            "text",
            "",
            "  • c",
            "",
            "  • d",
            "",
            "    e",
            "",
            "      ◦ f",
        ];
        let rows: Vec<_> = rows.iter().map(|r| r.trim_end()).collect();
        assert_eq!(rows, want);
        // numbers: decimal, roman, letters
        let rows = render("9. a\n10. b\n    1. c\n    2. d\n       1. e\n", 40);
        let want = [" 9. a", "10. b", "     i. c", "    ii. d", "         a. e"];
        assert_eq!(rows, want);
        assert_eq!((roman(1994), letters(28)), ("mcmxciv".into(), "ab".into()));
    }

    #[test]
    fn links_within_the_document() {
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width: 40,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: false,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let md = "go [there](#the-code--more) or [web](https://a.io)[^n]\n\n# The `code` & :rocket: More!\n\n# Same\n\n# Same\n\n<a name=\"Old\"></a>\n\n# Ünï\n\n[^n]: note\n";
        let doc = Markdown::new(md.into(), Base::Dir(".".into())).layout(&o);
        let row = |text: &str| (0..doc.rows.len()).rposition(|i| doc.plain(i).contains(text));
        assert_eq!(doc.target("#the-code--rocket-more"), row("More!"));
        assert_eq!(doc.target("#same-1"), row("Same"));
        assert!(doc.target("#same") < doc.target("#same-1"));
        assert_eq!(doc.target("#%C3%BCn%C3%AF"), row("Ünï"));
        assert!(doc.target("#Old").is_some());
        assert_eq!(doc.target("#nowhere"), None);
        assert_eq!(doc.link_at(0, 2), None);
        assert_eq!(doc.link_at(0, 3).as_deref(), Some("#the-code--more"));
        assert_eq!(doc.link_at(0, 7).as_deref(), Some("#the-code--more"));
        assert_eq!(doc.link_at(0, 12).as_deref(), Some("https://a.io"));
        assert_eq!(doc.link_at(0, 15).as_deref(), Some("#fn-1"));
        assert_eq!(doc.target("#fn-1"), row("note"));
        assert_eq!((doc.link_at(0, 39), doc.link_at(999, 0)), (None, None));
    }

    #[test]
    fn linked_images() {
        let dir = std::env::temp_dir().join(format!("shw-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="50"><rect width="60" height="50" fill="red"/></svg>"#;
        std::fs::write(dir.join("p.svg"), svg).unwrap();
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width: 60,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: true,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let md = "[![a](p.svg)](https://a.io) [![b](p.svg)](https://b.io) ![c](p.svg)\n";
        let doc = Markdown::new(md.into(), Base::Dir(dir.clone())).layout(&o);
        let _ = std::fs::remove_dir_all(&dir);
        // 6 cells each with half a cell between them, 3 rows
        assert_eq!(doc.link_at(2, 0).as_deref(), Some("https://a.io"));
        assert_eq!(doc.link_at(0, 10).as_deref(), Some("https://b.io"));
        assert_eq!((doc.link_at(0, 16), doc.link_at(3, 0)), (None, None));
    }

    #[test]
    fn inline_code_keeps_its_padding() {
        let rows = render("with `code` and `x y`.\n\n| `a` |\n|---|\n| b |\n", 40);
        assert_eq!(rows[0], "with  code  and  x y .");
        assert_eq!(rows[3], "│  a  │");
    }

    #[test]
    fn alerts_and_code_blocks_have_gaps() {
        let rows = render("> [!TIP]\n> text\n", 40);
        assert_eq!(rows, ["▌ 💡 Tip", "▌ ", "▌ text"]);
        // between two code blocks: the padding of the first is no gap
        let rows = render("```\na\n```\n```\nb\n```\n", 8);
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[3], "");
    }

    #[test]
    fn html_definition_list() {
        let rows = render(
            "<dl>\n<dt>Term</dt>\n<dd>Meaning of it.</dd>\n</dl>\n\nAfter\n",
            40,
        );
        assert_eq!(rows[0], "Term");
        assert_eq!(rows[1], "  Meaning of it.");
        assert_eq!(rows.last().unwrap(), "After");
    }

    #[test]
    fn html_lists() {
        let rows = render(
            "<ol start=\"5\">\n<li>five\n<li>six</li>\n</ol>\n\n<ul><li>a<ul><li>in</li></ul></li><li>b</li></ul>\n\nAfter\n",
            40,
        );
        assert_eq!(
            rows,
            [
                " 5. five",
                " 6. six",
                "",
                "  • a",
                "      ◦ in",
                "  • b",
                "",
                "After"
            ]
        );
        // stray closing tags change nothing
        assert_eq!(render("</ul></li> text\n", 40), ["text"]);
    }

    #[test]
    fn html_inline_and_media() {
        let rows = render(
            "a <mark>m</mark> <small>s</small> <q>q</q> <var>v</var> <tt>t</tt>\n\n<blockquote>\nquoted <b>text</b>\n</blockquote>\n\n<video src=\"https://x.io/a/demo.mp4?raw=1\"></video>\n\n<iframe src=\"https://www.youtube.com/embed/xyz\"></iframe>\n\n</blockquote></q> end\n",
            40,
        );
        assert_eq!(
            rows,
            [
                "a m s “q” v  t ",
                "",
                "▌ quoted text",
                "",
                "▶ demo.mp4",
                "",
                "⧉ www.youtube.com",
                "end"
            ]
        );
    }

    #[test]
    fn markdown_and_html_inside_table_cells() {
        // a pipe table and a code block inside HTML cells stay in their cells
        let rows = render(
            "<table><tr><td>a</td><td>b</td></tr><tr><td>\n\n| x | y |\n|---|---|\n| 1 | 2 |\n\n</td><td>\n\n```rust\nfn f() {}\n```\n\n</td></tr></table>\n",
            40,
        );
        assert_eq!(
            rows,
            [
                "┌─────┬───────────┐",
                "│ a   │ b         │",
                "├─────┼───────────┤",
                "│ x y │ fn f() {} │",
                "│ 1 2 │           │",
                "└─────┴───────────┘",
            ]
        );
        // HTML lists and <pre> inside pipe table cells
        let rows = render(
            "| a | b |\n|---|---|\n| <ul><li>x</li><li>z</li></ul> | <pre>p</pre> |\n",
            40,
        );
        assert_eq!(rows[3], "│ • x │ p │");
        assert_eq!(rows[4], "│ • z │   │");
    }

    #[test]
    fn unclosed_html_ends_where_its_html_ends() {
        let rows = render("Para with <pre> inline\n\n# Heading\n\nMore\n", 40);
        assert!(rows.iter().any(|r| r.trim() == "inline"));
        assert!(rows.contains(&"Heading".to_string()));
        assert_eq!(rows.last().unwrap(), "More");
        // a table left open ends at the next Markdown block...
        let rows = render("<table>\n<tr><td>a</td></tr>\n\nafter\n", 40);
        assert_eq!(rows, ["┌───┐", "│ a │", "└───┘", "", "after"]);
        // ...but not at a blank line between its rows
        let rows = render(
            "<table>\n<tr><td>a</td></tr>\n\n<tr><td>b</td></tr>\n</table>\n",
            40,
        );
        assert_eq!(rows, ["┌───┐", "│ a │", "├───┤", "│ b │", "└───┘"]);
        // misnested: </blockquote> also closes the list left open in it
        let rows = render("<blockquote>\n<ul><li>x\n</blockquote>\n\nAfter\n", 40);
        assert_eq!(rows, ["▌   • x", "", "After"]);
        // self-closing style tags leave nothing open
        assert_eq!(render("a <q/> <b/>x <a/>y\n", 40), ["a x y"]);
        // <video> with its file in <source>
        let rows = render("<video controls><source src=\"x.mp4\"></video>\n", 40);
        assert_eq!(rows, ["▶ x.mp4"]);
    }

    #[test]
    fn picture_source_follows_theme() {
        let md = "<picture>\n<source media=\"(prefers-color-scheme: light)\" srcset=\"light.png\">\n<source media=\"(prefers-color-scheme: dark)\" srcset=\"dark.png 1x, dark2.png 2x\">\n<img src=\"fallback.png\">\n</picture>\n\n<img src=\"after.png\">\n";
        for (dark, want) in [(true, "dark.png"), (false, "light.png")] {
            let theme = Theme::new(dark);
            let o = LayoutOpts {
                width: 40,
                fg: Rgb(255, 255, 255),
                cell: (10.0, 20.0),
                theme: &theme,
                text_sizing: false,
                graphics: true,
                offline: true,
                wait: true,
                remote_scroll: false,
                max_img_h: 400.0,
            };
            let (events, _) = parse(md);
            let found: Vec<String> = jobs(&events, &Base::Dir("/r".into()), &o)
                .into_iter()
                .filter_map(|j| match j {
                    Job::Image(k) => Some(k.rsplit('/').next().unwrap_or("").to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(found, [want, "after.png"]);
        }
        // an unclosed <picture> ends with its HTML block: later images keep their own src
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width: 40,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: true,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let md = "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"d.png\"><img src=\"a.png\">\n\ntext\n\n<img src=\"logo.png\">\n";
        let (events, _) = parse(md);
        let found: Vec<String> = jobs(&events, &Base::Dir("/r".into()), &o)
            .into_iter()
            .filter_map(|j| match j {
                Job::Image(k) => Some(k.rsplit('/').next().unwrap_or("").to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(found, ["d.png", "logo.png"]);
    }

    #[test]
    fn html_sup_sub() {
        let rows = render(
            "E = mc<sup>2</sup>, H<sub>2</sub>O, x<sup>n+1</sup>, 1<sup>st</sup>, b<sup>1,2</sup> c<sup>†</sup>\n",
            80,
        );
        assert_eq!(rows, ["E = mc², H₂O, xⁿ⁺¹, 1ˢᵗ, b¹,² c†"]);
        // no superscript letters for it: plain text, but muted
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width: 40,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: false,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let (mut assets, base) = (Assets::default(), Base::Dir(".".into()));
        let mut r = Renderer::new(&o, &mut assets, &base, HashMap::new());
        r.html("Ref<sup>[1]</sup>");
        let texts: Vec<_> = r
            .inline
            .iter()
            .filter_map(|i| match i {
                Inline::Text(s) => Some((s.text.as_str(), s.style.fg)),
                Inline::Img(_) => None,
            })
            .collect();
        assert_eq!(texts, [("Ref", None), ("[1]", Some(theme.muted))]);
        // the superscript stays with its word when wrapping
        let rows = render(
            "Till Beemelmanns<sup>1</sup>, Alexey Nekrasov<sup>2</sup>, Stefan Vilceanu<sup>1</sup>\n",
            36,
        );
        assert_eq!(
            rows,
            ["Till Beemelmanns¹, Alexey Nekrasov²,", "Stefan Vilceanu¹"]
        );
    }

    #[test]
    fn html_tables() {
        // <th> rows become the header; </td>, </tr> and </th> are optional
        let rows = render(
            "<table>\n<thead><tr><th>Name<th>Value</thead>\n<tr><td>alpha<td><b>1</td>\n<tr><td>beta<td>22\n</table>\n\nAfter\n",
            40,
        );
        assert_eq!(
            rows,
            [
                "┌───────┬───────┐",
                "│ Name  │ Value │",
                "├───────┼───────┤",
                "│ alpha │ 1     │",
                "├───────┼───────┤",
                "│ beta  │ 22    │",
                "└───────┴───────┘",
                "",
                "After",
            ]
        );
        // Markdown and block tags inside cells become lines of the cell
        let rows = render(
            "<table><tr><td>\n\n## Head\n\ntext\n\n- l1\n\n</td><td><p>a</p><p>b</p></td></tr></table>\n\n- after\n",
            40,
        );
        assert_eq!(
            rows,
            [
                "┌──────┬───┐",
                "│ Head │ a │",
                "│ text │ b │",
                "│ • l1 │   │",
                "└──────┴───┘",
                "",
                "  • after",
            ]
        );
        // nested tables are flattened into the cell; an unclosed table ends with the document
        let rows = render(
            "<table><tr><td>out<table><tr><td>i1</td><td>i2</td></tr></table></td><td>r",
            40,
        );
        assert_eq!(rows[1], "│ out   │ r │");
        assert_eq!(rows[2], "│ i1 i2 │   │");
    }

    #[test]
    fn html_block_spanning_lines() {
        let rows = render(
            "x\n\n<!--\nhidden\n-->\n\n<style>\np{}\n</style>\n\ny\n",
            40,
        );
        assert_eq!(rows, ["x", "", "y"]);
        let rows = render("<pre>\na &amp; <b>b</b>\n    c\n</pre>\n", 40);
        assert!(rows.iter().any(|r| r.starts_with("  a & b ")));
        assert!(rows.iter().any(|r| r.starts_with("      c ")));
        let rows = render(
            "<pre><code class=\"language-rust\">fn f() {}\n</code></pre>\n",
            40,
        );
        assert!(rows[0].trim().is_empty());
        assert!(rows[1].starts_with("  fn f() {}"));
    }

    #[test]
    fn diagrams_without_graphics_stay_code() {
        let rows = render("```stl\nsolid x\nendsolid\n```\n", 40);
        assert!(rows.iter().any(|r| r.contains("solid x")));
    }

    #[test]
    fn tall_images_keep_their_width() {
        let dir = std::env::temp_dir().join(format!("shw-tall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="505"><rect width="300" height="505" fill="red"/></svg>"#;
        std::fs::write(dir.join("p.svg"), svg).unwrap();
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width: 60,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: true,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let md = "<img src=\"p.svg\" width=\"100%\">\n";
        let mut markdown = Markdown::new(md.into(), Base::Dir(dir.clone()));
        let doc = markdown.layout(&o);
        let remote = markdown.layout(&LayoutOpts {
            remote_scroll: true,
            ..o
        });
        assert_eq!(doc.rows.len(), remote.rows.len());
        assert!(remote
            .images
            .iter()
            .all(|im| im.rows <= 4 && im.raster.h == im.rows * 20));
        assert!(doc
            .images
            .iter()
            .flat_map(|im| &im.raster.data)
            .eq(remote.images.iter().flat_map(|im| &im.raster.data)));
        let _ = std::fs::remove_dir_all(&dir);
        // 600x1010 px, rounded to 51 rows (halves away from zero), in strips of 20
        let strips: Vec<_> = doc
            .images
            .iter()
            .map(|im| (im.start, im.cols, im.rows, im.raster.w, im.raster.h))
            .collect();
        assert_eq!(
            strips,
            [
                (0, 60, 20, 600, 400),
                (20, 60, 20, 600, 400),
                (40, 60, 11, 600, 220)
            ]
        );
    }

    #[test]
    fn table_cell_images() {
        let dir = std::env::temp_dir().join(format!("shw-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="50"><rect width="60" height="50" fill="red"/></svg>"#;
        std::fs::write(dir.join("p.svg"), svg).unwrap();
        let theme = Theme::new(true);
        let o = LayoutOpts {
            width: 60,
            fg: Rgb(255, 255, 255),
            cell: (10.0, 20.0),
            theme: &theme,
            text_sizing: false,
            graphics: true,
            offline: true,
            wait: true,
            remote_scroll: false,
            max_img_h: 400.0,
        };
        let md = "| a | b |\n|---|---|\n| ![x](p.svg) | text |\n| cap ![x](p.svg) | ![m](missing.png) |\n";
        let doc = Markdown::new(md.into(), Base::Dir(dir.clone())).layout(&o);
        let _ = std::fs::remove_dir_all(&dir);
        let rows: Vec<String> = (0..doc.rows.len()).map(|i| doc.plain(i)).collect();
        // 60x50 px at 10x20 px cells: 6 columns, 3 rows
        let overlays: Vec<_> = doc.images.iter().filter(|im| im.overlay).collect();
        assert_eq!(overlays.len(), 2);
        assert!(overlays
            .iter()
            .all(|im| (im.cols, im.rows, im.col) == (6, 3, 2)));
        assert_eq!(overlays[0].start, 3);
        assert_eq!(rows[3], "│        │ text │");
        assert_eq!(rows[5], "│        │      │");
        // second row: caption above the picture, alt text for the missing one
        assert_eq!(overlays[1].start, 8);
        assert!(rows[7].starts_with("│ cap    │") && rows[7].contains('m'));
        assert_eq!(rows.len(), 12);
    }

    #[test]
    fn columns_fit() {
        assert_eq!(fit_columns(&[5, 5], 20), vec![5, 5]);
        let w = fit_columns(&[3, 100], 40);
        assert_eq!(w[0], 3);
        assert_eq!(w[1], 37);
    }

    #[test]
    fn link_allowlist() {
        let b = Base::Dir("/repo".into());
        assert!(link_target(&b, "https://example.com").is_some());
        assert!(link_target(&b, "mailto:a@b.c").is_some());
        assert_eq!(
            link_target(&b, "docs/guide.md").as_deref(),
            Some("file:///repo/docs/guide.md")
        );
        for bad in [
            "./setup.command",
            "run.sh",
            "javascript:alert(1)",
            "vscode://x",
            "file:///Applications/X.app",
            "https://x/\x1b]52;c;x\x07",
        ] {
            assert!(link_target(&b, bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn resolves_urls() {
        let b = Base::Url("https://example.com/a/README.md".into());
        assert_eq!(
            resolve(&b, "img/x.png").unwrap(),
            "https://example.com/a/img/x.png"
        );
        assert_eq!(resolve(&b, "/x.png").unwrap(), "https://example.com/x.png");
    }
}
