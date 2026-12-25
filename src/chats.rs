//! `ccs continue`: carry on Claude Code chats in Alma that stopped at a usage limit, on another
//! account. Alma quits and reopens the chat's `claude` (the same session, in the same terminal),
//! and the shell integration gives the new process the account picked.
//!
//! Only the user starts it and only the user picks the account: nothing here watches for a limit
//! or chooses an account by itself. Alma is reached through its own `alma` command, which is
//! handed no token.
//!
//! Which chat holds which session, and on which account, comes from Claude Code's status line
//! (`ccs statusline`), as does the proof that a reopened chat runs on the new account.

use crate::cache;
use crate::store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

const DAY: i64 = 86_400;
/// Chats that stopped longer ago than this were left behind on purpose.
const RECENT: Duration = Duration::from_secs(3 * 86_400);
/// How long a reopened chat gets to draw its status line.
const REOPEN: Duration = Duration::from_secs(60);
const PARALLEL: usize = 4;
const MESSAGE: &str = "继续";

/// What a chat's status line last told.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Seen {
    pub session: String,
    pub transcript: PathBuf,
    pub account: String,
    pub at: i64,
}

type Book = BTreeMap<String, Seen>;

fn book_file() -> Option<PathBuf> {
    cache::dir().ok().map(|d| d.join("chats.json"))
}

fn load_book() -> Book {
    book_file()
        .and_then(|f| fs::read_to_string(f).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// The Alma chat this process runs in, as `alma herdr` names it.
pub fn own_pane() -> Option<String> {
    if let Some(p) = store::env_nonempty("HERDR_PANE_ID") {
        return Some(p);
    }
    store::env_nonempty("HC_TERMINAL_ID").map(|t| if t.starts_with("hc:") { t } else { format!("hc:{t}") })
}

/// Note what runs in `pane` now; `account` is None when it isn't one of ccs's. Called at every
/// redraw of a status line, so it writes only news (and a sign of life once a day).
pub fn note(pane: &str, session: &str, transcript: &str, account: Option<&str>, now: i64) {
    if session.is_empty() || transcript.is_empty() {
        return;
    }
    let new = account.map(|a| Seen { session: session.into(), transcript: transcript.into(), account: a.into(), at: now });
    let same = |old: Option<&Seen>| match (old, &new) {
        (None, None) => true,
        (Some(o), Some(n)) => (&o.session, &o.transcript, &o.account) == (&n.session, &n.transcript, &n.account) && now - o.at < DAY,
        _ => false,
    };
    if same(load_book().get(pane)) {
        return;
    }
    let _turn = cache::write_turn();
    let mut book = load_book();
    book.retain(|_, s| now - s.at < 30 * DAY);
    match new {
        Some(n) => book.insert(pane.into(), n),
        None => book.remove(pane),
    };
    if let (Some(f), Ok(text)) = (book_file(), serde_json::to_string_pretty(&book)) {
        let _ = store::write_atomic(&f, text.as_bytes(), 0o600);
    }
}

// ---------------------------------------------------------------------------------------------
// transcripts

/// Whether the session's last word is Claude Code's usage limit error, and if so when that limit
/// resets (0 when it doesn't say).
fn stopped_at_limit(transcript: &Path) -> Option<i64> {
    const TAIL: u64 = 1024 * 1024;
    let mut f = File::open(transcript).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut buf = Vec::new();
    f.take(TAIL).read_to_end(&mut buf).ok()?;
    limit_in(&String::from_utf8_lossy(&buf))
}

fn limit_in(tail: &str) -> Option<i64> {
    let last = tail.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(is_conversation)?;
    let limited = last["type"] == "assistant" && last["isApiErrorMessage"] == true && last["error"] == "rate_limit";
    limited.then(|| last["quotaLimits"]["resetsAt"].as_i64().unwrap_or(0))
}

/// Something the user or Claude said, not Claude Code's own bookkeeping or a slash command.
fn is_conversation(v: &Value) -> bool {
    if !matches!(v["type"].as_str(), Some("user" | "assistant")) || v["isMeta"] == true || v["isSidechain"] == true {
        return false;
    }
    let text = v["message"]["content"].as_str().unwrap_or_default();
    !(text.starts_with("<command-") || text.starts_with("<local-command-"))
}

// ---------------------------------------------------------------------------------------------
// Alma

/// A Claude Code chat open in Alma that ccs has seen.
#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub pane: String,
    pub title: String,
    pub status: String,
    pub sleeping: bool,
    pub account: String,
    /// It stopped at a usage limit, which resets then (0: unknown).
    pub limit: Option<i64>,
}

impl Chat {
    pub fn busy(&self) -> bool {
        matches!(self.status.as_str(), "working" | "disconnected")
    }
}

/// The Claude Code lines of `alma herdr chats`:
/// `    hc:t3      claude idle          Tab 1 — title  (~/folder)  [sleeping]`.
fn parse_chats(text: &str) -> Vec<(String, String, bool, String)> {
    text.lines()
        .filter(|l| l.starts_with("    "))
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let (pane, agent, status) = (words.next()?, words.next()?, words.next()?);
            if agent != "claude" || !pane.contains(':') {
                return None;
            }
            let after = l.split_once(agent)?.1.split_once(status)?.1.trim_start();
            let title = after.split("  [").next().and_then(|t| t.split("  (").next()).unwrap_or_default().trim();
            Some((pane.into(), status.into(), after.contains("  [sleeping]"), title.into()))
        })
        .collect()
}

fn alma_bin() -> PathBuf {
    let Ok(home) = store::home() else { return "alma".into() };
    let own = home.join(".local/bin/alma");
    if own.exists() { own } else { "alma".into() }
}

/// Run `alma herdr …`. Its error is the last line it wrote to stderr.
fn alma(args: &[&str], limit: Duration) -> Result<String, String> {
    let mut cmd = Command::new(alma_bin());
    cmd.arg("herdr").args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Alma needs no account, and the message is from the user, not from the chat we may run in.
    for k in ["CLAUDE_CODE_OAUTH_TOKEN", "CCS_ACCOUNT", "ALMA_THREAD_ID", "ALMA_MESSAGE_ID"] {
        cmd.env_remove(k);
    }
    let child = cmd.spawn().map_err(|e| format!("无法运行 alma 命令（需要安装 Alma）: {e}"))?;
    let pid = child.id() as libc::pid_t;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let out = match rx.recv_timeout(limit) {
        Ok(r) => r.map_err(|e| format!("alma 命令失败: {e}"))?,
        Err(_) => {
            // SAFETY: our own child; the thread that would reap it hasn't reported it gone.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            return Err(format!("alma herdr {} 超过 {} 秒没有完成", args[0], limit.as_secs()));
        }
    };
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("没有说明原因");
    Err(format!("alma herdr {} 失败: {}", args[0], last.trim_start_matches("Error: ")))
}

pub fn list() -> Result<Vec<Chat>, String> {
    let open = parse_chats(&alma(&["chats"], Duration::from_secs(20))?);
    let book = load_book();
    let recent = |p: &Path| {
        let written = fs::metadata(p).and_then(|m| m.modified()).ok()?;
        (SystemTime::now().duration_since(written).unwrap_or_default() < RECENT).then_some(())
    };
    Ok(open
        .into_iter()
        .filter_map(|(pane, status, sleeping, title)| {
            let seen = book.get(&pane)?;
            Some(Chat {
                limit: recent(&seen.transcript).and_then(|()| stopped_at_limit(&seen.transcript)),
                account: seen.account.clone(),
                pane,
                title,
                status,
                sleeping,
            })
        })
        .collect())
}

/// Bring `chats` onto `account`, which new processes in their shells already get, and tell each
/// to go on. `done` is called on this thread as each one ends.
pub fn carry_on(chats: &[Chat], account: &str, mut done: impl FnMut(&Chat, Result<(), String>)) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        for _ in 0..PARALLEL.min(chats.len()) {
            let (tx, next) = (tx.clone(), &next);
            s.spawn(move || {
                while let Some(c) = chats.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let _ = tx.send((c, carry_on_one(c, account)));
                }
            });
        }
        drop(tx);
        for (c, r) in rx {
            done(c, r);
        }
    });
}

fn carry_on_one(c: &Chat, account: &str) -> Result<(), String> {
    if c.account != account {
        if !c.sleeping {
            alma(&["sleep", "--pane", &c.pane], Duration::from_secs(60))?;
        }
        alma(&["wake", "--pane", &c.pane], Duration::from_secs(90))
            .map_err(|e| format!("{e}（claude 已退出，会话还在，可以在 Alma 里打开它继续）"))?;
        let start = Instant::now();
        while load_book().get(&c.pane).is_none_or(|s| s.account != account) {
            if start.elapsed() > REOPEN {
                return Err(format!(
                    "已重新打开，但没能确认它换到了 {account}，所以没有发送“{MESSAGE}”。\
                     如果状态栏还是旧账号，说明这个终端是更新 ccs 之前打开的：退出 claude，执行 source ~/.zshrc，再恢复会话"
                ));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    alma(&["send", "--pane", &c.pane, MESSAGE], Duration::from_secs(90)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_alma_chat_lines() {
        let text = "\
hc:sp1  \"proj\"  ~/proj  3 chats (2 free)
    hc:t3      claude idle          claude lead — 修复 claude idle 问题  [sleeping]
    hc:t7      none   no agent (a shell, or its agent exited) Tab 2 — zsh
    hc:t36     codex  idle          Tab 5 — proj
    hc:t40     claude usage_limited Tab 6 — fix login  (~/proj/wt)  [usage limit: resets 3pm]  [group: G]
    hc:t41     claude working       Tab 7
✅ something else
";
        let got = parse_chats(text);
        let row = |p: &str, s: &str, z: bool, t: &str| (p.to_string(), s.to_string(), z, t.to_string());
        assert_eq!(
            got,
            [
                row("hc:t3", "idle", true, "claude lead — 修复 claude idle 问题"),
                row("hc:t40", "usage_limited", false, "Tab 6 — fix login"),
                row("hc:t41", "working", false, "Tab 7"),
            ]
        );
        assert!(parse_chats("No herdr workspaces.").is_empty());
    }

    #[test]
    fn finds_sessions_that_ended_at_a_limit() {
        // Fields as Claude Code 2.1.332 writes them.
        let limit = r#"{"type":"assistant","isSidechain":false,"isApiErrorMessage":true,"error":"rate_limit","apiErrorStatus":429,"quotaLimits":{"status":"rejected","resetsAt":1797938400},"message":{"content":[{"type":"text","text":"You've hit your 5-hour limit"}]}}"#;
        let user = r#"{"type":"user","message":{"content":"go on"}}"#;
        let reply = r#"{"type":"assistant","message":{"content":[]}}"#;
        let notes = r#"{"type":"system","subtype":"informational"}
{"type":"cost-state"}
{"type":"user","message":{"content":"<command-name>/usage</command-name>"}}
{"type":"user","isMeta":true,"message":{"content":"x"}}"#;
        let join = |l: &[&str]| l.join("\n");
        assert_eq!(limit_in(&join(&[user, limit])), Some(1_797_938_400));
        assert_eq!(limit_in(&join(&[user, limit, notes])), Some(1_797_938_400));
        assert_eq!(limit_in(&join(&["cut off\"}", limit])), Some(1_797_938_400));
        assert_eq!(limit_in(&join(&[limit, user])), None); // asked again since
        assert_eq!(limit_in(&join(&[limit, user, reply])), None);
        assert_eq!(limit_in(&limit.replace("\"rate_limit\"", "\"server_error\"")), None);
        assert_eq!(limit_in(""), None);
        let bare = r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit"}"#;
        assert_eq!(limit_in(bare), Some(0));
    }
}
