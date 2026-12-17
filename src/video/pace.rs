//! Flow control for frames that travel inline in the terminal stream.
//!
//! Nothing between shw and the terminal pushes back in time: tmux buffers
//! passthrough data without limit and ssh buffers megabytes. On a slow link
//! frames sent at playback speed queue up for minutes, in front of everything
//! tmux draws and in front of the answer to `q`. So every frame is followed
//! by a kitty graphics query, which the terminal answers once it has received
//! the frame, and new frames wait until the previous ones are through.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyModifiers};

use crate::kitty::{next_id, Kitty};

/// How much longer than a round trip the oldest frame may be unanswered
/// before further frames wait.
const QUEUE: Duration = Duration::from_millis(120);
const MAX_IN_FLIGHT: usize = 6;
/// Transfer time per frame that the resolution is adapted towards.
const TARGET: f64 = 0.15;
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

struct Probe {
    id: u32,
    at: Instant,
    frame: bool,
}

#[derive(Default)]
pub struct Pacer {
    enabled: bool,
    sent: VecDeque<Probe>,
    answered: bool,
    rtt: Option<Duration>,
    last_ack: Option<Instant>,
    last_probe: Option<Instant>,
    last_frame: Option<Instant>,
    /// Fraction of the full frame's pixels that the link can carry.
    area: f64,
    /// A reply that is being received, as typed text.
    reply: Option<(String, Instant)>,
}

impl Pacer {
    pub fn new(enabled: bool) -> Self {
        Pacer {
            enabled,
            area: if enabled { START_AREA } else { 1.0 },
            ..Default::default()
        }
    }

    /// Linear factor to scale frames by before sending them.
    pub fn scale(&self) -> f64 {
        self.area.sqrt()
    }

    /// Whether another frame may be sent now.
    pub fn ready(&self, now: Instant) -> bool {
        if !self.enabled {
            return true;
        }
        if !self.answered {
            return self.last_frame.is_none_or(|t| now - t >= BLIND);
        }
        let mut frames = self.sent.iter().filter(|p| p.frame);
        let Some(oldest) = frames.next() else {
            return true;
        };
        frames.count() + 1 < MAX_IN_FLIGHT
            && now.saturating_duration_since(oldest.at) < self.rtt.unwrap_or_default() + QUEUE
    }

    /// Append a query to `out`; `frame` says that a frame precedes it.
    pub fn probe(&mut self, k: &Kitty, out: &mut Vec<u8>, frame: bool, now: Instant) {
        if !self.enabled {
            return;
        }
        let id = next_id();
        k.cmd(out, &format!("a=q,i={id},s=1,v=1,t=d,f=24;AAAA"));
        if self.sent.len() >= 256 {
            self.sent.pop_front();
        }
        self.sent.push_back(Probe { id, at: now, frame });
        self.last_probe = Some(now);
        if frame {
            self.last_frame = Some(now);
        }
    }

    /// A query without a frame is due.
    pub fn retry_due(&self, now: Instant) -> bool {
        self.enabled && !self.ready(now) && self.last_probe.is_none_or(|t| now - t >= RETRY)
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
        if !self.enabled {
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
        let mut p = Pacer::new(true);
        let mut out = Vec::new();
        p.probe(&K, &mut out, false, t0);
        answer(&mut p, t0 + ms(50));
        p.probe(&K, &mut out, true, t0 + ms(60));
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
        let mut p = Pacer::new(true);
        let mut out = Vec::new();
        p.probe(&K, &mut out, true, t0);
        p.probe(&K, &mut out, false, t0);
        let mut ev = reply(p.sent.back().unwrap().id);
        p.filter(&mut ev, t0);
        assert!(p.sent.is_empty());
    }

    #[test]
    fn other_keys_pass() {
        let mut p = Pacer::new(true);
        let q = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let mut ev = reply(5);
        ev.push(q.clone());
        p.filter(&mut ev, Instant::now());
        assert_eq!(ev, vec![q]);
    }
}
