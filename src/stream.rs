//! Pictures of a document sent over ssh in the background, so that text and
//! scrolling never wait for them.
//!
//! A picture first shows in a reduced version that the connection carries in
//! a fraction of a second and is replaced by sharper ones while the reader
//! rests on it. Uploads go out in small pieces between keystrokes, only as
//! fast as the connection drains, and are cancelled when something more
//! urgent scrolls into view. This needs Unicode placeholders: the cells can
//! scroll as text while a transfer is under way, during which no other
//! graphics command may be sent.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::Ctx;
use crate::doc::{Doc, DocImage};
use crate::kitty::{next_id, Upload, NUDGES, NUDGE_DELAY};
use crate::link::Link;
use crate::raster::{resize_region, round_colours, Filter, Raster};

/// Scrolling counts as finished after this long.
const REST: Duration = Duration::from_millis(150);
/// Replaced images are freed this long after their cells were redrawn.
const RETIRE: Duration = Duration::from_millis(250);
/// After a tmux window switch, graphics are dropped until the pane is drawn.
const REAPPEAR: Duration = Duration::from_millis(100);
/// tmux notices this late that a pane was hidden (see `link::ASK`).
const HIDE_LAG: Duration = Duration::from_millis(400);
/// Pixel memory the terminal may use for the document (Ghostty allows 320 MB).
const MEMORY: u64 = 160 << 20;
/// Previews are sent this many screens ahead.
const LOOK_AHEAD: usize = 6;
/// Base64 bytes per byte.
const BASE64: f64 = 4.0 / 3.0;

struct Encoded {
    key: u32,
    px: u64,
    upload: Upload,
}

struct Current {
    key: u32,
    px: u64,
    id: u32,
    upload: Upload,
}

pub struct Streamer {
    link: Link,
    tx: Sender<Encoded>,
    rx: Receiver<Encoded>,
    encoding: Option<(u32, u64)>,
    ready: Option<Encoded>,
    current: Option<Current>,
    /// Transfer that was cut off while tmux dropped graphics.
    cut_off: Option<u32>,
    /// Images to free, and from when on.
    retired: Vec<(Instant, u32)>,
    /// Images whose placement is sent again, when, and how often still.
    nudges: Vec<(Instant, u32, u8)>,
    scrolled: Option<Instant>,
    /// Whether anything is left to do.
    pending: bool,
}

fn pixels(im: &DocImage) -> u64 {
    im.raster.w as u64 * im.raster.h as u64
}

/// Rows between a picture and the screen, 0 if any of it is visible.
fn distance(im: &DocImage, (top, view): (usize, usize)) -> usize {
    let below = (im.start + 1).saturating_sub(top + view);
    below.max((top + 1).saturating_sub(im.start + im.rows as usize))
}

/// Pixels of the next version to send of a picture that has `full` pixels and
/// is shown with `shown` (0: not at all).
fn next_version(shown: u64, full: u64, bytes_per_px: f64, rate: f64) -> u64 {
    let cost = bytes_per_px * BASE64;
    let secs = |px: u64| px as f64 * cost / rate;
    let budget = |s: f64| (rate * s / cost) as u64;
    let px = if shown == 0 {
        if secs(full) <= 0.2 || full as f64 * cost < 24e3 {
            return full;
        }
        budget(0.2).max(20_000)
    } else {
        if secs(full) <= 1.5 {
            return full;
        }
        budget(0.8).max(shown * 4)
    };
    // a step just short of the full picture is not worth its transfer
    if px * 3 >= full {
        full
    } else {
        px
    }
}

/// The most useful thing to send: picture index, pixels, and whether it is a
/// picture on screen that shows nothing yet. `done`: version to assume shown.
fn pick(
    doc: &Doc,
    (top, view): (usize, usize),
    resting: bool,
    rate: f64,
    done: Option<(u32, u64)>,
) -> Option<(usize, u64, bool)> {
    let mut best: Option<((u32, u64), usize, u64)> = None;
    for (i, im) in doc.images.iter().enumerate() {
        let shown = match done {
            Some((key, px)) if key == im.key => px.max(im.shown),
            _ => im.shown,
        };
        let full = pixels(im);
        let (start, end) = (im.start, im.start + im.rows as usize);
        let dist = distance(im, (top, view));
        let (below, above) = (start >= top + view, end <= top);
        let anim = im.anim.is_some();
        if shown >= full || (anim && (shown > 0 || dist > 0)) {
            continue;
        }
        let near = dist <= if above { view } else { 2 * view };
        let class = match (dist, shown) {
            (0, 0) => 0,
            (0, _) if resting => 1,
            (_, 0) if near => 2,
            (_, 1..) if resting && below && dist <= view => 3,
            (_, 0) if resting && dist <= LOOK_AHEAD * view => 4,
            _ => continue,
        };
        let order = match class {
            // the least sharp one first
            1 => shown * 1000 / full.max(1),
            _ => dist as u64,
        };
        if best.is_none_or(|(b, ..)| (class, order) < b) {
            let px = next_version(shown, full, im.bytes_per_px(), rate);
            best = Some(((class, order), i, px));
        }
    }
    best.map(|((class, _), i, px)| (i, px, class == 0))
}

/// The version of `raster` with about `px` pixels, ready to be sent.
fn encode(ctx: &Ctx, raster: &Arc<Raster>, px: u64, (cols, rows): (u32, u32)) -> Upload {
    let full = raster.w as u64 * raster.h as u64;
    let photo = raster.ch == 3;
    let mut small;
    let mut img: &Raster = raster;
    if px < full {
        let s = (px as f64 / full as f64).sqrt();
        let side = |n: u32| ((n as f64 * s).round() as u32).max(1);
        let area = (0.0, 0.0, raster.w as f64, raster.h as f64);
        small = resize_region(
            raster,
            area,
            side(raster.w),
            side(raster.h),
            Filter::Bilinear,
        );
        if photo {
            round_colours(&mut small, 8);
        }
        img = &small;
    } else if photo && !ctx.opts.lossless {
        small = Raster::clone(raster);
        round_colours(&mut small, 4);
        img = &small;
    }
    ctx.kitty
        .upload(img, &format!("a=T,U=1,p=1,c={cols},r={rows}"))
}

/// End the unfinished transfer of image `id`: its data is incomplete, so the
/// terminal rejects it.
fn discard(ctx: &Ctx, out: &mut Vec<u8>, id: u32) {
    ctx.kitty.cmd(out, "m=0,q=2;");
    ctx.kitty.delete(out, id);
}

impl Streamer {
    /// `None` unless pictures cross a network and can be sent this way.
    pub fn new(ctx: &Ctx) -> Option<Streamer> {
        let k = &ctx.kitty;
        if !(k.network && k.inline() && k.placeholders) {
            return None;
        }
        let (tx, rx) = channel();
        Some(Streamer {
            link: Link::new(k.tmux),
            tx,
            rx,
            encoding: None,
            ready: None,
            current: None,
            cut_off: None,
            retired: Vec::new(),
            nudges: Vec::new(),
            scrolled: None,
            pending: true,
        })
    }

    /// The view moved: text comes first for a moment.
    pub fn scrolled(&mut self) {
        self.scrolled = Some(Instant::now());
    }

    fn resting(&self) -> bool {
        self.scrolled.is_none_or(|t| t.elapsed() >= REST)
    }

    /// Whether text drawn now would wait behind much else: draw the latest
    /// state a little later instead.
    pub fn congested(&mut self) -> bool {
        self.link.set_active(true);
        !self.link.ready(false)
    }

    /// Text went out.
    pub fn wrote(&mut self, bytes: usize) {
        self.link.wrote(bytes);
    }

    /// Free an image once nothing on screen refers to it any more.
    pub fn retire(&mut self, id: u32) {
        self.retired.push((Instant::now() + RETIRE, id));
    }

    /// How long the pager may sleep before the next `step`.
    pub fn timeout(&self) -> Option<Duration> {
        if self.pending || self.current.is_some() || self.encoding.is_some() {
            return Some(Duration::from_millis(5));
        }
        let now = Instant::now();
        let nudge = self.nudges.iter().map(|n| n.0);
        let due = self.retired.iter().map(|r| r.0).chain(nudge).min();
        let rest = self.scrolled.map(|t| t + REST).filter(|&t| t > now);
        let next = due.into_iter().chain(rest).min()?;
        Some(next.saturating_duration_since(now) + Duration::from_millis(1))
    }

    /// End the transfer under way.
    fn cancel(&mut self, ctx: &Ctx, out: &mut Vec<u8>) {
        let id = self.current.take().map(|c| c.id).or(self.cut_off.take());
        if let Some(id) = id {
            discard(ctx, out, id);
        }
    }

    /// Free everything the terminal holds for the document.
    pub fn clear(&mut self, ctx: &Ctx, doc: &mut Doc, out: &mut Vec<u8>) {
        self.cancel(ctx, out);
        for (_, id) in self.retired.drain(..) {
            ctx.kitty.delete(out, id);
        }
        for im in &mut doc.images {
            if std::mem::take(&mut im.sent) {
                ctx.kitty.delete(out, im.id);
            }
            im.shown = 0;
        }
        self.pending = true;
    }

    /// Send the next piece if there is room for it. Returns true if a picture
    /// got a new version: its cells must be drawn again.
    pub fn step(&mut self, ctx: &Ctx, doc: &mut Doc, top: usize, view: usize) -> bool {
        let mut out = Vec::new();
        let mut changed = false;
        while let Ok(e) = self.rx.try_recv() {
            self.encoding = None;
            if let Some(im) = doc.images.iter_mut().find(|im| im.key == e.key) {
                im.cost = Some(e.upload.len() as f64 / BASE64 / e.px as f64);
            }
            self.ready = Some(e);
        }

        let rate = self.link.rate();
        let resting = self.resting();
        let screen = (top, view);
        let best = pick(doc, screen, resting, rate, None);
        self.pending = best.is_some() || self.current.is_some();
        self.link.set_active(self.pending);
        let Some(since) = self.link.visible_since() else {
            crate::app::trace("stream: hidden in tmux");
            // Hidden in tmux, which may have dropped what was sent lately.
            if let Some(c) = self.current.take() {
                self.cut_off = Some(c.id);
            }
            for im in &mut doc.images {
                if im.at.is_some_and(|t| t.elapsed() < HIDE_LAG) {
                    im.shown = 0;
                }
            }
            return false;
        };
        if since.elapsed() < REAPPEAR && ctx.kitty.tmux {
            return false;
        }

        if let Some(id) = self.cut_off.take() {
            discard(ctx, &mut out, id);
        }

        if let Some(c) = &self.current {
            let im = doc.images.iter().find(|im| im.key == c.key);
            // Finish what is nearly through; otherwise make way for pictures
            // on screen that show nothing yet, and give up on what the reader
            // has left behind.
            let long = c.upload.left() as f64 > (rate * 0.15).max(16e3);
            let stop = im.is_none_or(|im| {
                let dist = distance(im, screen);
                let reach = if im.shown > 0 {
                    view
                } else {
                    LOOK_AHEAD * view
                };
                let blank = best.is_some_and(|(i, _, urgent)| urgent && doc.images[i].key != c.key);
                let urgent = im.shown == 0 && dist == 0;
                long && (dist > reach || (blank && !urgent))
            });
            if stop {
                crate::app::trace("stream: cancelled");
                self.cancel(ctx, &mut out);
            }
        }

        if self.current.is_none() {
            let now = Instant::now();
            self.retired.retain(|&(due, id)| {
                if due <= now {
                    ctx.kitty.delete(&mut out, id);
                }
                due > now
            });
            self.evict(ctx, doc, screen, &mut out);
            self.nudge(ctx, doc, &mut out);
        }

        // Encode one version ahead of the one being sent.
        let done = self.current.as_ref().map(|c| (c.key, c.px));
        let next = pick(doc, screen, resting, rate, done);
        if let Some((i, px, urgent)) = next {
            let im = &doc.images[i];
            let fits = |key: u32, p: u64| key == im.key && (p == px || !urgent || p * 2 > px);
            if self.ready.as_ref().is_some_and(|e| !fits(e.key, e.px)) {
                self.ready = None;
            }
            if self.ready.is_none() && self.encoding.is_none() {
                self.encoding = Some((im.key, px));
                let (ctx, tx, raster) = (ctx.clone(), self.tx.clone(), im.raster.clone());
                let (key, cells) = (im.key, (im.cols, im.rows));
                std::thread::spawn(move || {
                    let upload = encode(&ctx, &raster, px, cells);
                    let _ = tx.send(Encoded { key, px, upload });
                });
            }
            if self.current.is_none() {
                if let Some(e) = self.ready.take() {
                    crate::app::trace(format!(
                        "stream: picture {i}, {} px of {}, {} bytes at {:.0} kB/s",
                        e.px,
                        pixels(im),
                        e.upload.len(),
                        rate / 1e3
                    ));
                    self.current = Some(Current {
                        key: e.key,
                        px: e.px,
                        id: next_id(),
                        upload: e.upload,
                    });
                }
            }
        }

        if self.current.is_some() && self.link.ready(!resting) {
            let c = self.current.as_mut().unwrap();
            // about 25 ms worth of data
            let piece = (rate * 0.025).clamp(4e3, 256e3) as usize;
            if c.upload.write(&ctx.kitty, &mut out, c.id, piece) {
                let c = self.current.take().unwrap();
                if let Some(im) = doc.images.iter_mut().find(|im| im.key == c.key) {
                    if im.sent {
                        self.retire(im.id);
                    }
                    (im.id, im.sent, im.shown) = (c.id, true, c.px);
                    im.at = Some(Instant::now());
                    self.nudges
                        .push((Instant::now() + NUDGE_DELAY, c.id, NUDGES));
                    changed = true;
                } else {
                    self.retire(c.id);
                }
            }
        }
        if !out.is_empty() {
            ctx.write(&out);
            self.link.wrote(out.len());
        }
        changed
    }

    /// Send the placement of new pictures again (a few bytes): Ghostty can
    /// leave cells blank that were drawn while it still decoded the image,
    /// until something makes it redraw them.
    fn nudge(&mut self, ctx: &Ctx, doc: &Doc, out: &mut Vec<u8>) {
        let now = Instant::now();
        self.nudges.retain_mut(|(due, id, n)| {
            if *due > now {
                return true;
            }
            let Some(im) = doc.images.iter().find(|im| im.sent && im.id == *id) else {
                return false;
            };
            let keys = format!("a=p,U=1,i={id},p=1,c={},r={},q=2", im.cols, im.rows);
            ctx.kitty.cmd(out, &keys);
            *due = now + NUDGE_DELAY * 3;
            *n -= 1;
            *n > 0
        });
    }

    /// Free the pictures farthest from the screen when they take up too much
    /// of the terminal's memory.
    fn evict(&self, ctx: &Ctx, doc: &mut Doc, screen: (usize, usize), out: &mut Vec<u8>) {
        let size = |im: &DocImage| if im.sent { im.shown * 4 } else { 0 };
        let mut used: u64 = doc.images.iter().map(size).sum();
        while used > MEMORY {
            let dist = |im: &DocImage| distance(im, screen);
            let far = doc.images.iter_mut().filter(|im| im.sent);
            let Some(im) = far
                .max_by_key(|im| dist(im))
                .filter(|im| dist(im) > screen.1)
            else {
                break;
            };
            used -= size(im);
            ctx.kitty.delete(out, im.id);
            (im.sent, im.shown) = (false, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(starts: &[usize]) -> Doc {
        let mut d = Doc::default();
        for &s in starts {
            while d.rows.len() < s {
                d.text(Vec::new());
            }
            let r = Raster {
                w: 1600,
                h: 1000,
                ch: 3,
                data: Vec::new(),
            };
            d.image(Arc::new(r), 0, 100, 20, Vec::new(), String::new());
        }
        d
    }

    #[test]
    fn versions_fit_the_connection() {
        let full = 1_600_000;
        // fast: at once in full
        assert_eq!(next_version(0, full, 1.5, 50e6), full);
        // slow: a small one, a larger one, then the picture itself
        let a = next_version(0, full, 1.5, 250e3);
        let b = next_version(a, full, 1.5, 250e3);
        assert!(a < b && b < full, "{a} {b}");
        assert_eq!(next_version(full / 2, full, 1.5, 250e3), full);
        // small pictures have no reduced version
        assert_eq!(next_version(0, 9_000, 1.5, 50e3), 9_000);
    }

    #[test]
    fn pictures_on_screen_come_first() {
        let mut d = doc(&[0, 30, 90]);
        let full = pixels(&d.images[0]);
        let next = |d: &Doc, resting| pick(d, (0, 40), resting, 1e6, None).map(|p| (p.0, p.2));
        assert_eq!(next(&d, false), Some((0, true)));
        d.images[0].shown = 1000;
        assert_eq!(next(&d, false), Some((1, true)));
        d.images[1].shown = 2000;
        // while scrolling, look ahead; at rest, sharpen the visible ones
        assert_eq!(next(&d, false), Some((2, false)));
        assert_eq!(next(&d, true), Some((0, false)));
        d.images[0].shown = full;
        d.images[1].shown = full;
        assert_eq!(next(&d, true), Some((2, false)));
        for im in &mut d.images {
            im.shown = full;
        }
        assert_eq!(next(&d, true), None);
    }
}
