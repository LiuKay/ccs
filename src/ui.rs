//! Terminal UI: the account picker and hidden token input. Everything is drawn on
//! /dev/tty, so stdout stays clean for the shell function that captures the selection.

use crate::store::Account;
use crate::{cache, fmt, refresh, view};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::process::Child;
use std::time::{Duration, Instant};

const SPIN: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Raw-mode session on /dev/tty. Dropping it restores the terminal on every exit path.
struct Tty {
    out: File,
}

impl Tty {
    fn open(hide_cursor: bool) -> Result<Tty, String> {
        let out = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|e| format!("无法打开终端 /dev/tty: {e}"))?;
        terminal::enable_raw_mode().map_err(|e| format!("无法设置终端: {e}"))?;
        let mut tty = Tty { out };
        if hide_cursor {
            // Hide cursor; disable auto-wrap so an over-long line can never wrap and break redraws.
            tty.write("\x1b[?25l\x1b[?7l");
        }
        Ok(tty)
    }

    fn write(&mut self, s: &str) {
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        self.write("\x1b[?7h\x1b[?25h");
        let _ = terminal::disable_raw_mode();
    }
}

/// Called from the panic hook: leave the terminal usable even if something goes wrong.
pub fn restore_terminal() {
    if terminal::is_raw_mode_enabled().unwrap_or(false) {
        if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/tty") {
            let _ = f.write_all(b"\r\n\x1b[?7h\x1b[?25h");
        }
        let _ = terminal::disable_raw_mode();
    }
}

enum Act {
    None,
    Up,
    Down,
    Top,
    Bottom,
    Choose(usize),
    Cancel,
    Refresh,
}

fn action(k: KeyEvent, cursor: usize, n: usize) -> Act {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Char('c') | KeyCode::Char('d') if ctrl => Act::Cancel,
        KeyCode::Char('p') if ctrl => Act::Up,
        KeyCode::Char('n') if ctrl => Act::Down,
        _ if ctrl => Act::None,
        KeyCode::Esc | KeyCode::Char('q') => Act::Cancel,
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => Act::Up,
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => Act::Down,
        KeyCode::Home | KeyCode::Char('g') => Act::Top,
        KeyCode::End | KeyCode::Char('G') => Act::Bottom,
        KeyCode::Enter => Act::Choose(cursor),
        KeyCode::Char('r') => Act::Refresh,
        KeyCode::Char(c @ '1'..='9') => {
            let i = c as usize - '1' as usize;
            if i < n {
                Act::Choose(i)
            } else {
                Act::None
            }
        }
        _ => Act::None,
    }
}

/// Move the cursor back to the first line we drew (column 0).
fn rewind(drawn: usize) -> String {
    let mut s = String::from("\r");
    if drawn > 1 {
        s.push_str(&format!("\x1b[{}A", drawn - 1));
    }
    s
}

struct Frame {
    text: String,
    lines: usize,
}

#[allow(clippy::too_many_arguments)]
fn render(
    accounts: &[Account],
    cache: &cache::Cache,
    current: Option<usize>,
    cursor: usize,
    offset: &mut usize,
    refreshing: bool,
    forced_since: Option<i64>,
    warnings: &[String],
    (width, height): (usize, usize),
) -> Frame {
    let n = accounts.len();
    let color = fmt::color_enabled();
    let max = Some(width.saturating_sub(1).max(1));

    // Fit everything into the terminal height: header + rows + warnings.
    let avail = height.max(2) - 1;
    let shown_warnings = warnings.len().min(avail.saturating_sub(1));
    let visible = (avail - shown_warnings).clamp(1, n.max(1));
    if cursor < *offset {
        *offset = cursor;
    }
    if cursor >= *offset + visible {
        *offset = cursor + 1 - visible;
    }

    let mut lines: Vec<String> = Vec::new();
    let mut header = fmt::Line::default();
    header.push(" 选择 Claude 账号", fmt::PLAIN.bold());
    header.push("   ↑↓ 选择 · Enter 确认 · 1-9 直选 · r 刷新额度 · q 取消", fmt::DIM);
    if visible < n {
        header.push(format!("   {}/{}", cursor + 1, n), fmt::DIM);
    }
    lines.push(header.render(color, max));

    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let cx = view::Ctx {
        now: fmt::now_secs(),
        today: fmt::today(),
        name_width: view::name_width(accounts),
        spin: SPIN[(millis / 100) as usize % SPIN.len()],
        refreshing,
        forced_since,
    };
    for i in *offset..(*offset + visible).min(n) {
        let a = &accounts[i];
        let row = view::row(a, cache::lookup(cache, a), &cx, Some(i == cursor), current == Some(i));
        lines.push(row.render(color, max));
    }
    for w in warnings.iter().take(shown_warnings) {
        let mut l = fmt::Line::default();
        l.push(format!("  ⚠ {w}"), fmt::YELLOW);
        lines.push(l.render(color, max));
    }

    let count = lines.len();
    // Each line clears its own tail, so redraws never flicker.
    let text = lines.iter().map(|l| format!("{l}\x1b[K")).collect::<Vec<_>>().join("\r\n");
    Frame { text, lines: count }
}

/// Interactive picker. Returns the chosen index, or None if cancelled.
pub fn pick(accounts: &[Account], warnings: &[String], current: Option<usize>) -> Result<Option<usize>, String> {
    let n = accounts.len();
    let mut cache = cache::load();
    let mut sig = cache::signature();

    let mut bg: Option<Child> = None;
    let mut refreshing = cache::refresher_running();
    let mut forced_since: Option<i64> = None;
    let now = fmt::now_secs();
    if !refreshing && accounts.iter().any(|a| cache::is_stale(cache::lookup(&cache, a), now)) {
        bg = refresh::spawn_background(false);
        refreshing = bg.is_some();
    }

    let mut tty = Tty::open(true)?;
    let mut cursor = 0usize;
    let mut offset = 0usize;
    let mut drawn = 0usize;
    let mut last_text = String::new();
    let mut last_poll = Instant::now();

    let result = loop {
        if last_poll.elapsed() >= Duration::from_millis(200) {
            last_poll = Instant::now();
            let s = cache::signature();
            if s != sig {
                sig = s;
                cache = cache::load();
            }
            if let Some(c) = bg.as_mut() {
                if !matches!(c.try_wait(), Ok(None)) {
                    bg = None;
                }
            }
            refreshing = bg.is_some() || cache::refresher_running();
            if !refreshing {
                forced_since = None;
            }
        }

        let size = terminal::size().map(|(w, h)| (w as usize, h as usize)).unwrap_or((80, 24));
        let frame = render(accounts, &cache, current, cursor, &mut offset, refreshing, forced_since, warnings, size);
        if frame.text != last_text {
            tty.write(&format!("{}{}\x1b[J", rewind(drawn), frame.text));
            drawn = frame.lines;
            last_text = frame.text;
        }

        let ready = event::poll(Duration::from_millis(80)).map_err(|e| format!("读取按键失败: {e}"))?;
        if !ready {
            continue;
        }
        match event::read().map_err(|e| format!("读取按键失败: {e}"))? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match action(k, cursor, n) {
                Act::None => {}
                Act::Up => cursor = (cursor + n - 1) % n,
                Act::Down => cursor = (cursor + 1) % n,
                Act::Top => cursor = 0,
                Act::Bottom => cursor = n - 1,
                Act::Choose(i) => break Some(i),
                Act::Cancel => break None,
                Act::Refresh => {
                    if !refreshing {
                        bg = refresh::spawn_background(true);
                        refreshing = bg.is_some();
                        if refreshing {
                            forced_since = Some(fmt::now_secs());
                        }
                    }
                }
            },
            // Resize and anything else: the next loop iteration redraws as needed.
            _ => {}
        }
    };

    // Erase the picker, leaving the terminal exactly as it was before.
    tty.write(&format!("{}\x1b[J", rewind(drawn)));
    drop(tty);
    // A refresher that is still running lives in its own session and finishes on its own.
    if let Some(mut c) = bg {
        let _ = c.try_wait();
    }
    Ok(result)
}

/// Read a secret without echoing it; shows only how many characters were entered.
pub fn read_secret(prompt: &str) -> Result<String, String> {
    let mut tty = Tty::open(false)?;
    let mut s = String::new();
    let draw = |tty: &mut Tty, s: &str| {
        let count = if s.is_empty() { String::new() } else { format!("[已输入 {} 个字符]", s.chars().count()) };
        tty.write(&format!("\r\x1b[K{prompt}{count}"));
    };
    draw(&mut tty, &s);
    loop {
        match event::read().map_err(|e| format!("读取输入失败: {e}"))? {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                match k.code {
                    KeyCode::Enter => break,
                    KeyCode::Char('c') | KeyCode::Char('d') if ctrl => {
                        tty.write("\r\n");
                        return Err("已取消".into());
                    }
                    KeyCode::Esc => {
                        tty.write("\r\n");
                        return Err("已取消".into());
                    }
                    KeyCode::Char('u') if ctrl => s.clear(),
                    KeyCode::Backspace => {
                        s.pop();
                    }
                    KeyCode::Char(c) if !ctrl => s.push(c),
                    _ => {}
                }
                draw(&mut tty, &s);
            }
            _ => {}
        }
    }
    tty.write("\r\n");
    Ok(s)
}
