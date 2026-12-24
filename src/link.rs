//! What the ssh connection to the terminal still has queued.
//!
//! ssh and tmux buffer megabytes, so writes succeed long before the data is
//! through, and whatever is written next waits behind it. The kernel knows
//! better: the send queue of the connection's TCP socket holds what the other
//! side has not received yet. It is readable on Linux in /proc/net/tcp,
//! without asking the terminal, whose answers would go astray inside tmux.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::kitty::Kitty;

/// How often tmux is asked for its client and whether the pane is on screen.
const ASK: Duration = Duration::from_millis(250);
/// How often the round trip time is looked up.
const MEASURE: Duration = Duration::from_secs(5);
/// Round trip time assumed until known, in seconds.
const START_RTT: f64 = 0.05;
/// Speed assumed until measured, in bytes per second.
const START_RATE: f64 = 500e3;
/// Speed assumed where the send queue can't be read.
const BLIND_RATE: f64 = 2e6;
/// A queue shorter than this counts as drained.
const DRAINED: u64 = 4096;
/// Time for written data to pass through tmux and sshd into the queue.
const SETTLE: Duration = Duration::from_millis(4);

/// Local and remote port of the ssh connection.
type Ports = (u16, u16);

/// From `SSH_CONNECTION`: "client-ip client-port server-ip server-port".
fn parse_connection(s: &str) -> Option<Ports> {
    let mut f = s.split_whitespace();
    let remote = f.nth(1)?.parse().ok()?;
    let local = f.nth(1)?.parse().ok()?;
    Some((local, remote))
}

/// Send queue and congestion window (bytes) of a connection in the format of
/// /proc/net/tcp.
fn parse_queue(table: &str, (local, remote): Ports) -> Option<(u64, u64)> {
    let port = |a: &str| u16::from_str_radix(a.rsplit(':').next()?, 16).ok();
    table.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if port(f.get(1)?)? != local || port(f.get(2)?)? != remote || *f.get(3)? != "01" {
            return None;
        }
        let queue = u64::from_str_radix(f.get(4)?.split(':').next()?, 16).ok()?;
        let cwnd: u64 = f.get(15).and_then(|c| c.parse().ok()).unwrap_or(10);
        Some((queue, cwnd * 1448))
    })
}

fn read_queue(ports: Ports) -> Option<(u64, u64)> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .find_map(|p| parse_queue(&std::fs::read_to_string(p).ok()?, ports))
}

/// The connection's round trip time in seconds, without queueing: the kernel
/// knows it, and `ss` shows it to everyone.
fn ask_rtt((local, remote): Ports) -> Option<f64> {
    let out = Command::new("ss")
        .args(["-tinH", "state", "established"])
        .arg(format!("( sport = :{local} and dport = :{remote} )"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_rtt(&String::from_utf8_lossy(&out.stdout))
}

fn parse_rtt(s: &str) -> Option<f64> {
    let ms = s
        .split_whitespace()
        .find_map(|f| f.strip_prefix("minrtt:"))?;
    Some((ms.parse::<f64>().ok()? / 1e3).min(1.0))
}

#[derive(Clone, Copy)]
struct Client {
    ports: Option<Ports>,
    /// Since when graphics reach the terminal: tmux drops those of panes
    /// that are not on screen.
    visible: Option<Instant>,
    /// Round trip time in seconds.
    rtt: f64,
}

/// Follows the connection in the background. A tmux client may detach, and
/// attach again from elsewhere.
struct Watch {
    client: Arc<Mutex<Client>>,
    /// Someone wants to know: otherwise nothing is asked.
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

/// Ask tmux for a format `field` of the client that shows `pane`, and whether
/// the pane is on screen.
pub fn ask_tmux(pane: &str, field: &str) -> Option<(String, bool)> {
    let format = format!(
        "{field} \
         #{{?#{{&&:#{{window_active}},#{{session_attached}}}},#{{?window_zoomed_flag,#{{pane_active}},1}},0}}"
    );
    let out = Command::new("tmux")
        .args(["display-message", "-p", "-t", pane, &format])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    parse_tmux(&String::from_utf8_lossy(&out.stdout))
}

/// The field is empty if no client is attached.
fn parse_tmux(s: &str) -> Option<(String, bool)> {
    let (field, visible) = s.trim_end().rsplit_once(' ')?;
    Some((field.trim().to_string(), visible == "1"))
}

/// The ssh connection of the tmux client that shows `pane`, and whether the
/// pane is on screen.
fn tmux_ports(pane: &str) -> Option<(Option<Ports>, bool)> {
    let (pid, visible) = ask_tmux(pane, "#{client_pid}")?;
    let ports = pid.parse::<u32>().ok().and_then(|pid| {
        let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        env.split(|b| *b == 0)
            .find_map(|v| v.strip_prefix(b"SSH_CONNECTION="))
            .and_then(|v| parse_connection(std::str::from_utf8(v).ok()?))
    });
    Some((ports, visible))
}

impl Watch {
    /// `pane`: the tmux pane shw runs in.
    fn start(pane: Option<String>, ports: Option<Ports>) -> Watch {
        let w = Watch {
            client: Arc::new(Mutex::new(Client {
                ports,
                visible: pane.is_none().then(Instant::now),
                rtt: START_RTT,
            })),
            active: Arc::new(AtomicBool::new(true)),
            stop: Arc::default(),
        };
        let (client, active, stop) = (w.client.clone(), w.active.clone(), w.stop.clone());
        std::thread::spawn(move || {
            let mut ports = ports;
            let mut measured: Option<Instant> = None;
            while !stop.load(Ordering::Relaxed) {
                if active.load(Ordering::Relaxed) {
                    if let Some(pane) = &pane {
                        // a tmux that can't be asked is assumed to show the pane
                        let visible;
                        (ports, visible) = tmux_ports(pane).unwrap_or((None, true));
                        let mut c = client.lock().unwrap();
                        c.ports = ports;
                        c.visible = visible.then(|| c.visible.unwrap_or_else(Instant::now));
                    }
                    if measured.is_none_or(|t| t.elapsed() > MEASURE) {
                        measured = Some(Instant::now());
                        if let Some(rtt) = ports.and_then(ask_rtt) {
                            client.lock().unwrap().rtt = rtt;
                        }
                    }
                }
                std::thread::park_timeout(ASK);
            }
        });
        w
    }

    fn client(&self) -> Client {
        *self.client.lock().unwrap()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The speed measured last, for the next view.
static LAST_RATE: AtomicU64 = AtomicU64::new(START_RATE as u64);

pub struct Link {
    watch: Watch,
    /// Bytes per second the connection carries, as far as known.
    rate: f64,
    /// Measurement in progress: its start, the queue then, bytes sent since.
    from: Instant,
    queued: u64,
    sent: u64,
    last_write: Option<Instant>,
}

impl Link {
    pub fn new(tmux: bool) -> Link {
        let pane = std::env::var("TMUX_PANE").ok().filter(|p| !p.is_empty());
        // $TMUX is only set when tmux runs on this host
        let pane = pane.filter(|_| tmux && std::env::var_os("TMUX").is_some());
        let connection = std::env::var("SSH_CONNECTION").unwrap_or_default();
        Link {
            watch: Watch::start(pane, parse_connection(&connection)),
            rate: LAST_RATE.load(Ordering::Relaxed) as f64,
            from: Instant::now(),
            queued: 0,
            sent: 0,
            last_write: None,
        }
    }

    /// For views that send pixels over ssh; `None` for all others.
    pub fn remote(k: &Kitty) -> Option<Link> {
        (k.network && k.inline()).then(|| Link::new(k.tmux))
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Ask tmux about its client only while there is something to send.
    pub fn set_active(&self, active: bool) {
        self.watch.active.store(active, Ordering::Relaxed);
    }

    /// Since when graphics reach the terminal; `None` while tmux drops them.
    pub fn visible_since(&self) -> Option<Instant> {
        self.watch.client().visible
    }

    fn queue(&self) -> Option<(u64, u64)> {
        read_queue(self.watch.client().ports?)
    }

    /// Whether the send queue can be read, waiting shortly for tmux's answer.
    pub fn measurable(&self) -> bool {
        let start = Instant::now();
        while self.queue().is_none() {
            if start.elapsed() > Duration::from_millis(60) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        true
    }

    /// Note that `bytes` were written.
    pub fn wrote(&mut self, bytes: usize) {
        let now = Instant::now();
        if self.sent == 0 {
            self.from = now;
        }
        self.sent += bytes as u64;
        self.last_write = Some(now);
    }

    /// Whether more may be written without queueing for long. `busy`: the
    /// user is scrolling, so keep the queue in front of the text short.
    pub fn ready(&mut self, busy: bool) -> bool {
        let now = Instant::now();
        if self.last_write.is_some_and(|t| now - t < SETTLE) {
            return false;
        }
        let Some((queue, window)) = self.queue() else {
            self.rate = BLIND_RATE;
            let due = self.from + Duration::from_secs_f64(self.sent as f64 / BLIND_RATE);
            if due <= now {
                self.sent = 0;
            }
            return due <= now + Duration::from_millis(50);
        };
        self.measure(queue, now);
        // The queue includes what is on its way for one round trip: less
        // than that would leave the connection idle.
        let flying = self.rate * self.watch.client().rtt;
        let limit = if busy {
            flying + (self.rate * 0.04).max(10e3)
        } else {
            (flying + (self.rate * 0.12).max(24e3)).min(window as f64 + 32e3)
        };
        (queue as f64) < limit
    }

    fn measure(&mut self, queue: u64, now: Instant) {
        let took = (now - self.from).as_secs_f64();
        if queue < DRAINED {
            // it could have carried more: a lower bound
            if self.sent > 32 * 1024 {
                self.rate = self.rate.max(self.sent as f64 / took.max(1e-3));
            }
        } else if took > 0.2 && self.sent > 0 {
            let through = (self.sent + self.queued).saturating_sub(queue);
            self.rate = 0.5 * self.rate + 0.5 * (through as f64 / took);
        } else {
            return;
        }
        self.rate = self.rate.clamp(20e3, 200e6);
        LAST_RATE.store(self.rate as u64, Ordering::Relaxed);
        (self.from, self.queued, self.sent) = (now, queue, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_send_queue() {
        assert_eq!(
            parse_connection("10.0.0.2 61878 10.0.0.1 22"),
            Some((22, 61878))
        );
        assert_eq!(parse_connection(""), None);
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1 0 100 0 0 10 0\n\
   1: 0100000A:0016 0200000A:F1B6 01 00012000:00000000 01:00000014 00000000     0        0 2 4 0 24 4 31 20 18\n";
        assert_eq!(parse_queue(table, (22, 61878)), Some((0x12000, 20 * 1448)));
        assert_eq!(parse_queue(table, (22, 1)), None);
        let ss = "0 72 10.0.0.1:22 10.0.0.2:61878\n\t cubic rto:241 rtt:40.268/12.427 minrtt:32.5 snd_wnd:131072\n";
        assert_eq!(parse_rtt(ss), Some(0.0325));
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
        assert_eq!(parse_tmux(" 0\n"), Some((String::new(), false)));
    }

    #[test]
    fn measures_the_rate() {
        let mut l = Link::new(false);
        l.rate = START_RATE;
        let t = Instant::now();
        (l.from, l.sent) = (t, 300_000);
        // 100 kB of 300 kB are still queued after a second
        l.measure(100_000, t + Duration::from_secs(1));
        assert_eq!(l.rate, 0.5 * START_RATE + 0.5 * 200e3);
        // drained in 0.1 s: at least that fast
        l.sent = 1_000_000;
        l.measure(0, t + Duration::from_millis(1100));
        assert!(l.rate > 9e6);
    }
}
