//! Shared application context and interactive screen handling.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use crate::kitty::Kitty;
use crate::term::{Caps, Env, WinSize};
use crate::ui::Theme;

#[derive(Clone, Debug)]
pub struct Opts {
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub offline: bool,
    pub lossless: bool,
    pub mute: bool,
    pub start: f64,
    pub looping: bool,
    pub lang: Option<String>,
}

#[derive(Clone)]
pub struct Ctx {
    pub env: Env,
    pub caps: Caps,
    pub kitty: Kitty,
    pub theme: Theme,
    pub opts: Opts,
}

/// Rows reserved at the bottom of interactive views: status line + key hints.
pub const CHROME_ROWS: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Next,
    Prev,
    Quit,
}

impl Ctx {
    /// Terminal size with pixel dimensions filled in when the kernel does not
    /// report them (e.g. some ssh setups), and inline overrides applied.
    pub fn size(&self) -> WinSize {
        let mut ws = crate::term::raw_size().unwrap_or(WinSize {
            cols: 80,
            rows: 24,
            px_w: 0,
            px_h: 0,
        });
        // Some terminals (e.g. Ghostty) include window padding in the pixel size,
        // which overestimates the cell size. The terminal's own cell size report
        // (CSI 16 t) is exact; take the smaller value, so a stale report after a
        // font size change can only make images slightly smaller, never overlap.
        if let Some((cw, ch)) = self.caps.cell_px {
            if ws.px_w == 0 || cw * (ws.cols as u32) < ws.px_w {
                ws.px_w = cw * ws.cols as u32;
            }
            if ws.px_h == 0 || ch * (ws.rows as u32) < ws.px_h {
                ws.px_h = ch * ws.rows as u32;
            }
        }
        ws
    }

    /// Size of the drawing area for inline output (fzf preview, --width/--height).
    pub fn inline_size(&self) -> WinSize {
        let full = self.size();
        let (cw, ch) = full.cell();
        let (mut cols, mut rows) = (full.cols, full.rows.saturating_sub(1).max(1));
        if let Some((c, l)) = self.env.fzf {
            cols = c;
            rows = l;
        }
        if let Some(w) = self.opts.width {
            cols = w;
        }
        if let Some(h) = self.opts.height {
            rows = h;
        }
        WinSize {
            cols,
            rows,
            px_w: (cols as f64 * cw) as u32,
            px_h: (rows as f64 * ch) as u32,
        }
    }

    pub fn write(&self, data: &[u8]) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(data);
        let _ = out.flush();
    }
}

/// Alternate screen + raw mode + mouse reporting for the lifetime of the value.
pub struct Screen;

const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?7l";
const LEAVE: &str =
    "\x1b[?7h\x1b[?1007l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[0m\x1b[?25h\x1b[?1049l";

static SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Inside tmux, graphics ask for the arrow pointer (see `kitty`); the
/// terminal's text pointer comes back on leaving.
static ARROW_POINTER: AtomicBool = AtomicBool::new(false);

fn leave_seq() -> String {
    if ARROW_POINTER.load(Ordering::Relaxed) {
        format!(
            "{}{LEAVE}",
            crate::kitty::tmux_wrap(crate::kitty::TEXT_POINTER)
        )
    } else {
        LEAVE.to_string()
    }
}

thread_local! {
    static QUIET_PANICS: Cell<bool> = const { Cell::new(false) };
}

/// Restore the terminal before a panic message is printed.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if QUIET_PANICS.get() {
            return;
        }
        if SCREEN_ACTIVE.load(Ordering::Relaxed) {
            let _ = std::io::stdout().write_all(leave_seq().as_bytes());
            let _ = std::io::stdout().flush();
            let _ = crossterm::terminal::disable_raw_mode();
        }
        prev(info);
    }));
}

/// Run `f`, turning a panic into None without touching the terminal. For
/// third-party code that is fed untrusted input.
pub fn quiet_panics<T>(f: impl FnOnce() -> T) -> Option<T> {
    let before = QUIET_PANICS.replace(true);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
    QUIET_PANICS.set(before);
    r
}

impl Screen {
    /// `tmux`: shw runs inside tmux.
    pub fn enter(tmux: bool) -> Result<Screen> {
        ARROW_POINTER.store(tmux, Ordering::Relaxed);
        crossterm::terminal::enable_raw_mode()?;
        SCREEN_ACTIVE.store(true, Ordering::Relaxed);
        let mut out = std::io::stdout().lock();
        out.write_all(ENTER.as_bytes())?;
        out.flush()?;
        Ok(Screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        SCREEN_ACTIVE.store(false, Ordering::Relaxed);
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(leave_seq().as_bytes());
        let _ = out.flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The user's editor: `$VISUAL`, then `$EDITOR`, then `vi`.
pub fn editor() -> String {
    ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| "vi".into())
}

/// Leave the full-screen mode, run the user's editor on `path` and wait for
/// it, then restore the screen. The editor value may contain arguments (e.g.
/// `code -w`), so it runs through `sh`; the path is passed as a separate
/// argument, never spliced into the command line.
pub fn edit_file(path: &std::path::Path) -> Result<std::process::ExitStatus> {
    let editor = editor();
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(leave_seq().as_bytes());
        let _ = out.flush();
    }
    let _ = crossterm::terminal::disable_raw_mode();
    SCREEN_ACTIVE.store(false, Ordering::Relaxed);
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(path)
        .status();
    crossterm::terminal::enable_raw_mode()?;
    SCREEN_ACTIVE.store(true, Ordering::Relaxed);
    {
        let mut out = std::io::stdout().lock();
        out.write_all(ENTER.as_bytes())?;
        out.flush()?;
    }
    Ok(status?)
}

/// Hand the mouse back to the terminal so text can be selected and copied
/// natively; the wheel still scrolls because alternate-scroll mode (1007)
/// turns it into arrow keys.
pub const MOUSE_TO_TERMINAL: &[u8] = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?1007h";
/// Report mouse events (clicks, drags, wheel) to shw again.
pub const MOUSE_TO_APP: &[u8] = b"\x1b[?1007l\x1b[?1000h\x1b[?1002h\x1b[?1006h";
/// Inside tmux, documents take the wheel themselves: tmux ignores
/// alternate-scroll mode (1007) and, with `mouse on`, drops wheel events
/// for alternate-screen panes that don't report the mouse. Only presses and
/// the wheel are reported, no drags; Shift+drag still selects text in the
/// outer terminal.
pub const MOUSE_WHEEL_ONLY: &[u8] = b"\x1b[?1007l\x1b[?1002l\x1b[?1000h\x1b[?1006h";

/// Mouse mode for documents (markdown, code, text).
pub fn doc_mouse(ctx: &Ctx) -> &'static [u8] {
    if ctx.env.tmux {
        MOUSE_WHEEL_ONLY
    } else {
        MOUSE_TO_TERMINAL
    }
}

/// Open a link (as vetted by the Markdown renderer) in the system's default
/// application.
pub fn open_link(url: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub fn is_quit(ev: &Event) -> bool {
    match ev {
        Event::Key(KeyEvent {
            code: KeyCode::Char('q'),
            ..
        })
        | Event::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => true,
        Event::Key(KeyEvent {
            code: KeyCode::Char('c'),
            modifiers,
            ..
        }) => modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Switching files without flicker: a view that is left for the next or
// previous file does not clear the screen. Its last frame stays up while the
// next file loads, the next view draws over it, and only then are the old
// images freed.

/// How long after the next view's first frame the previous view's images are
/// freed when using placeholders: tmux passes graphics commands on at once but
/// may redraw the new cells a little later.
const RETIRE_DELAY: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Retired {
    /// Escape sequences that free the images of views that were left.
    cmds: Vec<u8>,
    due: Option<Instant>,
}

thread_local! {
    static RETIRED: RefCell<Retired> = RefCell::default();
}

/// Queue the commands that free a left view's images until the next view has
/// drawn over them.
pub fn retire(cmds: &[u8]) {
    RETIRED.with_borrow_mut(|r| {
        r.cmds.extend_from_slice(cmds);
        r.due = None;
    });
}

/// Call with a view's frame composed in `out`, after the commands that draw
/// it: frees the previous view's images in the same write (direct
/// placements) or shortly afterwards (placeholders).
pub fn replace_previous(ctx: &Ctx, out: &mut Vec<u8>) {
    RETIRED.with_borrow_mut(|r| {
        if r.cmds.is_empty() {
        } else if ctx.kitty.placeholders {
            r.due.get_or_insert_with(|| Instant::now() + RETIRE_DELAY);
        } else {
            out.append(&mut r.cmds);
        }
    });
}

/// Free whatever is still queued (when quitting).
pub fn flush_retired() {
    let cmds = RETIRED.with_borrow_mut(|r| std::mem::take(r).cmds);
    if !cmds.is_empty() {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&cmds);
        let _ = out.flush();
    }
}

/// Escape sequences that erase the top `area_rows` rows of a `cols` wide
/// screen, except the cells in `keep` (row, column, rows, columns; 0-based).
pub fn erase_around(area_rows: u32, cols: u32, keep: Option<(u32, u32, u32, u32)>) -> String {
    let mut s = String::from("\x1b[0m");
    for r in 0..area_rows {
        match keep {
            Some((row, col, rows, w)) if r >= row && r < row + rows => {
                if col > 0 {
                    s.push_str(&format!("\x1b[{};1H\x1b[{col}X", r + 1));
                }
                if col + w < cols {
                    s.push_str(&format!("\x1b[{};{}H\x1b[K", r + 1, col + w + 1));
                }
            }
            _ => s.push_str(&format!("\x1b[{};1H\x1b[2K", r + 1)),
        }
    }
    s
}

/// Read all immediately available events (coalesces mouse-wheel bursts).
pub fn read_events(mut timeout: Duration) -> Result<Vec<Event>> {
    if let Some(due) = RETIRED.with_borrow(|r| r.due) {
        let left = due.saturating_duration_since(Instant::now());
        if left.is_zero() {
            flush_retired();
        } else {
            timeout = timeout.min(left);
        }
    }
    let mut evs = Vec::new();
    if crossterm::event::poll(timeout)? {
        evs.push(crossterm::event::read()?);
        while evs.len() < 256 && crossterm::event::poll(std::time::Duration::ZERO)? {
            evs.push(crossterm::event::read()?);
        }
    }
    // Ignore key releases (kitty keyboard protocol)
    evs.retain(
        |e| !matches!(e, Event::Key(k) if k.kind == crossterm::event::KeyEventKind::Release),
    );
    Ok(evs)
}

pub fn pos_label(pos: (usize, usize)) -> String {
    if pos.1 > 1 {
        format!("  [{}/{}]", pos.0 + 1, pos.1)
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Startup timing trace: `SHW_TRACE=1 shw file` prints phase timings on exit.

struct Trace {
    start: Instant,
    marks: Mutex<Vec<(f64, String)>>,
}

fn tracer() -> Option<&'static Trace> {
    static T: OnceLock<Option<Trace>> = OnceLock::new();
    T.get_or_init(|| {
        std::env::var_os("SHW_TRACE").map(|_| Trace {
            start: Instant::now(),
            marks: Mutex::new(Vec::new()),
        })
    })
    .as_ref()
}

/// Record a timing mark (no-op unless SHW_TRACE is set).
pub fn trace(label: impl Into<String>) {
    if let Some(t) = tracer() {
        let ms = t.start.elapsed().as_secs_f64() * 1000.0;
        if let Ok(mut m) = t.marks.lock() {
            m.push((ms, label.into()));
        }
    }
}

/// Print the collected marks to stderr (call after leaving the alternate screen).
pub fn print_trace() {
    if let Some(t) = tracer() {
        if let Ok(m) = t.marks.lock() {
            let mut prev = 0.0;
            for (ms, label) in m.iter() {
                eprintln!("shw trace {ms:8.1} ms  (+{:7.1})  {label}", ms - prev);
                prev = *ms;
            }
        }
    }
}
