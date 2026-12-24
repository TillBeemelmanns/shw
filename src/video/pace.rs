//! Flow control for frames that travel inline in the terminal stream.
//!
//! Nothing between shw and the terminal pushes back in time: tmux buffers
//! passthrough data without limit and ssh buffers megabytes. On a slow link
//! frames sent at playback speed queue up for minutes, in front of everything
//! tmux draws and in front of the answer to `q`. So new frames wait until the
//! previous ones are through, and the resolution is lowered to fit the link.
//!
//! Outside tmux every frame is followed by a kitty graphics query, which the
//! terminal answers once it has received the frame. Inside tmux the terminal's
//! answers go to whichever pane is active when they arrive: after a switch to
//! another window they would be typed into its shell. So there shw never asks
//! the terminal. It watches the tty that tmux writes to instead: while the
//! link can't keep up, tmux keeps that tty's buffer full. Better still, on
//! Linux the send queue of the ssh connection tells how much is on its way.

use std::collections::VecDeque;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyModifiers};

use crate::kitty::{next_id, Kitty};
use crate::link::Link;

/// How much longer than a round trip the oldest frame may be unanswered
/// before further frames wait.
const QUEUE: Duration = Duration::from_millis(120);
const MAX_IN_FLIGHT: usize = 6;
/// Transfer time per frame that the resolution is adapted towards.
const TARGET: f64 = 0.1;
/// Seconds of the connection a frame may take when its speed is known.
const FRAME: f64 = 0.09;
/// Size assumed for the first full frame.
const FULL_BYTES: f64 = 250e3;
/// Below this fraction of the pixels, coarser colours make up for some, and
/// from the second one on they are not needed any more.
const COARSE: (f64, f64) = (0.6, 0.97);
/// Smallest fraction of the full frame's pixels.
const MIN_AREA: f64 = 0.06;
/// Fraction to start with: the first frames find out how fast the link is.
const START_AREA: f64 = 0.3;
/// Frame interval while the terminal has never answered a query.
const BLIND: Duration = Duration::from_secs(1);
/// While frames are held back, ask again this often: queries sent while the
/// tmux pane was hidden are dropped and will never be answered.
const RETRY: Duration = Duration::from_secs(2);
/// How long leaving the player waits for outstanding answers.
const DRAIN: Duration = Duration::from_secs(5);

/// How often tmux is asked which tty its client is on and whether the pane
/// is on screen.
const ASK: Duration = Duration::from_millis(250);
/// The client tty is looked at this often, and a sample made of this many.
const LOOK: Duration = Duration::from_millis(2);
const LOOKS: u32 = 20;
/// Fraction of looks with a full tty at which the link counts as saturated.
const SATURATED: f64 = 0.25;
/// Frames that may be sent after the last sample.
const TMUX_AHEAD: usize = 3;

struct Probe {
    id: u32,
    at: Instant,
    frame: bool,
}

/// How shw's output fared in tmux over a few milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    /// Bytes shw had written when the sample began.
    sent: u64,
    /// Fraction of looks that found the client tty full.
    busy: f64,
    /// Whether the pane is on screen: tmux drops passthrough for hidden panes.
    visible: bool,
}

/// Samples the client tty in the background.
struct Gauge {
    sent: Arc<AtomicU64>,
    last: Arc<Mutex<Option<Sample>>>,
    failed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Gauge {
    fn start(pane: String) -> Gauge {
        let g = Gauge {
            sent: Arc::default(),
            last: Arc::default(),
            failed: Arc::default(),
            stop: Arc::default(),
        };
        let (sent, last, failed, stop) = (
            g.sent.clone(),
            g.last.clone(),
            g.failed.clone(),
            g.stop.clone(),
        );
        std::thread::spawn(move || {
            let mut tty: Option<(String, Tty)> = None;
            let mut visible = false;
            let mut asked: Option<Instant> = None;
            while !stop.load(Ordering::Relaxed) {
                if asked.is_none_or(|t| t.elapsed() >= ASK) {
                    asked = Some(Instant::now());
                    let Some((name, vis)) = ask_tmux(&pane) else {
                        failed.store(true, Ordering::Relaxed);
                        return;
                    };
                    visible = vis;
                    if tty.as_ref().is_none_or(|(n, _)| *n != name) {
                        let Some(t) = Tty::open(&name) else {
                            failed.store(true, Ordering::Relaxed);
                            return;
                        };
                        tty = Some((name, t));
                    }
                }
                let Some((_, t)) = &tty else { return };
                let s = sent.load(Ordering::Relaxed);
                let mut full = 0;
                for _ in 0..LOOKS {
                    full += t.full() as u32;
                    std::thread::sleep(LOOK);
                }
                *last.lock().unwrap() = Some(Sample {
                    sent: s,
                    busy: full as f64 / LOOKS as f64,
                    visible,
                });
            }
        });
        g
    }
}

impl Drop for Gauge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The tty of the tmux client, opened only to see whether it has room.
struct Tty(libc::c_int);

impl Tty {
    fn open(name: &str) -> Option<Tty> {
        let c = std::ffi::CString::new(name).ok()?;
        // never written to; O_NOCTTY so it doesn't become shw's terminal
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_WRONLY | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        (fd >= 0).then_some(Tty(fd))
    }

    /// Whether a write would block: tmux has more for the client than the
    /// tty can hold.
    fn full(&self) -> bool {
        let mut p = libc::pollfd {
            fd: self.0,
            events: libc::POLLOUT,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut p, 1, 0) };
        n == 0 || (n > 0 && p.revents & libc::POLLOUT == 0)
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// The tty of the client that shows `pane`, and whether the pane is on
/// screen.
fn ask_tmux(pane: &str) -> Option<(String, bool)> {
    let out = Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "-t",
            pane,
            "#{client_tty} \
             #{?#{&&:#{window_active},#{session_attached}},#{?window_zoomed_flag,#{pane_active},1},0}",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_tmux(&String::from_utf8_lossy(&out.stdout))
}

fn parse_tmux(s: &str) -> Option<(String, bool)> {
    let (tty, vis) = s.trim().rsplit_once(' ')?;
    tty.starts_with('/').then(|| (tty.to_string(), vis == "1"))
}

/// Pacing from what tmux makes of shw's output.
#[derive(Default)]
struct TmuxPace {
    /// Byte offset of the end of each frame sent since the last sample.
    frames: VecDeque<u64>,
    sent: u64,
    sample: Option<Sample>,
}

impl TmuxPace {
    /// Take a new sample; returns how the resolution should change.
    fn update(&mut self, s: Sample) -> f64 {
        let prev = self.sample.replace(s);
        if prev == Some(s) {
            return 1.0;
        }
        while self.frames.front().is_some_and(|&end| end <= s.sent) {
            self.frames.pop_front();
        }
        let moved = prev.is_some_and(|p| p.sent != s.sent);
        if !s.visible {
            1.0
        } else if s.busy >= SATURATED {
            0.85
        } else if moved && s.busy == 0.0 {
            1.05
        } else {
            1.0
        }
    }

    fn ready(&self) -> bool {
        let Some(s) = self.sample else {
            return self.frames.is_empty();
        };
        s.visible && s.busy < SATURATED && self.frames.len() < TMUX_AHEAD
    }

    fn frame(&mut self, bytes: u64) {
        self.sent += bytes;
        self.frames.push_back(self.sent);
        if self.frames.len() > 64 {
            self.frames.pop_front();
        }
    }
}

/// Pacing from the ssh connection's send queue: the resolution follows from
/// the speed measured and the size of the frames sent.
struct LinkPace {
    link: Link,
    /// Bytes of a frame with all its pixels.
    full: f64,
}

impl LinkPace {
    fn area(&self) -> f64 {
        (self.link.rate() * FRAME / self.full).clamp(MIN_AREA, 1.0)
    }

    fn frame(&mut self, bytes: usize, area: f64) {
        self.full = 0.7 * self.full + 0.3 * bytes as f64 / area;
        self.link.wrote(bytes);
    }
}

enum Mode {
    Off,
    Link(LinkPace),
    Query,
    Tmux(Gauge, TmuxPace),
}

pub struct Pacer {
    mode: Mode,
    sent: VecDeque<Probe>,
    answered: bool,
    rtt: Option<Duration>,
    last_ack: Option<Instant>,
    last_probe: Option<Instant>,
    last_frame: Option<Instant>,
    /// Fraction of the full frame's pixels that the link can carry.
    area: f64,
    coarse: bool,
    /// A reply that is being received, as typed text.
    reply: Option<(String, Instant)>,
}

impl Pacer {
    /// `enabled`: frames travel inline and need pacing.
    pub fn new(enabled: bool, k: &Kitty) -> Self {
        let mode = if !enabled {
            Mode::Off
        } else if k.tmux {
            // tmux runs on this host only when $TMUX says so; a tmux on the
            // other side of ssh can't be asked, and its terminal mustn't be.
            match std::env::var("TMUX_PANE") {
                Ok(p) if !p.is_empty() && std::env::var_os("TMUX").is_some() => {
                    match Link::remote(k).filter(Link::measurable) {
                        Some(link) => Mode::Link(LinkPace {
                            link,
                            full: FULL_BYTES,
                        }),
                        None => Mode::Tmux(Gauge::start(p), TmuxPace::default()),
                    }
                }
                _ => Mode::Off,
            }
        } else {
            Mode::Query
        };
        Self::with_mode(mode)
    }

    fn with_mode(mode: Mode) -> Self {
        let area = if matches!(mode, Mode::Off) {
            1.0
        } else {
            START_AREA
        };
        Pacer {
            mode,
            sent: VecDeque::new(),
            answered: false,
            rtt: None,
            last_ack: None,
            last_probe: None,
            last_frame: None,
            area,
            coarse: false,
            reply: None,
        }
    }

    /// Linear factor to scale frames by before sending them.
    pub fn scale(&self) -> f64 {
        self.area.sqrt()
    }

    /// Whether to round the frame's colours, which halves its size.
    pub fn coarse(&mut self) -> bool {
        let below = if self.coarse { COARSE.1 } else { COARSE.0 };
        self.coarse = self.area < below;
        self.coarse
    }

    /// Whether another frame may be sent now.
    pub fn ready(&mut self, now: Instant) -> bool {
        match &mut self.mode {
            Mode::Off => true,
            Mode::Link(l) => {
                let visible = l.link.visible_since().is_some();
                let ready = visible && l.link.ready(true);
                self.area = l.area();
                ready
            }
            Mode::Tmux(g, t) => {
                if g.failed.load(Ordering::Relaxed) {
                    // tmux can't be asked: play unpaced
                    self.mode = Mode::Off;
                    self.area = 1.0;
                    return true;
                }
                let s = *g.last.lock().unwrap();
                if let Some(s) = s {
                    let step = t.update(s);
                    self.area = (self.area * step).clamp(MIN_AREA, 1.0);
                }
                t.ready()
            }
            Mode::Query => {
                if !self.answered {
                    return self.last_frame.is_none_or(|t| now - t >= BLIND);
                }
                let mut frames = self.sent.iter().filter(|p| p.frame);
                let Some(oldest) = frames.next() else {
                    return true;
                };
                frames.count() + 1 < MAX_IN_FLIGHT
                    && now.saturating_duration_since(oldest.at)
                        < self.rtt.unwrap_or_default() + QUEUE
            }
        }
    }

    /// Called after a frame of `frame` bytes has been appended to `out`, or
    /// when a query alone is due. Outside tmux this appends a query to `out`.
    pub fn probe(&mut self, k: &Kitty, out: &mut Vec<u8>, frame: Option<usize>, now: Instant) {
        match &mut self.mode {
            Mode::Off => {}
            Mode::Link(l) => {
                if let Some(bytes) = frame {
                    l.frame(bytes, self.area);
                    self.last_frame = Some(now);
                }
            }
            Mode::Tmux(g, t) => {
                if let Some(bytes) = frame {
                    t.frame(bytes as u64);
                    g.sent.store(t.sent, Ordering::Relaxed);
                    self.last_frame = Some(now);
                }
            }
            Mode::Query => {
                let id = next_id();
                k.cmd(out, &format!("a=q,i={id},s=1,v=1,t=d,f=24;AAAA"));
                if self.sent.len() >= 256 {
                    self.sent.pop_front();
                }
                self.sent.push_back(Probe {
                    id,
                    at: now,
                    frame: frame.is_some(),
                });
                self.last_probe = Some(now);
                if frame.is_some() {
                    self.last_frame = Some(now);
                }
            }
        }
    }

    /// A query without a frame is due.
    pub fn retry_due(&mut self, now: Instant) -> bool {
        matches!(self.mode, Mode::Query)
            && !self.ready(now)
            && self.last_probe.is_none_or(|t| now - t >= RETRY)
    }

    fn ack(&mut self, id: u32, now: Instant) {
        let Some(i) = self.sent.iter().position(|p| p.id == id) else {
            return;
        };
        // Answers come in order: older queries without one were dropped.
        let Some(p) = self.sent.drain(..=i).next_back() else {
            return;
        };
        let took = now.saturating_duration_since(p.at);
        let rtt = self.rtt.map_or(took, |r| r.min(took));
        if p.frame {
            // time the link spent on this frame alone
            let mut from = p.at + rtt;
            if let Some(prev) = self.last_ack {
                from = from.max(prev);
            }
            let tx = now.saturating_duration_since(from).as_secs_f64();
            let step = (TARGET / tx.max(0.001)).powf(0.35).clamp(0.5, 1.15);
            self.area = (self.area * step).clamp(MIN_AREA, 1.0);
        }
        self.rtt = Some(rtt);
        self.last_ack = Some(now);
        self.answered = true;
    }

    /// Remove query answers from `events`. They arrive on stdin, where
    /// crossterm reads `ESC _ G i=7;OK ESC \` as Alt+_, text, Alt+\.
    pub fn filter(&mut self, events: &mut Vec<Event>, now: Instant) {
        if !matches!(self.mode, Mode::Query) {
            return;
        }
        events.retain(|e| {
            let Event::Key(k) = e else {
                return true;
            };
            let alt = k.modifiers.contains(KeyModifiers::ALT);
            if alt && k.code == KeyCode::Char('_') {
                self.reply = Some((String::new(), now));
                return false;
            }
            let Some((text, since)) = &mut self.reply else {
                return true;
            };
            if now.saturating_duration_since(*since) > Duration::from_secs(1) || text.len() > 128 {
                self.reply = None;
                return true;
            }
            match k.code {
                KeyCode::Char('\\') => {
                    let id = text
                        .strip_prefix("Gi=")
                        .and_then(|t| t.split_once(';'))
                        .and_then(|(id, _)| id.parse().ok());
                    self.reply = None;
                    if let Some(id) = id {
                        self.ack(id, now);
                    }
                }
                // the terminator's ESC, when it was read separately
                KeyCode::Esc => {}
                KeyCode::Char(c) => text.push(c),
                _ => return true,
            }
            false
        });
    }

    /// Wait for the answers still on their way, so that they don't end up as
    /// input of the next view or of the shell.
    pub fn drain(&mut self) {
        let start = Instant::now();
        while self.answered && !self.sent.is_empty() && start.elapsed() < DRAIN {
            let Ok(mut events) = crate::app::read_events(Duration::from_millis(50)) else {
                return;
            };
            self.filter(&mut events, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kitty::Transfer;
    use crossterm::event::KeyEvent;

    const K: Kitty = Kitty {
        transfer: Transfer::Direct,
        tmux: false,
        compress: true,
        placeholders: false,
        network: true,
    };

    fn reply(id: u32) -> Vec<Event> {
        let key = |c, m| Event::Key(KeyEvent::new(KeyCode::Char(c), m));
        let mut v = vec![key('_', KeyModifiers::ALT)];
        v.extend(
            format!("Gi={id};OK")
                .chars()
                .map(|c| key(c, KeyModifiers::NONE)),
        );
        v.push(key('\\', KeyModifiers::ALT));
        v
    }

    fn answer(p: &mut Pacer, now: Instant) {
        let mut ev = reply(p.sent.front().unwrap().id);
        p.filter(&mut ev, now);
        assert!(ev.is_empty());
    }

    #[test]
    fn frames_wait_for_a_slow_link() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut p = Pacer::with_mode(Mode::Query);
        let mut out = Vec::new();
        p.probe(&K, &mut out, None, t0);
        answer(&mut p, t0 + ms(50));
        p.probe(&K, &mut out, Some(1000), t0 + ms(60));
        assert!(p.ready(t0 + ms(100)));
        assert!(!p.ready(t0 + ms(400)));
        assert!(p.retry_due(t0 + ms(2100)));
        answer(&mut p, t0 + ms(1100));
        assert!(p.ready(t0 + ms(1100)));
        assert!(p.scale() < 1.0, "a slow frame lowers the resolution");
    }

    #[test]
    fn a_later_answer_clears_dropped_queries() {
        let t0 = Instant::now();
        let mut p = Pacer::with_mode(Mode::Query);
        let mut out = Vec::new();
        p.probe(&K, &mut out, Some(1000), t0);
        p.probe(&K, &mut out, None, t0);
        let mut ev = reply(p.sent.back().unwrap().id);
        p.filter(&mut ev, t0);
        assert!(p.sent.is_empty());
    }

    #[test]
    fn other_keys_pass() {
        let mut p = Pacer::with_mode(Mode::Query);
        let q = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let mut ev = reply(5);
        ev.push(q.clone());
        p.filter(&mut ev, Instant::now());
        assert_eq!(ev, vec![q]);
    }

    #[test]
    fn tmux_output_parses() {
        assert_eq!(
            parse_tmux("/dev/pts/7 1\n"),
            Some(("/dev/pts/7".into(), true))
        );
        assert_eq!(
            parse_tmux("/dev/ttys003 0\n"),
            Some(("/dev/ttys003".into(), false))
        );
        // no client attached
        assert_eq!(parse_tmux(" 0\n"), None);
    }

    #[test]
    fn tmux_holds_frames_while_the_tty_is_full() {
        let mut t = TmuxPace::default();
        let s = |sent, busy, visible| Sample {
            sent,
            busy,
            visible,
        };
        // the first frame goes out before the first sample
        assert!(t.ready());
        t.frame(100);
        assert!(!t.ready());
        t.update(s(100, 0.0, true));
        assert!(t.ready());
        assert_eq!(t.update(s(100, 0.5, true)), 0.85, "a full tty");
        assert!(!t.ready());
        assert_eq!(t.update(s(100, 0.0, true)), 1.0, "nothing was sent");
        assert!(t.ready());
        t.frame(100);
        assert_eq!(t.update(s(200, 0.0, true)), 1.05, "frames pass freely");
        t.frame(100);
        t.frame(100);
        t.frame(100);
        assert!(!t.ready(), "too many frames since the last sample");
        t.update(s(500, 0.0, false));
        assert!(!t.ready(), "hidden pane");
        t.update(s(500, 0.0, true));
        assert!(t.ready());
    }
}
