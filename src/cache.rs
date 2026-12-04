//! Quota cache (`~/.cache/ccs/usage.json`, contains no tokens) and the
//! single-refresher lock.

use crate::probe::Outcome;
use crate::store::{self, Account};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::time::SystemTime;

/// Data younger than this is shown as fresh and not re-probed automatically.
pub const TTL: i64 = 300;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Window {
    /// Fraction of the window used (0..1, may exceed 1 past the cap).
    pub utilization: f64,
    /// Unix seconds.
    pub resets_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Entry {
    /// Fingerprint of the token this entry belongs to (re-adding a token invalidates it).
    pub fp: String,
    /// When the last probe attempt finished.
    pub checked_at: i64,
    /// When the data below was last successfully fetched.
    #[serde(default)]
    pub ok_at: Option<i64>,
    #[serde(default)]
    pub five_hour: Option<Window>,
    #[serde(default)]
    pub seven_day: Option<Window>,
    /// Overall status: allowed / allowed_warning / rejected.
    #[serde(default)]
    pub status: Option<String>,
    /// When the binding limit resets (meaningful when `status` is rejected).
    #[serde(default)]
    pub resets_at: Option<i64>,
    /// Last attempt was rejected as unauthenticated (token invalid, expired or revoked).
    #[serde(default)]
    pub invalid: bool,
    /// Last attempt failed for another reason; the data above is from `ok_at`.
    #[serde(default)]
    pub error: Option<String>,
}

impl Entry {
    pub fn apply(&mut self, outcome: &Outcome, now: i64) {
        match outcome {
            Outcome::Ok(d) => {
                self.five_hour = d.five_hour.clone();
                self.seven_day = d.seven_day.clone();
                self.status = d.status.clone();
                self.resets_at = d.resets_at;
                self.ok_at = Some(now);
                self.invalid = false;
                self.error = None;
            }
            Outcome::Auth(msg) => {
                self.five_hour = None;
                self.seven_day = None;
                self.status = None;
                self.resets_at = None;
                self.ok_at = None;
                self.invalid = true;
                self.error = Some(msg.clone());
            }
            Outcome::Fail(msg) => {
                self.error = Some(msg.clone());
            }
        }
        self.checked_at = now;
    }
}

pub type Cache = BTreeMap<String, Entry>;

pub fn dir() -> Result<PathBuf, String> {
    let base = match store::env_nonempty("XDG_CACHE_HOME") {
        Some(x) => PathBuf::from(x),
        None => store::home()?.join(".cache"),
    };
    Ok(base.join("ccs"))
}

fn ensure_dir() -> Option<PathBuf> {
    let d = dir().ok()?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&d).ok()?;
    Some(d)
}

fn file() -> Option<PathBuf> {
    dir().ok().map(|d| d.join("usage.json"))
}

/// Unreadable or corrupt cache is treated as empty: it is only a cache.
pub fn load() -> Cache {
    file()
        .and_then(|f| fs::read_to_string(f).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Read-modify-write with an atomic replace.
pub fn update(f: impl FnOnce(&mut Cache)) -> Result<(), String> {
    let path = file().ok_or("无法确定缓存目录")?;
    let mut cache = load();
    f(&mut cache);
    let text = serde_json::to_string_pretty(&cache).map_err(|e| e.to_string())?;
    store::write_atomic(&path, text.as_bytes(), 0o600).map_err(|e| format!("写入缓存失败: {e}"))
}

/// Changes whenever the cache file is replaced; the picker polls it.
pub fn signature() -> Option<(SystemTime, u64)> {
    let m = fs::metadata(file()?).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// FNV-1a 64 of the token: identifies which token an entry belongs to without storing it.
pub fn fingerprint(token: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in token.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub fn lookup<'a>(cache: &'a Cache, a: &Account) -> Option<&'a Entry> {
    let fp = fingerprint(&a.token);
    cache.get(&a.account).filter(|e| e.fp == fp)
}

/// Reset times further out than this are treated as bad data (the weekly window is 7 days).
const MAX_BLOCK: i64 = 8 * 86_400;

/// If the cached data says the account is used up, the time (unix seconds) until which it
/// stays used up: the latest reset among the full windows (and the overall limit, if the
/// account was refused). Usage cannot drop before a reset, so there is nothing to re-check
/// until then.
pub fn blocked_until(e: &Entry, now: i64) -> Option<i64> {
    if e.invalid || e.ok_at.is_none() {
        return None;
    }
    let mut until: Option<i64> = None;
    let mut consider = |t: i64| {
        if t > now && t <= now + MAX_BLOCK {
            until = Some(until.map_or(t, |u| u.max(t)));
        }
    };
    for w in [&e.five_hour, &e.seven_day].into_iter().flatten() {
        if w.utilization >= 1.0 || w.status.as_deref() == Some("rejected") {
            consider(w.resets_at);
        }
    }
    if e.status.as_deref() == Some("rejected") {
        if let Some(t) = e.resets_at {
            consider(t);
        }
    }
    until
}

/// Whether the displayed data may be out of date. Used-up accounts are not stale until they reset.
pub fn is_stale(e: Option<&Entry>, now: i64) -> bool {
    match e {
        None => true,
        Some(e) if blocked_until(e, now).is_some() => false,
        Some(e) => now - e.checked_at >= TTL || e.checked_at > now + 60,
    }
}

/// Whether a refresh should probe this account. A forced refresh (`r` in the picker, `ls -r`,
/// `refresh --force`) probes everything; automatic ones skip used-up accounts until they reset.
pub fn needs_probe(e: Option<&Entry>, now: i64, force: bool) -> bool {
    force || is_stale(e, now)
}

pub fn record(cache: &mut Cache, a: &Account, outcome: &Outcome, now: i64) {
    let fp = fingerprint(&a.token);
    let e = cache.entry(a.account.clone()).or_default();
    if e.fp != fp {
        *e = Entry { fp, ..Default::default() };
    }
    e.apply(outcome, now);
}

fn last_file() -> Option<PathBuf> {
    dir().ok().map(|d| d.join("last"))
}

/// Remember the most recently selected account (name only) so new shells can start on it.
pub fn save_last(name: &str) {
    if let Some(f) = last_file() {
        let _ = store::write_atomic(&f, format!("{name}\n").as_bytes(), 0o600);
    }
}

pub fn load_last() -> Option<String> {
    let text = fs::read_to_string(last_file()?).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Forget the remembered account if it is `name` (used when that account is removed).
pub fn clear_last_if(name: &str) {
    if load_last().as_deref() == Some(name) {
        if let Some(f) = last_file() {
            let _ = fs::remove_file(f);
        }
    }
}

/// Fixed, empty working directory for probes: no project CLAUDE.md or settings get picked up.
pub fn probe_cwd() -> PathBuf {
    if let Some(d) = ensure_dir() {
        let p = d.join("probe");
        if fs::DirBuilder::new().recursive(true).mode(0o700).create(&p).is_ok() {
            return p;
        }
    }
    std::env::temp_dir()
}

/// Held by whoever is probing; at most one refresher runs at a time.
/// The holder's pid is written into the file so others can tell it is running.
pub struct RefreshLock {
    file: File,
}

impl Drop for RefreshLock {
    fn drop(&mut self) {
        // Clear the pid before the flock is released by close().
        let _ = self.file.set_len(0);
    }
}

pub fn try_lock() -> Option<RefreshLock> {
    let d = ensure_dir()?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(d.join("refresh.lock"))
        .ok()?;
    // SAFETY: flock on a file descriptor we own.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return None;
    }
    let _ = file.set_len(0);
    let _ = write!(file, "{}", std::process::id());
    let _ = file.flush();
    Some(RefreshLock { file })
}

pub fn refresher_running() -> bool {
    let Ok(d) = dir() else { return false };
    let Ok(text) = fs::read_to_string(d.join("refresh.lock")) else { return false };
    let Ok(pid) = text.trim().parse::<libc::pid_t>() else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs only an existence/permission check.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Data;

    fn acct(token: &str) -> Account {
        Account {
            account: "a".into(),
            token: token.into(),
            created: None,
            expires: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn record_and_lookup() {
        let mut c = Cache::new();
        let a = acct("sk-ant-oat01-aaaaaaaaaaaaaaaa");
        let w = Window { utilization: 0.3, resets_at: 1000, status: None };
        let ok = Outcome::Ok(Data {
            five_hour: Some(w.clone()),
            seven_day: None,
            status: Some("allowed".into()),
            resets_at: None,
        });
        record(&mut c, &a, &ok, 100);
        let e = lookup(&c, &a).unwrap();
        assert_eq!(e.five_hour, Some(w.clone()));
        assert_eq!(e.ok_at, Some(100));

        // A failure keeps the old data but records the error.
        record(&mut c, &a, &Outcome::Fail("offline".into()), 200);
        let e = lookup(&c, &a).unwrap();
        assert_eq!(e.five_hour, Some(w));
        assert_eq!(e.error.as_deref(), Some("offline"));
        assert_eq!(e.checked_at, 200);

        // Auth failure clears data.
        record(&mut c, &a, &Outcome::Auth("401".into()), 300);
        let e = lookup(&c, &a).unwrap();
        assert!(e.invalid && e.five_hour.is_none());

        // A different token under the same name does not see the old entry.
        let b = acct("sk-ant-oat01-bbbbbbbbbbbbbbbb");
        assert!(lookup(&c, &b).is_none());
        record(&mut c, &b, &ok, 400);
        assert!(!lookup(&c, &b).unwrap().invalid);
    }

    #[test]
    fn staleness() {
        let e = Entry { checked_at: 1000, ..Default::default() };
        assert!(is_stale(None, 1000));
        assert!(!is_stale(Some(&e), 1000 + TTL - 1));
        assert!(is_stale(Some(&e), 1000 + TTL));
        assert!(is_stale(Some(&e), 900)); // clock went backwards a lot
    }

    fn win(utilization: f64, resets_at: i64, status: Option<&str>) -> Option<Window> {
        Some(Window { utilization, resets_at, status: status.map(String::from) })
    }

    #[test]
    fn used_up_accounts_are_skipped_until_reset() {
        let now = 1_000_000;
        let checked = now - 3600; // well past TTL
        let base = Entry { fp: "x".into(), checked_at: checked, ok_at: Some(checked), ..Default::default() };

        // Not full: normal staleness applies.
        let e = Entry { five_hour: win(0.7, now + 100, None), ..base.clone() };
        assert_eq!(blocked_until(&e, now), None);
        assert!(is_stale(Some(&e), now));
        assert!(needs_probe(Some(&e), now, false));

        // 5h window full: automatic refreshes skip it until it resets; a forced one still probes.
        let e = Entry { five_hour: win(1.0, now + 7200, None), seven_day: win(0.4, now + 86_400, None), ..base.clone() };
        assert_eq!(blocked_until(&e, now), Some(now + 7200));
        assert!(!is_stale(Some(&e), now));
        assert!(!needs_probe(Some(&e), now, false));
        assert!(needs_probe(Some(&e), now, true));
        // ...and probed again once the reset has passed.
        assert_eq!(blocked_until(&e, now + 7200), None);
        assert!(needs_probe(Some(&e), now + 7200, false));

        // Both full: wait for the later reset.
        let e = Entry {
            five_hour: win(1.02, now + 7200, Some("rejected")),
            seven_day: win(1.0, now + 3 * 86_400, None),
            ..base.clone()
        };
        assert_eq!(blocked_until(&e, now), Some(now + 3 * 86_400));
        assert!(!needs_probe(Some(&e), now + 7200, false));

        // Refused overall, windows unknown: use the top-level reset.
        let e = Entry { status: Some("rejected".into()), resets_at: Some(now + 600), ..base.clone() };
        assert_eq!(blocked_until(&e, now), Some(now + 600));

        // Refused but no reset time known: fall back to normal staleness.
        let e = Entry { status: Some("rejected".into()), ..base.clone() };
        assert_eq!(blocked_until(&e, now), None);
        assert!(needs_probe(Some(&e), now, false));

        // Implausible reset time is ignored.
        let e = Entry { five_hour: win(1.0, now + 30 * 86_400, None), ..base.clone() };
        assert_eq!(blocked_until(&e, now), None);

        // No usable data (invalid token or never succeeded): never "full".
        let e = Entry { invalid: true, five_hour: win(1.0, now + 7200, None), ..base.clone() };
        assert_eq!(blocked_until(&e, now), None);
        let e = Entry { ok_at: None, five_hour: win(1.0, now + 7200, None), ..base };
        assert_eq!(blocked_until(&e, now), None);
    }
}
