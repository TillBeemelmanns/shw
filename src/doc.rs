//! A laid-out document: rows of styled text and image slices. Produced by the
//! markdown / code renderers and consumed by the pager or inline printer.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use unicode_width::UnicodeWidthStr;

use crate::raster::{Picture, Raster};
use crate::ui::{spans_width, write_spans, Rgb, Span, Style};

/// The bar left of quotes and alerts.
pub const QUOTE_BAR: &str = "▌";

/// Whitespace at which text may wrap: not the no-break space, which pads
/// inline code.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() && c != '\u{a0}'
}

pub enum Row {
    Text {
        spans: Vec<Span>,
        /// Fill the remainder of the line with this background colour.
        fill: Option<Rgb>,
        /// Text sizing scale (2 = double height, occupies this and the next row).
        scale: u8,
    },
    /// Lower half of a scaled text row.
    Cont,
    Image {
        img: usize,
        row: u32,
        prefix: Vec<Span>,
    },
}

pub struct DocImage {
    pub raster: Arc<Raster>,
    pub cols: u32,
    pub rows: u32,
    /// Column (0-based) where the image starts.
    pub col: u32,
    /// Index of the first row of this image in `Doc::rows`.
    pub start: usize,
    pub id: u32,
    pub sent: bool,
    /// Identifies the picture while `id` changes with each version sent.
    pub key: u32,
    /// Pixels of the version the terminal shows, when streamed (see `stream`).
    pub shown: u64,
    /// When that version was sent.
    pub at: Option<Instant>,
    /// Encoded bytes per pixel, once known.
    pub cost: Option<f64>,
    /// Text represented by the image (headings), used for search.
    pub alt: String,
    /// Drawn over text rows that leave room for it (task list checkbox,
    /// picture in a table cell) instead of on rows of its own.
    pub overlay: bool,
    /// Animation (GIF, WebP, APNG) whose current frame `raster` shows.
    pub anim: Option<Anim>,
}

impl DocImage {
    /// Encoded size per pixel, guessed before the first encoding: photos are
    /// far larger than typeset text and drawings, which have transparency.
    pub fn bytes_per_px(&self) -> f64 {
        self.cost
            .unwrap_or(if self.raster.ch == 3 { 1.5 } else { 0.2 })
    }
}

/// Playback state of an animated picture in a document.
pub struct Anim {
    pub pic: Arc<Picture>,
    /// Size the frames are drawn at (px).
    pub w: u32,
    pub h: u32,
    pub frame: usize,
    /// When the next frame is due; `None` while the picture is not on screen.
    pub due: Option<Instant>,
}

#[derive(Default)]
pub struct Doc {
    pub rows: Vec<Row>,
    pub images: Vec<DocImage>,
    /// Layout width in cells (0 = full terminal width).
    pub width: usize,
    /// Left margin in cells applied when drawing.
    pub margin: u16,
    /// (source byte offset, row) of block starts, both ascending. They keep
    /// the reading position when the document is laid out again.
    anchors: Vec<(usize, usize)>,
    /// Rows that links within the document (`#name`) lead to.
    pub targets: HashMap<String, usize>,
    /// Linked pictures: text has its links in the spans.
    pub image_links: Vec<ImageLink>,
}

/// The cells of a linked picture.
pub struct ImageLink {
    pub rows: Range<usize>,
    pub cols: Range<usize>,
    pub link: Arc<str>,
}

impl Doc {
    pub fn text(&mut self, spans: Vec<Span>) {
        self.rows.push(Row::Text {
            spans,
            fill: None,
            scale: 1,
        });
    }

    pub fn scaled(&mut self, spans: Vec<Span>, scale: u8) {
        self.rows.push(Row::Text {
            spans,
            fill: None,
            scale,
        });
        for _ in 1..scale {
            self.rows.push(Row::Cont);
        }
    }

    pub fn blank(&mut self, prefix: Vec<Span>) {
        self.rows.push(Row::Text {
            spans: prefix,
            fill: None,
            scale: 1,
        });
    }

    pub fn last_is_blank(&self) -> bool {
        match self.rows.last() {
            None => true,
            Some(Row::Text {
                spans, fill: None, ..
            }) => spans
                .iter()
                .all(|s| s.style.bg.is_none() && matches!(s.text.trim(), "" | QUOTE_BAR | "│")),
            _ => false,
        }
    }

    /// Note that the next row starts the block at source byte `offset`.
    pub fn anchor(&mut self, offset: usize) {
        let row = self.rows.len();
        match self.anchors.last() {
            Some(&(o, r)) if offset <= o || row <= r => {}
            _ => self.anchors.push((offset, row)),
        }
    }

    /// Source position of `row`: the block it belongs to and the rows past its start.
    pub fn locate(&self, row: usize) -> Option<(usize, usize)> {
        let i = self.anchors.partition_point(|a| a.1 <= row);
        let (offset, start) = *self.anchors.get(i.checked_sub(1)?)?;
        Some((offset, row - start))
    }

    /// Row of a position returned by `locate` (possibly from another layout).
    pub fn row_of(&self, (offset, delta): (usize, usize)) -> usize {
        let i = self.anchors.partition_point(|a| a.0 < offset);
        let anchor = self.anchors.get(i).or(self.anchors.last());
        anchor.map_or(0, |a| a.1 + delta)
    }

    /// The link at a cell of the document.
    pub fn link_at(&self, row: usize, col: usize) -> Option<Arc<str>> {
        let image = |l: &&ImageLink| l.rows.contains(&row) && l.cols.contains(&col);
        if let Some(l) = self.image_links.iter().find(image) {
            return Some(l.link.clone());
        }
        let Some(Row::Text { spans, scale, .. }) = self.rows.get(row) else {
            return None;
        };
        let mut end = 0;
        let span = spans.iter().find(|s| {
            end += s.width() * *scale as usize;
            col < end
        });
        span?.style.link.clone()
    }

    /// The row a link within the document (`#name`) leads to.
    pub fn target(&self, link: &str) -> Option<usize> {
        let name = percent_decode(link.strip_prefix('#')?);
        let row = self.targets.get(&name);
        row.or_else(|| self.targets.get(&name.to_lowercase()))
            .copied()
    }

    /// Add an image with given cell geometry; `prefix` is drawn left of each
    /// row and `alt` is the text it stands for (used by search).
    pub fn image(
        &mut self,
        raster: Arc<Raster>,
        col: u32,
        cols: u32,
        rows: u32,
        prefix: Vec<Span>,
        alt: String,
    ) {
        let idx = self.images.len();
        let start = self.rows.len();
        self.images.push(DocImage {
            raster,
            cols,
            rows,
            col,
            start,
            id: crate::kitty::next_id(),
            sent: false,
            key: crate::kitty::next_id(),
            shown: 0,
            at: None,
            cost: None,
            alt,
            overlay: false,
            anim: None,
        });
        for r in 0..rows {
            self.rows.push(Row::Image {
                img: idx,
                row: r,
                prefix: prefix.clone(),
            });
        }
    }

    /// Draw an image over the text rows `row..row + rows`, starting at `col`.
    pub fn overlay(&mut self, raster: Arc<Raster>, row: usize, col: u32, cols: u32, rows: u32) {
        self.images.push(DocImage {
            raster,
            cols,
            rows,
            col,
            start: row,
            id: crate::kitty::next_id(),
            sent: false,
            key: crate::kitty::next_id(),
            shown: 0,
            at: None,
            cost: None,
            alt: String::new(),
            overlay: true,
            anim: None,
        });
    }

    /// Play `pic` in the image added last (which shows its first frame).
    pub fn animate(&mut self, pic: Arc<Picture>) {
        if let Some(im) = self.images.last_mut() {
            let (w, h) = (im.raster.w, im.raster.h);
            im.anim = Some(Anim {
                pic,
                w,
                h,
                frame: 0,
                due: None,
            });
        }
    }

    pub fn plain(&self, i: usize) -> String {
        match &self.rows[i] {
            Row::Text { spans, .. } => spans.iter().map(|s| s.text.as_str()).collect(),
            Row::Image { img, row: 0, .. } => self.images[*img].alt.clone(),
            _ => String::new(),
        }
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).filter(|_| b[i] == b'%');
        let byte = hex
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(byte.unwrap_or(b[i]));
        i += if byte.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Render a text row (without cursor positioning).
pub fn render_text(
    out: &mut String,
    spans: &[Span],
    fill: Option<Rgb>,
    scale: u8,
    width: usize,
    hl: Option<(&str, Rgb)>,
    base: Option<(Rgb, Rgb)>,
) {
    write_spans(out, spans, scale, hl, base);
    if let Some(Rgb(r, g, b)) = fill {
        let w = spans_width(spans) * scale as usize;
        if w < width {
            out.push_str(&format!(
                "\x1b[48;2;{r};{g};{b}m{}\x1b[0m",
                " ".repeat(width - w)
            ));
        }
    }
}

fn push_merge(line: &mut Vec<Span>, text: &str, style: &Style) {
    if let Some(last) = line.last_mut() {
        if &last.style == style {
            last.text.push_str(text);
            return;
        }
    }
    line.push(Span::new(text, style.clone()));
}

/// Split text into (token, kind) where kind: 0 = word, 1 = space, 2 = newline.
fn tokenize(s: &str) -> Vec<(&str, u8)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut kind: Option<u8> = None;
    for (i, c) in s.char_indices() {
        let k = if c == '\n' {
            2
        } else if is_space(c) {
            1
        } else {
            0
        };
        match kind {
            Some(prev) if prev == k && k != 2 => {}
            Some(prev) => {
                out.push((&s[start..i], prev));
                start = i;
                kind = Some(k);
            }
            None => {
                start = i;
                kind = Some(k);
            }
        }
    }
    if let Some(k) = kind {
        out.push((&s[start..], k));
    }
    out
}

/// Greedy word wrap over styled spans. `\n` in span text forces a break;
/// no-break spaces come out as normal ones, so that copied text has none.
/// A word may run across spans (`**x**y`, `a<sup>2</sup>`): it is never
/// broken where only the style changes.
pub fn wrap(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    enum Tok<'a> {
        Word(Vec<(&'a str, &'a Style)>),
        Space(&'a Style),
        Newline,
    }
    let mut toks: Vec<Tok> = Vec::new();
    for s in spans {
        for (t, kind) in tokenize(&s.text) {
            match kind {
                2 => toks.push(Tok::Newline),
                1 => toks.push(Tok::Space(&s.style)),
                _ => match toks.last_mut() {
                    Some(Tok::Word(parts)) => parts.push((t, &s.style)),
                    _ => toks.push(Tok::Word(vec![(t, &s.style)])),
                },
            }
        }
    }

    let width = width.max(1);
    let mut lines: Vec<Vec<Span>> = Vec::new();
    let mut line: Vec<Span> = Vec::new();
    let mut w = 0usize;
    let mut pending: Option<&Style> = None;
    for tok in toks {
        match tok {
            Tok::Newline => {
                lines.push(std::mem::take(&mut line));
                w = 0;
                pending = None;
            }
            Tok::Space(st) => {
                if w > 0 {
                    pending = Some(st);
                }
            }
            Tok::Word(parts) => {
                let tw: usize = parts.iter().map(|(t, _)| t.width()).sum();
                let sw = usize::from(pending.is_some());
                if w + sw + tw <= width {
                    if let Some(st) = pending.take() {
                        push_merge(&mut line, " ", st);
                        w += 1;
                    }
                    for (t, st) in parts {
                        push_merge(&mut line, t, st);
                    }
                    w += tw;
                } else if tw <= width {
                    if !line.is_empty() {
                        lines.push(std::mem::take(&mut line));
                    }
                    pending = None;
                    for (t, st) in parts {
                        push_merge(&mut line, t, st);
                    }
                    w = tw;
                } else {
                    // Hard-split an overlong word.
                    if let Some(st) = pending.take() {
                        if w + 1 < width {
                            push_merge(&mut line, " ", st);
                            w += 1;
                        }
                    }
                    for (t, st) in parts {
                        for ch in t.chars() {
                            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                            if w + cw > width && w > 0 {
                                lines.push(std::mem::take(&mut line));
                                w = 0;
                            }
                            let mut b = [0u8; 4];
                            push_merge(&mut line, ch.encode_utf8(&mut b), st);
                            w += cw;
                        }
                    }
                }
            }
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    for s in lines.iter_mut().flatten() {
        if s.text.contains('\u{a0}') {
            s.text = s.text.replace('\u{a0}', " ");
        }
    }
    lines
}

/// Hard-wrap a line by display width without word boundaries (for code).
pub fn hard_wrap(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    let mut lines = vec![Vec::new()];
    let mut w = 0;
    for s in spans {
        for ch in s.text.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if w + cw > width && w > 0 {
                lines.push(Vec::new());
                w = 0;
            }
            let mut b = [0u8; 4];
            push_merge(lines.last_mut().unwrap(), ch.encode_utf8(&mut b), &s.style);
            w += cw;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Vec<Span>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect())
            .collect()
    }

    #[test]
    fn wraps_words() {
        let spans = vec![Span::plain("the quick brown fox jumps")];
        assert_eq!(
            text(&wrap(&spans, 10)),
            vec!["the quick", "brown fox", "jumps"]
        );
        let spans = vec![Span::plain("abcdefghijkl")];
        assert_eq!(text(&wrap(&spans, 5)), vec!["abcde", "fghij", "kl"]);
        let spans = vec![Span::plain("a\nb")];
        assert_eq!(text(&wrap(&spans, 5)), vec!["a", "b"]);
        // a word made of several spans moves to the next line whole
        let bold = Style {
            bold: true,
            ..Default::default()
        };
        let spans = vec![
            Span::plain("one Leibe"),
            Span::new("²", bold),
            Span::plain(", two"),
        ];
        assert_eq!(text(&wrap(&spans, 8)), vec!["one", "Leibe²,", "two"]);
    }

    #[test]
    fn anchors_keep_position() {
        let mut a = Doc::default();
        for (offset, rows) in [(0, 3), (40, 5), (90, 2)] {
            a.anchor(offset);
            (0..rows).for_each(|_| a.text(Vec::new()));
        }
        assert_eq!(a.locate(4), Some((40, 1)));
        // the same document with two more rows in the first block
        let mut b = Doc::default();
        for (offset, rows) in [(0, 5), (40, 5), (90, 2)] {
            b.anchor(offset);
            (0..rows).for_each(|_| b.text(Vec::new()));
        }
        assert_eq!(b.row_of((40, 1)), 6);
        assert_eq!(Doc::default().locate(0), None);
    }

    #[test]
    fn keeps_styles() {
        let bold = Style {
            bold: true,
            ..Default::default()
        };
        let spans = vec![
            Span::plain("hello "),
            Span::new("bold", bold.clone()),
            Span::plain(" end"),
        ];
        let l = wrap(&spans, 80);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0][1].text, "bold");
        assert!(l[0][1].style.bold);
    }
}
