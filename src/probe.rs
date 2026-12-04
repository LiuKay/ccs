//! Quota probe. Runs Claude Code itself (`claude -p`, cheapest model, no tools) with one
//! token, and reads the `rate_limit_event` it emits in stream-json mode. That event carries
//! the 5-hour and weekly windows Claude Code parses from the `anthropic-ratelimit-unified-*`
//! response headers.

use crate::cache::Window;
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(60);
const PARALLEL: usize = 4;

const ARGS: &[&str] = &[
    "-p",
    "hi",
    "--model",
    "haiku",
    "--output-format",
    "stream-json",
    "--verbose",
    "--tools",
    "",
    "--strict-mcp-config",
    "--disable-slash-commands",
    "--no-session-persistence",
    "--setting-sources",
    "",
    "--system-prompt",
    "Reply with OK.",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Data {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
    pub status: Option<String>,
    /// Top-level `resetsAt` (unix seconds): when the currently binding limit resets.
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Ok(Data),
    /// 401: token invalid, expired or revoked.
    Auth(String),
    /// Anything else (network, timeout, claude missing, no data).
    Fail(String),
}

pub fn claude_bin() -> String {
    std::env::var("CCS_CLAUDE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "claude".to_string())
}

fn command(token: &str, cwd: &Path) -> Command {
    let mut c = Command::new(claude_bin());
    c.args(ARGS);
    // Only this token may authenticate the probe: drop every other auth/provider/base-URL
    // override (and Claude Code session markers) from the environment.
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str() {
            if k.starts_with("ANTHROPIC_") || k.starts_with("CLAUDE_CODE_") || k == "CLAUDECODE" || k.starts_with("CCS_") {
                c.env_remove(k);
            }
        }
    }
    c.env("CLAUDE_CODE_OAUTH_TOKEN", token)
        .env("CLAUDE_CODE_MAX_RETRIES", "2")
        .env("DISABLE_AUTOUPDATER", "1")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

pub fn probe(token: &str, cwd: &Path) -> Outcome {
    run(token, cwd, None)
}

/// Same as `probe`, also returning the relevant raw stream-json lines (never contains the token).
pub fn probe_debug(token: &str, cwd: &Path) -> (Outcome, Vec<String>) {
    let mut raw = Vec::new();
    let outcome = run(token, cwd, Some(&mut raw));
    (outcome, raw)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Signal the child only if it has not been reaped. Reaping happens under the same lock,
/// so the pid cannot have been recycled.
fn signal_if_running(child: &Mutex<Child>, sig: libc::c_int) {
    let mut c = lock(child);
    if let Ok(None) = c.try_wait() {
        // SAFETY: plain kill(2) on our own, unreaped child.
        unsafe {
            libc::kill(c.id() as libc::pid_t, sig);
        }
    }
}

fn run(token: &str, cwd: &Path, mut raw: Option<&mut Vec<String>>) -> Outcome {
    let mut child = match command(token, cwd).spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Outcome::Fail(format!("找不到 claude 命令（{}），请确认 Claude Code 已安装并在 PATH 中", claude_bin()))
        }
        Err(e) => return Outcome::Fail(format!("无法启动 claude: {e}")),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(child));

    // Watchdog: SIGTERM after TIMEOUT, SIGKILL 3s later.
    let timed_out = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    {
        let child = Arc::clone(&child);
        let timed_out = Arc::clone(&timed_out);
        thread::spawn(move || {
            if done_rx.recv_timeout(TIMEOUT) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            timed_out.store(true, Ordering::SeqCst);
            signal_if_running(&child, libc::SIGTERM);
            if done_rx.recv_timeout(Duration::from_secs(3)) == Err(RecvTimeoutError::Timeout) {
                signal_if_running(&child, libc::SIGKILL);
            }
        });
    }

    // Drain stderr concurrently so the child can never block on a full pipe.
    let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();
    if let Some(mut se) = stderr {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = se.read_to_end(&mut buf);
            let _ = err_tx.send(buf);
        });
    } else {
        drop(err_tx);
    }

    let mut parser = Parser::default();
    if let Some(so) = stdout {
        let mut reader = BufReader::new(so);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let line = line.trim_end();
                    if parser.feed(line) {
                        if let Some(r) = raw.as_deref_mut() {
                            r.push(line.to_string());
                        }
                    }
                }
            }
        }
    }

    // Reap. The watchdog still bounds this if the child closed stdout but keeps running.
    loop {
        let exited = !matches!(lock(&child).try_wait(), Ok(None));
        if exited {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    drop(done_tx);

    let stderr_text = err_rx
        .recv_timeout(Duration::from_secs(2))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    parser.finish(&stderr_text, timed_out.load(Ordering::SeqCst))
}

/// Probe many tokens, at most PARALLEL at a time. `on_done` runs on the calling thread.
pub fn run_many(jobs: Vec<(usize, String)>, cwd: &Path, mut on_done: impl FnMut(usize, Outcome)) {
    let workers = PARALLEL.min(jobs.len());
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
    let (tx, rx) = mpsc::channel();
    for _ in 0..workers {
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        let cwd = cwd.to_path_buf();
        thread::spawn(move || loop {
            let job = lock(&queue).pop_front();
            let Some((idx, token)) = job else { break };
            let outcome = probe(&token, &cwd);
            if tx.send((idx, outcome)).is_err() {
                break;
            }
        });
    }
    drop(tx);
    for (idx, outcome) in rx {
        on_done(idx, outcome);
    }
}

#[derive(Default)]
pub struct Parser {
    info: Option<Value>,
    result: Option<Value>,
    auth_failed: bool,
}

impl Parser {
    /// Consume one stream-json line. Returns true if the line is relevant for debugging.
    pub fn feed(&mut self, line: &str) -> bool {
        if line.is_empty() {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { return false };
        match v.get("type").and_then(Value::as_str) {
            Some("rate_limit_event") => {
                if let Some(info) = v.get("rate_limit_info") {
                    self.info = Some(info.clone());
                }
                true
            }
            Some("assistant") => {
                if v.get("error").and_then(Value::as_str) == Some("authentication_failed") {
                    self.auth_failed = true;
                    return true;
                }
                false
            }
            Some("result") => {
                self.result = Some(v);
                true
            }
            Some("system") => v.get("subtype").and_then(Value::as_str) == Some("api_retry"),
            _ => false,
        }
    }

    pub fn finish(self, stderr: &str, timed_out: bool) -> Outcome {
        let res = self.result.as_ref();
        let field = |k: &str| res.and_then(|r| r.get(k));
        let status = field("api_error_status").and_then(Value::as_i64);
        let text = field("result").and_then(Value::as_str).map(clean).filter(|s| !s.is_empty());

        if self.auth_failed
            || status == Some(401)
            || field("api_error_type").and_then(Value::as_str) == Some("authentication_error")
        {
            return Outcome::Auth(text.unwrap_or_else(|| "401 认证失败".into()));
        }
        // Usage data wins even if the request itself was refused (e.g. 429 at the limit).
        if let Some(d) = self.info.as_ref().and_then(parse_info) {
            return Outcome::Ok(d);
        }
        if timed_out {
            return Outcome::Fail(format!("查询超时（{} 秒）", TIMEOUT.as_secs()));
        }
        if field("is_error").and_then(Value::as_bool).unwrap_or(false) {
            return Outcome::Fail(text.unwrap_or_else(|| match status {
                Some(s) => format!("API 错误 {s}"),
                None => "请求失败".into(),
            }));
        }
        if res.is_some() {
            return Outcome::Fail("请求成功，但 Claude Code 没有返回额度信息".into());
        }
        let tail = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(clean);
        Outcome::Fail(tail.unwrap_or_else(|| "claude 没有任何输出就退出了".into()))
    }
}

/// Single line, no control characters, bounded length.
fn clean(s: &str) -> String {
    let one: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let one = one.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 120 {
        one.chars().take(119).collect::<String>() + "…"
    } else {
        one
    }
}

/// `rate_limit_info` → windows. Prefers `unifiedWindows.{five_hour,seven_day}`; falls back to
/// the top-level `rateLimitType`/`utilization`/`resetsAt` triple.
pub fn parse_info(info: &Value) -> Option<Data> {
    let windows = info.get("unifiedWindows");
    let mut five = window(windows.and_then(|w| w.get("five_hour")));
    let mut seven = window(windows.and_then(|w| w.get("seven_day")));
    match info.get("rateLimitType").and_then(Value::as_str) {
        Some("five_hour") if five.is_none() => five = window(Some(info)),
        Some("seven_day") if seven.is_none() => seven = window(Some(info)),
        _ => {}
    }
    let status = info.get("status").and_then(Value::as_str).map(str::to_string);
    if five.is_none() && seven.is_none() && status.is_none() {
        return None;
    }
    let resets_at = info
        .get("resetsAt")
        .and_then(Value::as_f64)
        .filter(|r| r.is_finite() && *r > 0.0)
        .map(|r| r.round() as i64);
    Some(Data { five_hour: five, seven_day: seven, status, resets_at })
}

fn window(v: Option<&Value>) -> Option<Window> {
    let v = v?;
    let u = v.get("utilization")?.as_f64()?;
    let r = v.get("resetsAt")?.as_f64()?;
    if !u.is_finite() || !r.is_finite() || r <= 0.0 {
        return None;
    }
    Some(Window {
        utilization: u.max(0.0),
        resets_at: r.round() as i64,
        status: v.get("status").and_then(Value::as_str).map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_lines(lines: &[&str]) -> Outcome {
        let mut p = Parser::default();
        for l in lines {
            p.feed(l);
        }
        p.finish("", false)
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","model":"claude-haiku-5-5","apiKeySource":"none"}"#;

    #[test]
    fn success_with_unified_windows() {
        let ev = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1790000000,"rateLimitType":"five_hour","utilization":0.12,"unifiedWindows":{"five_hour":{"utilization":0.12,"resetsAt":1790000000,"status":"allowed"},"seven_day":{"utilization":0.034,"resetsAt":1790500000}}},"uuid":"u","session_id":"s"}"#;
        let res = r#"{"type":"result","subtype":"success","is_error":false,"result":"OK"}"#;
        let o = run_lines(&[INIT, ev, res]);
        let Outcome::Ok(d) = o else { panic!("{o:?}") };
        assert_eq!(d.five_hour.as_ref().unwrap().utilization, 0.12);
        assert_eq!(d.five_hour.as_ref().unwrap().resets_at, 1_790_000_000);
        assert_eq!(d.seven_day.as_ref().unwrap().resets_at, 1_790_500_000);
        assert_eq!(d.status.as_deref(), Some("allowed"));
        assert_eq!(d.resets_at, Some(1_790_000_000));
    }

    #[test]
    fn falls_back_to_top_level_window() {
        let ev = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1790000000.4,"rateLimitType":"seven_day","utilization":0.81}}"#;
        let Outcome::Ok(d) = run_lines(&[ev]) else { panic!() };
        assert!(d.five_hour.is_none());
        let w = d.seven_day.unwrap();
        assert_eq!((w.utilization, w.resets_at), (0.81, 1_790_000_000));
        assert_eq!(w.status.as_deref(), Some("allowed_warning"));
        assert_eq!(d.resets_at, Some(1_790_000_000));
    }

    #[test]
    fn rate_limited_still_reports_usage() {
        let ev = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","unifiedWindows":{"five_hour":{"utilization":1.0,"resetsAt":1790000000,"status":"rejected"}}}}"#;
        let res = r#"{"type":"result","is_error":true,"api_error_status":429,"result":"limit reached"}"#;
        let Outcome::Ok(d) = run_lines(&[ev, res]) else { panic!() };
        assert_eq!(d.status.as_deref(), Some("rejected"));
    }

    #[test]
    fn invalid_token_is_auth_error() {
        // Shape captured from Claude Code 2.1.332 with a bogus token.
        let retry = r#"{"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,"retry_delay_ms":590,"error_status":401,"error":"authentication_failed"}"#;
        let asst = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Failed to authenticate. API Error: 401 OAuth access token is invalid."}]},"error":"authentication_failed","api_error_status":401}"#;
        let res = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":401,"api_error_type":"authentication_error","result":"Failed to authenticate. API Error: 401 OAuth access token is invalid."}"#;
        let mut p = Parser::default();
        assert!(!p.feed(INIT));
        assert!(p.feed(retry));
        assert!(p.feed(asst));
        assert!(p.feed(res));
        match p.finish("", false) {
            Outcome::Auth(m) => assert!(m.contains("401")),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn other_failures() {
        let res = r#"{"type":"result","is_error":true,"api_error_status":500,"result":"API Error: 500\nInternal"}"#;
        assert_eq!(run_lines(&[res]), Outcome::Fail("API Error: 500 Internal".into()));
        let ok = r#"{"type":"result","is_error":false,"result":"OK"}"#;
        assert!(matches!(run_lines(&[ok]), Outcome::Fail(_)));
        let mut p = Parser::default();
        p.feed("not json");
        assert_eq!(
            p.finish("error: unknown option '--tools'\n", false),
            Outcome::Fail("error: unknown option '--tools'".into())
        );
        assert!(matches!(Parser::default().finish("", true), Outcome::Fail(m) if m.contains("超时")));
    }
}
