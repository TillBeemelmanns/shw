//! Scrollable document viewer (markdown, code, text) with inline images,
//! search and mouse wheel scrolling; plus the non-interactive printer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};

use crate::app::{doc_mouse, is_quit, pos_label, read_events, Ctx, Nav, CHROME_ROWS, MOUSE_TO_APP};
use crate::doc::{render_text, Doc, DocImage, Row};
use crate::kitty::placeholder_row;
use crate::stream::Streamer;
use crate::term::WinSize;
use crate::ui::{
    help_screen, hint_bar, set_theme_override, status_bar, theme_override, write_spans, Span,
    Style, Theme,
};

pub trait Source {
    fn layout(&mut self, ctx: &Ctx, ws: WinSize) -> Doc;
    /// True if content loaded in the background has arrived since the last
    /// layout: the document should be laid out again.
    fn poll(&mut self) -> bool {
        false
    }
    /// Number of things still loading in the background.
    fn loading(&self) -> usize {
        0
    }
    fn badge(&self) -> &str;
    fn title(&self) -> String;
    /// The local file behind the document, if it can be edited with `e`.
    fn path(&self) -> Option<&std::path::Path> {
        None
    }
    /// Read the file again after it was edited.
    fn reload(&mut self) -> Result<()> {
        Ok(())
    }
}

const HELP: &[(&str, &str)] = &[
    ("j / k / ↓ / ↑", "scroll line"),
    ("two fingers / wheel", "scroll"),
    (
        "mouse drag",
        "select text (Shift+drag in tmux; copy with ⌘C / Ctrl+Shift+C)",
    ),
    ("click a link", "follow it (⌘/Ctrl+click outside tmux)"),
    ("Backspace", "back to where a link was followed"),
    ("space / b", "page down / up"),
    ("d / u", "half page down / up"),
    ("g / G", "top / bottom"),
    ("/", "search"),
    ("n / N", "next / previous match"),
    ("t", "toggle dark / bright theme"),
    ("e", "edit in $VISUAL / $EDITOR (markdown files)"),
    ("Tab / S-Tab", "next / previous file"),
    ("q / Esc", "quit"),
];

const HINTS: &[(&str, &str)] = &[
    ("j/k", "scroll"),
    ("space/b", "page"),
    ("d/u", "½ page"),
    ("g/G", "top/end"),
    ("/", "search"),
    ("n/N", "match"),
    ("t", "theme"),
    ("Tab", "next file"),
];
/// Longest time a change waits for a congested connection.
const MAX_HOLD: Duration = Duration::from_millis(300);
const EDIT_HINT: (&str, &str) = ("e", "edit");

/// Free every image the terminal holds for this document.
fn free_images(ctx: &Ctx, doc: &mut Doc, st: &mut State, out: &mut Vec<u8>) {
    if let Some(s) = &mut st.stream {
        s.clear(ctx, doc, out);
        return;
    }
    for im in &mut doc.images {
        if im.sent {
            ctx.kitty.delete(out, im.id);
            im.sent = false;
        }
    }
}

/// Transmit the image data unless the terminal already has it.
fn send_image(ctx: &Ctx, out: &mut Vec<u8>, im: &mut DocImage) {
    if im.sent {
        return;
    }
    let control = if ctx.kitty.placeholders {
        format!("a=T,U=1,i={},c={},r={}", im.id, im.cols, im.rows)
    } else {
        format!("a=t,i={}", im.id)
    };
    ctx.kitty
        .transmit_frame(out, &im.raster, &control, im.anim.is_some());
    im.sent = true;
}

/// Place the image from its row `row` on at screen row `r` (0-based) of a
/// view with left margin `m`, cropped to the `room` rows left on screen.
fn place_image(
    ctx: &Ctx,
    out: &mut Vec<u8>,
    im: &DocImage,
    (r, m): (usize, usize),
    row: u32,
    room: usize,
    ch: f64,
) {
    let col = im.col as usize + m + 1;
    let vis_rows = (im.rows - row).min(room as u32);
    let y = ((row as f64 * ch).round() as u32).min(im.raster.h.saturating_sub(1));
    let y_end = (((row + vis_rows) as f64) * ch)
        .round()
        .min(im.raster.h as f64) as u32;
    let h = y_end.saturating_sub(y).max(1);
    // same placement id: the terminal moves/re-crops the existing placement
    let s = format!(
        "\x1b[{};{col}H\x1b_Ga=p,i={},p=1,x=0,y={y},w={},h={h},C=1,q=2\x1b\\",
        r + 1,
        im.id,
        im.raster.w
    );
    if ctx.kitty.tmux {
        out.extend_from_slice(crate::kitty::tmux_wrap_arrow(&s).as_bytes());
    } else {
        out.extend_from_slice(s.as_bytes());
    }
}

/// Append row `row` of an image as placeholder cells. Until the picture has
/// arrived, its text (headings) or a blank area stands in for it.
fn image_cells(ctx: &Ctx, line: &mut String, im: &DocImage, row: u32, m: usize) {
    line.push_str(&format!("\x1b[{}G", im.col as usize + m + 1));
    if im.sent {
        // Transparent pixels show the cells' background: paint the page
        // colour of a theme that differs from the terminal's, or they show
        // the terminal's own background (e.g. black under a bright page).
        if let Some((_, bg)) = ctx.theme.page {
            line.push_str(&format!("\x1b[48;2;{};{};{}m", bg.0, bg.1, bg.2));
        }
        line.push_str(&placeholder_row(im.id, row, im.cols));
        line.push_str("\x1b[0m");
        return;
    }
    let style = |bg| Style {
        bold: true,
        bg,
        ..Default::default()
    };
    let span = if !im.alt.is_empty() && row == im.rows / 2 {
        Span::new(crate::ui::truncate(&im.alt, im.cols as usize), style(None))
    } else if im.alt.is_empty() && im.raster.ch == 3 && !im.overlay {
        let area = " ".repeat(im.cols as usize);
        Span::new(area, style(Some(ctx.theme.bar_bg)))
    } else {
        return;
    };
    write_spans(line, &[span], 1, None, ctx.theme.page);
}

/// When the next frame of an animated picture on screen is due (now for one
/// that just appeared and still needs its timing started).
fn next_frame_due(doc: &Doc, streamed: bool) -> Option<Instant> {
    let now = Instant::now();
    doc.images
        .iter()
        .filter(|im| im.sent && !(streamed && im.shown == 0))
        .filter_map(|im| Some(im.anim.as_ref()?.due.unwrap_or(now)))
        .min()
}

/// Step the animated pictures on screen whose next frame is due: the new
/// frame replaces the image with the next draw. Pictures that are not shown
/// pause and start their timing afresh when they appear again. Returns true
/// if a frame changed.
fn advance_animations(ctx: &Ctx, doc: &mut Doc, st: &mut State) -> bool {
    let now = Instant::now();
    let mut changed = false;
    for im in &mut doc.images {
        let Some(a) = &mut im.anim else {
            continue;
        };
        // a streamed frame has to arrive before the next one
        if !im.sent || (st.stream.is_some() && im.shown == 0) {
            a.due = None;
            continue;
        }
        let delay = |a: &crate::doc::Anim| a.pic.frames[a.frame].delay;
        let Some(due) = a.due.filter(|&d| d <= now) else {
            if a.due.is_none() {
                a.due = Some(now + delay(a));
            }
            continue;
        };
        a.frame = (a.frame + 1) % a.pic.frames.len();
        // do not race to catch up after a stall
        a.due = Some(due.max(now - Duration::from_millis(200)) + delay(a));
        im.raster = Arc::new(a.pic.render_frame(a.frame, a.w, a.h));
        if st.stream.is_some() {
            // stays until the new frame has been sent
            im.shown = 0;
            continue;
        }
        ctx.kitty.delete(&mut st.stale, im.id);
        im.sent = false;
        changed = true;
    }
    changed
}

/// Carry static uploads through background image arrivals and resizes, for
/// the pictures on screen or, when they are streamed, all of them.
/// Match the actual pixels as well as the cell geometry. The Markdown
/// renderer shares whole rasters but rebuilds strips on each layout.
fn reuse_uploads(old: &mut Doc, new: &mut Doc, rows: std::ops::Range<usize>) {
    for im in new.images.iter_mut().filter(|im| {
        im.anim.is_none() && im.start < rows.end && im.start + im.rows as usize > rows.start
    }) {
        if let Some(prev) = old.images.iter_mut().find(|p| {
            p.key != 0
                && (p.sent || rows.end == usize::MAX)
                && p.anim.is_none()
                && (p.cols, p.rows) == (im.cols, im.rows)
                && (Arc::ptr_eq(&p.raster, &im.raster)
                    || (p.raster.w == im.raster.w
                        && p.raster.h == im.raster.h
                        && p.raster.ch == im.raster.ch
                        && p.raster.data == im.raster.data))
        }) {
            (im.id, im.key, im.sent) = (prev.id, prev.key, prev.sent);
            (im.shown, im.at, im.cost) = (prev.shown, prev.at, prev.cost);
            (prev.sent, prev.key) = (false, 0);
        }
    }
}

/// Keep the reading position and free superseded uploads with the next draw.
fn relayout(ctx: &Ctx, src: &mut dyn Source, doc: &mut Doc, st: &mut State, ws: WinSize) {
    let position = doc.locate(st.top);
    let fraction = st.top as f64 / doc.rows.len().max(1) as f64;
    let mut next = src.layout(ctx, ws);
    let view = ws.rows.saturating_sub(CHROME_ROWS).max(1) as usize;
    st.top = match position {
        Some(p) => next.row_of(p),
        None => (fraction * next.rows.len() as f64) as usize,
    }
    .min(next.rows.len().saturating_sub(view));
    if let Some(s) = &mut st.stream {
        reuse_uploads(doc, &mut next, 0..usize::MAX);
        for im in doc.images.iter().filter(|im| im.sent) {
            s.retire(im.id);
        }
        *doc = next;
        return;
    }
    if ctx.kitty.network && ctx.kitty.inline() {
        reuse_uploads(doc, &mut next, st.top..st.top + view);
    }
    let mut out = std::mem::take(&mut st.stale);
    free_images(ctx, doc, st, &mut out);
    st.stale = out;
    *doc = next;
}

/// What the screen shows, so that a draw sends only what changed.
#[derive(Default)]
struct Shown {
    /// First document row on screen.
    top: usize,
    /// The rows as they were written; `None` if unknown.
    rows: Vec<Option<String>>,
    /// How rows were cleared: changes with the page colour.
    clear: String,
    status: String,
    hints: String,
    /// It has pictures placed over the cells or double-height text, which
    /// can't be scrolled and redrawn row by row.
    fixed: bool,
}

struct State {
    top: usize,
    shown: Shown,
    /// Sends the pictures in the background (over ssh).
    stream: Option<Streamer>,
    search: Option<String>,
    input: Option<String>,
    message: Option<String>,
    help: bool,
    /// Escape sequences that free the images of a replaced layout.
    stale: Vec<u8>,
    /// Screen cell (column, row) where the mouse button went down.
    pressed: Option<(u16, u16)>,
    /// Positions from which links within the document were followed.
    back: Vec<(usize, usize)>,
}

/// Follow a link that was clicked.
fn follow(ctx: &Ctx, doc: &Doc, st: &mut State, link: &str) {
    if link.starts_with('#') {
        match doc.target(link) {
            Some(row) => {
                st.back.extend(doc.locate(st.top));
                st.top = row;
            }
            None => st.message = Some(format!("no section {link}")),
        }
    } else if ctx.env.ssh {
        // a browser would open on the remote machine
        st.message = Some(format!("{link}  (Shift+⌘/Ctrl+click opens it)"));
    } else {
        st.message = Some(match crate::app::open_link(link) {
            Ok(()) => format!("opening {link}"),
            Err(e) => format!("cannot open {link}: {e}"),
        });
    }
}

pub fn run(ctx: &Ctx, src: &mut dyn Source, pos: (usize, usize)) -> Result<Nav> {
    // Local copy so the theme can be toggled; the choice persists across files.
    let mut ctx = ctx.clone();
    if let Some(dark) = theme_override() {
        ctx.theme = Theme::for_bg(dark, ctx.caps.dark);
    }
    // Over ssh, pictures can only be sent in the background with placeholders.
    if ctx.kitty.network && ctx.kitty.inline() && ctx.caps.placeholders {
        ctx.kitty.placeholders = true;
    }
    let ctx = &mut ctx;
    // Native text selection: the terminal handles the mouse in documents
    // (except the wheel inside tmux, see `doc_mouse`).
    ctx.write(doc_mouse(ctx));
    let mut ws = ctx.size();
    let mut doc = src.layout(ctx, ws);
    let mut first_draw = true;
    let mut st = State {
        top: 0,
        shown: Shown::default(),
        stream: Streamer::new(ctx),
        search: None,
        input: None,
        message: None,
        help: false,
        stale: Vec::new(),
        pressed: None,
        back: Vec::new(),
    };
    let mut dirty = true;
    let mut drawn = Instant::now();
    let nav = loop {
        let view = ws.rows.saturating_sub(CHROME_ROWS).max(1) as usize;
        let max_top = doc.rows.len().saturating_sub(view);
        st.top = st.top.min(max_top);
        // On a congested connection, skip states instead of queueing them.
        let held = dirty
            && !first_draw
            && drawn.elapsed() < MAX_HOLD
            && st.stream.as_mut().is_some_and(Streamer::congested);
        if dirty && !held {
            if let Some(s) = st.stream.as_mut().filter(|_| st.top != st.shown.top) {
                s.scrolled();
            }
            draw(ctx, &mut doc, &mut st, ws, src, pos);
            drawn = Instant::now();
            if std::mem::take(&mut first_draw) {
                crate::app::trace("first frame drawn");
            }
            dirty = false;
        }
        // while pictures load in the background, look for them regularly
        let mut timeout = match src.loading() {
            0 => Duration::from_secs(3600),
            _ => Duration::from_millis(40),
        };
        if held {
            timeout = Duration::from_millis(5);
        } else if let Some(s) = st.stream.as_mut().filter(|_| !st.help) {
            dirty |= s.step(ctx, &mut doc, st.top, view);
            if dirty {
                timeout = Duration::ZERO;
            } else if let Some(t) = s.timeout() {
                timeout = timeout.min(t);
            }
        }
        if let Some(due) = next_frame_due(&doc, st.stream.is_some()) {
            timeout = timeout.min(due.saturating_duration_since(Instant::now()));
        }
        let evs = read_events(timeout)?;
        if advance_animations(ctx, &mut doc, &mut st) {
            dirty = true;
        }
        if src.poll() {
            relayout(ctx, src, &mut doc, &mut st, ws);
            dirty = true;
        }
        let mut nav = None;
        for ev in evs {
            // A diagonal swipe may end with a horizontal event. It must not
            // discard an earlier vertical scroll or a pending image redraw.
            let was_dirty = dirty;
            dirty = true;
            if let Some(input) = &mut st.input {
                if let Event::Key(k) = &ev {
                    match k.code {
                        KeyCode::Esc => st.input = None,
                        KeyCode::Enter => {
                            let q = st.input.take().unwrap_or_default();
                            if !q.is_empty() {
                                st.search = Some(q);
                                find(&doc, &mut st, true, true);
                            }
                        }
                        KeyCode::Backspace => {
                            input.pop();
                        }
                        KeyCode::Char(c) => input.push(c),
                        _ => {}
                    }
                }
                continue;
            }
            if st.help {
                if let Event::Key(_) = ev {
                    st.help = false;
                }
                continue;
            }
            st.message = None;
            match ev {
                Event::Resize(..) => {
                    st.shown = Shown::default();
                    ws = ctx.size();
                    relayout(ctx, src, &mut doc, &mut st, ws);
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollDown => st.top = (st.top + 1).min(max_top),
                    MouseEventKind::ScrollUp => st.top = st.top.saturating_sub(1),
                    MouseEventKind::Down(MouseButton::Left) => {
                        st.pressed = Some((m.column, m.row));
                        dirty = was_dirty;
                    }
                    MouseEventKind::Up(_) => {
                        let click = st.pressed.take() == Some((m.column, m.row));
                        let (row, col) = (m.row as usize, m.column.checked_sub(doc.margin));
                        let link = col
                            .filter(|_| click && row < view)
                            .and_then(|col| doc.link_at(st.top + row, col as usize));
                        if let Some(link) = link {
                            follow(ctx, &doc, &mut st, &link);
                        }
                    }
                    _ => dirty = was_dirty,
                },
                Event::Key(k) => {
                    if is_quit(&ev) {
                        if k.code == KeyCode::Esc && st.search.is_some() {
                            st.search = None;
                            continue;
                        }
                        nav = Some(Nav::Quit);
                        break;
                    }
                    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                    match k.code {
                        KeyCode::Char('j') | KeyCode::Down | KeyCode::Enter => {
                            st.top = (st.top + 1).min(max_top)
                        }
                        KeyCode::Char('k') | KeyCode::Up => st.top = st.top.saturating_sub(1),
                        KeyCode::Char('d') if ctrl => st.top = (st.top + view / 2).min(max_top),
                        KeyCode::Char('u') if ctrl => st.top = st.top.saturating_sub(view / 2),
                        KeyCode::Char('f') if ctrl => st.top = (st.top + view).min(max_top),
                        KeyCode::Char('b') if ctrl => st.top = st.top.saturating_sub(view),
                        KeyCode::Char('d') => st.top = (st.top + view / 2).min(max_top),
                        KeyCode::Char('u') => st.top = st.top.saturating_sub(view / 2),
                        KeyCode::Char(' ') | KeyCode::PageDown | KeyCode::Char('f') => {
                            st.top = (st.top + view.saturating_sub(1)).min(max_top)
                        }
                        KeyCode::Char('b') | KeyCode::PageUp => {
                            st.top = st.top.saturating_sub(view.saturating_sub(1))
                        }
                        KeyCode::Backspace => {
                            if let Some(p) = st.back.pop() {
                                st.top = doc.row_of(p).min(max_top);
                            }
                        }
                        KeyCode::Char('g') | KeyCode::Home => st.top = 0,
                        KeyCode::Char('G') | KeyCode::End => st.top = max_top,
                        KeyCode::Char('/') => st.input = Some(String::new()),
                        KeyCode::Char('n') => find(&doc, &mut st, true, false),
                        KeyCode::Char('N') => find(&doc, &mut st, false, false),
                        KeyCode::Char('?') => st.help = true,
                        KeyCode::Char('t') => {
                            let dark = !ctx.theme.dark;
                            set_theme_override(dark);
                            ctx.theme = Theme::for_bg(dark, ctx.caps.dark);
                            relayout(ctx, src, &mut doc, &mut st, ws);
                            st.message = Some(if dark {
                                "dark theme".into()
                            } else {
                                "bright theme".into()
                            });
                        }
                        KeyCode::Char('e') => {
                            st.message = Some(edit(ctx, src, &mut doc, &mut st));
                            ws = ctx.size();
                            relayout(ctx, src, &mut doc, &mut st, ws);
                        }
                        KeyCode::Tab | KeyCode::Char(']') => {
                            nav = Some(Nav::Next);
                            break;
                        }
                        KeyCode::BackTab | KeyCode::Char('[') => {
                            nav = Some(Nav::Prev);
                            break;
                        }
                        _ => dirty = was_dirty,
                    }
                }
                _ => dirty = was_dirty,
            }
        }
        if let Some(n) = nav {
            break n;
        }
    };
    let mut out = std::mem::take(&mut st.stale);
    free_images(ctx, &mut doc, &mut st, &mut out);
    if nav == Nav::Quit {
        out.extend_from_slice(b"\x1b[0m\x1b[2J");
    } else {
        // stays on screen until the next file has been drawn over it
        crate::app::retire(&out);
        out.clear();
    }
    out.extend_from_slice(MOUSE_TO_APP);
    ctx.write(&out);
    Ok(nav)
}

/// Open the document's file in the user's editor and reload it afterwards.
/// Returns the message for the status line.
fn edit(ctx: &Ctx, src: &mut dyn Source, doc: &mut Doc, st: &mut State) -> String {
    let Some(path) = src.path().map(|p| p.to_path_buf()) else {
        return "only local files can be edited".into();
    };
    // Free the images first: the editor usually takes the alternate screen
    // too, and the pictures would stay on top of it.
    let mut out = std::mem::take(&mut st.stale);
    free_images(ctx, doc, st, &mut out);
    st.shown = Shown::default();
    out.extend_from_slice(b"\x1b[0m\x1b[2J");
    out.extend_from_slice(MOUSE_TO_APP);
    ctx.write(&out);
    let result = crate::app::edit_file(&path);
    // Entering the screen again turned app mouse mode on; documents leave
    // the mouse to the terminal (native selection).
    ctx.write(doc_mouse(ctx));
    match result {
        Ok(status) if status.success() => match src.reload() {
            Ok(()) => "reloaded".into(),
            Err(e) => format!("cannot reload: {e:#}"),
        },
        Ok(status) => format!("{} exited with {status}", crate::app::editor()),
        Err(e) => format!("cannot start {}: {e:#}", crate::app::editor()),
    }
}

fn find(doc: &Doc, st: &mut State, forward: bool, include_current: bool) {
    let Some(q) = st.search.clone().map(|q| q.to_ascii_lowercase()) else {
        return;
    };
    let n = doc.rows.len();
    if n == 0 {
        return;
    }
    let start = if include_current {
        st.top
    } else if forward {
        st.top + 1
    } else {
        st.top + n - 1
    };
    for k in 0..n {
        let i = if forward {
            (start + k) % n
        } else {
            (start + n - k % n) % n
        };
        if doc.plain(i).to_ascii_lowercase().contains(&q) {
            st.top = i;
            return;
        }
    }
    st.message = Some(format!("Pattern not found: {q}"));
}

fn draw(
    ctx: &Ctx,
    doc: &mut Doc,
    st: &mut State,
    ws: WinSize,
    src: &dyn Source,
    pos: (usize, usize),
) {
    let t = &ctx.theme;
    let (_, ch) = ws.cell();
    let view = ws.rows.saturating_sub(CHROME_ROWS).max(1) as usize;
    let width = if doc.width > 0 {
        doc.width
    } else {
        ws.cols as usize
    };
    let m = doc.margin as usize;
    let page = t.page;
    let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(b"\x1b[?2026h\x1b[0m");
    out.append(&mut st.stale);
    if st.help {
        // the help screen clears the display: drop images, they are re-sent afterwards
        free_images(ctx, doc, st, &mut out);
        st.shown = Shown::default();
        out.extend_from_slice(
            help_screen(t, ws.cols, ws.rows, "shw — document viewer", HELP).as_bytes(),
        );
        out.extend_from_slice(b"\x1b[?2026l");
        ctx.write(&out);
        return;
    }

    let cells = ctx.kitty.placeholders;
    let (top, bottom) = (st.top, st.top + view);
    let on_screen = |im: &DocImage| im.start < bottom && im.start + im.rows as usize > top;
    if st.stream.is_none() {
        // Direct placements must be deleted when hidden (Ghostty can free
        // their data).
        for im in &mut doc.images {
            if im.sent && !on_screen(im) {
                ctx.kitty.delete(&mut out, im.id);
                im.sent = false;
            }
        }
        // Upload pictures before changing anything, so the screen is not left
        // empty while their pixels are on the way.
        for im in doc.images.iter_mut().filter(|im| on_screen(im)) {
            send_image(ctx, &mut out, im);
        }
    }

    let clear = match page {
        Some((fg, bg)) => format!(
            "\x1b[38;2;{};{};{};48;2;{};{};{}m\x1b[2K",
            fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
        ),
        None => "\x1b[2K".to_string(),
    };

    // Compose the rows, without their position on screen.
    let hl = st.search.as_deref().map(|q| (q, t.search_bg));
    let mut fixed = false;
    let mut placed: Vec<(usize, usize, u32)> = Vec::new(); // image, screen row, its row
    let mut rows: Vec<String> = vec![String::new(); view];
    for (r, line) in rows.iter_mut().enumerate() {
        let i = top + r;
        line.push_str(&format!("\x1b[{}G", m + 1));
        match doc.rows.get(i) {
            Some(Row::Text { spans, fill, scale }) => {
                fixed |= *scale > 1;
                if *scale == 1 || r + 1 < view {
                    render_text(line, spans, *fill, *scale, width, hl, page);
                }
            }
            Some(Row::Image { img, row, prefix }) => {
                write_spans(line, prefix, 1, None, page);
                if cells {
                    image_cells(ctx, line, &doc.images[*img], *row, m);
                    continue;
                }
                // blank linked cells below the picture, for the terminal
                for l in doc.image_links.iter().filter(|l| l.rows.contains(&i)) {
                    line.push_str(&format!("\x1b[{}G", m + l.cols.start + 1));
                    let style = Style {
                        link: Some(l.link.clone()),
                        ..Default::default()
                    };
                    let blank = Span::new(" ".repeat(l.cols.len()), style);
                    write_spans(line, &[blank], 1, None, page);
                }
                if i == doc.images[*img].start.max(top) {
                    placed.push((*img, r, *row));
                }
            }
            Some(Row::Cont) => fixed = true,
            None => {}
        }
    }
    // Overlays (checkboxes, pictures in table cells) are drawn over their text rows.
    for (n, im) in doc.images.iter().enumerate() {
        if !im.overlay || !on_screen(im) {
            continue;
        }
        let first = im.start.max(top);
        if cells {
            for i in first..bottom.min(im.start + im.rows as usize) {
                image_cells(ctx, &mut rows[i - top], im, (i - im.start) as u32, m);
            }
        } else {
            placed.push((n, first - top, (first - im.start) as u32));
        }
    }
    fixed |= !placed.is_empty();

    let shown = &mut st.shown;
    if shown.clear != clear {
        shown.rows.clear();
    }
    if fixed || shown.fixed || shown.rows.len() != view {
        // Clear the text area line by line (never ED 2: some terminals drop
        // image data on a full clear), all of it before drawing so that
        // double-height text is not erased by the next line's clear.
        for r in 0..view {
            out.extend_from_slice(format!("\x1b[{};1H{clear}", r + 1).as_bytes());
        }
        for (r, line) in rows.iter().enumerate() {
            out.extend_from_slice(format!("\x1b[0m\x1b[{};1H{line}", r + 1).as_bytes());
        }
        for (n, r, row) in placed {
            place_image(ctx, &mut out, &doc.images[n], (r, m), row, view - r, ch);
        }
    } else {
        scroll_shown(&mut out, shown, top, view);
        for (r, line) in rows.iter().enumerate() {
            if shown.rows[r].as_ref() != Some(line) {
                out.extend_from_slice(format!("\x1b[{};1H{clear}\x1b[0m{line}", r + 1).as_bytes());
            }
        }
    }
    shown.clear = clear;
    shown.top = top;
    shown.fixed = fixed;
    shown.rows = rows.into_iter().map(Some).collect();

    // status bar
    let total = doc.rows.len();
    let pct = if total <= view {
        100
    } else {
        ((st.top + view).min(total) * 100) / total
    };
    let left = if let Some(inp) = &st.input {
        format!("/{inp}█")
    } else if let Some(m) = &st.message {
        m.clone()
    } else {
        format!("{}{}", src.title(), pos_label(pos))
    };
    let loading = match src.loading() {
        0 => String::new(),
        n => format!("loading {n} image{}…  ", if n == 1 { "" } else { "s" }),
    };
    let right = format!(
        "{loading}{}/{}  {pct}%",
        (st.top + 1).min(total.max(1)),
        total
    );
    let status = status_bar(t, ws.rows - 1, ws.cols, src.badge(), &left, &right);
    if status != st.shown.status {
        out.extend_from_slice(status.as_bytes());
        st.shown.status = status;
    }
    let mut hints: Vec<(&str, &str)> = HINTS.to_vec();
    if src.path().is_some() {
        hints.insert(hints.len() - 1, EDIT_HINT);
    }
    let hints = hint_bar(t, ws.rows, ws.cols, &hints);
    if hints != st.shown.hints {
        out.extend_from_slice(hints.as_bytes());
        st.shown.hints = hints;
    }
    crate::app::replace_previous(ctx, &mut out);
    out.extend_from_slice(b"\x1b[?2026l");
    ctx.write(&out);
    if let Some(s) = &mut st.stream {
        s.wrote(out.len());
    }
}

/// Let the terminal move the rows that stay on screen when it now starts at
/// document row `top`.
fn scroll_shown(out: &mut Vec<u8>, shown: &mut Shown, top: usize, view: usize) {
    let by = top.abs_diff(shown.top);
    if by == 0 || by >= view {
        return;
    }
    let up = top > shown.top;
    let op = if up { 'S' } else { 'T' };
    out.extend_from_slice(format!("\x1b[1;{view}r\x1b[{by}{op}\x1b[r").as_bytes());
    if up {
        shown.rows.rotate_left(by);
        shown.rows[view - by..].fill(None);
    } else {
        shown.rows.rotate_right(by);
        shown.rows[..by].fill(None);
    }
}

/// Print a document to stdout in the normal screen flow (no alternate screen).
pub fn print_doc(ctx: &Ctx, doc: &mut Doc, width: usize) {
    let mut out: Vec<u8> = Vec::new();
    let mut line = String::new();
    let mut i = 0;
    let width = if doc.width > 0 { doc.width } else { width };
    while i < doc.rows.len() {
        line.clear();
        match &doc.rows[i] {
            Row::Text { spans, fill, scale } => {
                render_text(&mut line, spans, *fill, *scale, width, None, None);
                out.extend_from_slice(line.as_bytes());
                // overlays: placeholder cells row by row; otherwise the image is
                // drawn from its last row, once the rows it covers exist
                let over = |im: &&mut DocImage| {
                    im.overlay && (im.start..im.start + im.rows as usize).contains(&i)
                };
                for im in doc.images.iter_mut().filter(over) {
                    let row = (i - im.start) as u32;
                    out.extend_from_slice(format!("\x1b[{}G", im.col + 1).as_bytes());
                    if ctx.kitty.placeholders {
                        send_image(ctx, &mut out, im);
                        out.extend_from_slice(placeholder_row(im.id, row, im.cols).as_bytes());
                    } else if row + 1 == im.rows {
                        if row > 0 {
                            out.extend_from_slice(format!("\x1b[{row}A").as_bytes());
                        }
                        ctx.kitty
                            .transmit(&mut out, &im.raster, &format!("a=T,i={},C=1", im.id));
                        if row > 0 {
                            out.extend_from_slice(format!("\x1b[{row}B").as_bytes());
                        }
                        im.sent = true;
                    }
                }
                out.push(b'\n');
            }
            Row::Cont => out.push(b'\n'),
            Row::Image { img, prefix, .. } => {
                let im = &mut doc.images[*img];
                let prefix = prefix.clone();
                if ctx.kitty.placeholders {
                    ctx.kitty.transmit(
                        &mut out,
                        &im.raster,
                        &format!("a=T,U=1,i={},c={},r={}", im.id, im.cols, im.rows),
                    );
                    for r in 0..im.rows {
                        line.clear();
                        write_spans(&mut line, &prefix, 1, None, None);
                        line.push_str(&format!(
                            "\x1b[{}G{}\n",
                            im.col + 1,
                            placeholder_row(im.id, r, im.cols)
                        ));
                        out.extend_from_slice(line.as_bytes());
                    }
                } else {
                    // Reserve the rows first (scrolling if needed), then go back up and draw.
                    for _ in 0..im.rows {
                        line.clear();
                        write_spans(&mut line, &prefix, 1, None, None);
                        line.push('\n');
                        out.extend_from_slice(line.as_bytes());
                    }
                    out.extend_from_slice(
                        format!("\x1b[{}A\x1b[{}G", im.rows, im.col + 1).as_bytes(),
                    );
                    ctx.kitty
                        .transmit(&mut out, &im.raster, &format!("a=T,i={},C=1", im.id));
                    out.extend_from_slice(format!("\x1b[{}B\r", im.rows).as_bytes());
                }
                im.sent = true;
                i += im.rows as usize;
                continue;
            }
        }
        i += 1;
    }
    ctx.write(&out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::Raster;

    fn add_image(doc: &mut Doc, value: u8, cols: u32) {
        let raster = Arc::new(Raster {
            w: 2,
            h: 1,
            ch: 3,
            data: vec![value; 6],
        });
        doc.image(raster, 0, cols, 1, Vec::new(), String::new());
    }

    #[test]
    fn scrolling_keeps_the_rows_on_screen() {
        let row = |s: &str| Some(s.to_string());
        let mut shown = Shown {
            top: 5,
            rows: vec![row("a"), row("b"), row("c")],
            ..Default::default()
        };
        let mut out = Vec::new();
        scroll_shown(&mut out, &mut shown, 6, 3);
        assert_eq!(out, b"\x1b[1;3r\x1b[1S\x1b[r");
        assert_eq!(shown.rows, [row("b"), row("c"), None]);
        shown.top = 6;
        scroll_shown(&mut out, &mut shown, 4, 3);
        assert_eq!(shown.rows, [None, None, row("b")]);
        // nothing in common
        out.clear();
        shown.top = 4;
        scroll_shown(&mut out, &mut shown, 9, 3);
        assert!(out.is_empty());
    }

    #[test]
    fn relayout_reuses_matching_visible_upload_only_once() {
        let mut old = Doc::default();
        add_image(&mut old, 1, 2);
        add_image(&mut old, 2, 2);
        for im in &mut old.images {
            im.sent = true;
        }
        let mut new = Doc::default();
        add_image(&mut new, 1, 2); // above viewport
        add_image(&mut new, 2, 1); // changed geometry
        add_image(&mut new, 3, 2); // changed pixels
        add_image(&mut new, 1, 2);
        add_image(&mut new, 1, 2); // duplicate needs a distinct placement
        reuse_uploads(&mut old, &mut new, 1..5);
        assert_eq!(
            new.images.iter().map(|im| im.sent).collect::<Vec<_>>(),
            [false, false, false, true, false]
        );
        assert_eq!(new.images[3].id, old.images[0].id);
        assert!(!old.images[0].sent);
        assert!(old.images[1].sent);
    }
}
