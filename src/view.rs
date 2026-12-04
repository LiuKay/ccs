//! One account row, shared by the picker and `ccs ls`:
//!
//! `❯ ● a@email.com    5h ━━──────  32% ↻ 2h13m  · week ━─────  12% ↻ 4d03h  · 到期 2027-12-03`

use crate::cache::{self, Entry, Window};
use crate::fmt::{self, Line, St, CYAN, DIM, GREEN, PLAIN, RED, YELLOW};
use crate::store::Account;

const BAR: usize = 6;
const NAME_MAX: usize = 32;

pub struct Ctx {
    pub now: i64,
    pub today: i64,
    pub name_width: usize,
    /// Spinner frame shown on rows being refreshed.
    pub spin: char,
    /// A refresher is running, so stale rows are being updated.
    pub refreshing: bool,
    /// Start time of a forced refresh (`r`): every row not checked since then is being updated.
    pub forced_since: Option<i64>,
}

pub fn name_width(accounts: &[Account]) -> usize {
    accounts
        .iter()
        .map(|a| fmt::str_width(&a.account))
        .max()
        .unwrap_or(0)
        .min(NAME_MAX)
}

/// `cursor`: Some(selected?) in the picker, None in `ls`.
pub fn row(a: &Account, e: Option<&Entry>, cx: &Ctx, cursor: Option<bool>, current: bool) -> Line {
    let mut l = Line::default();
    match cursor {
        Some(true) => {
            l.push("❯ ", CYAN.bold());
        }
        Some(false) => {
            l.push("  ", PLAIN);
        }
        None => {}
    }
    l.push(if current { "● " } else { "  " }, GREEN);
    let name_style = if cursor == Some(true) { PLAIN.bold() } else { PLAIN };
    l.push(fmt::fit(&a.account, cx.name_width), name_style);
    l.push("  ", PLAIN);

    let stale = cache::is_stale(e, cx.now);
    let pending_force = cx.forced_since.is_some_and(|t| e.map_or(true, |e| e.checked_at < t));
    let probing = cx.refreshing && (stale || pending_force);
    l.push(if probing { format!("{} ", cx.spin) } else { "  ".to_string() }, CYAN);

    match e {
        None => {
            l.push(if probing { "查询额度中…" } else { "暂无额度数据" }, DIM);
        }
        Some(e) if e.invalid => {
            l.push("✗ token 无效或已过期，需要重新 claude setup-token", RED);
        }
        Some(e) if e.ok_at.is_some() => {
            let mut q = Line::default();
            window(&mut q, "5h", e.five_hour.as_ref(), cx.now);
            q.push(" · ", DIM);
            window(&mut q, "week", e.seven_day.as_ref(), cx.now);
            if stale || e.error.is_some() {
                q = q.dimmed();
            }
            l.append(q);
            if let Some(until) = cache::blocked_until(e, cx.now) {
                l.push(format!(" 已用满，{} 后恢复", fmt::countdown(until - cx.now)), RED);
            }
            if e.error.is_some() && !probing {
                l.push(" ! 刷新失败", YELLOW);
            }
        }
        Some(e) => {
            let msg = e.error.as_deref().unwrap_or("未知错误");
            l.push(format!("? 查询失败：{msg}"), YELLOW);
        }
    }
    expiry(&mut l, a, cx.today);
    l
}

fn color(w: &Window) -> St {
    if w.status.as_deref() == Some("rejected") || w.utilization >= 0.8 {
        RED
    } else if w.utilization >= 0.5 {
        YELLOW
    } else {
        GREEN
    }
}

fn window(l: &mut Line, label: &str, w: Option<&Window>, now: i64) {
    l.push(format!("{label} "), DIM);
    match w {
        None => {
            l.push("─".repeat(BAR), DIM);
            l.push("    ?", DIM);
            l.push(format!(" ↻ {:<6}", "-"), DIM);
        }
        // Window already rolled over since we last looked: usage restarted from zero.
        Some(w) if w.resets_at <= now => {
            l.push("─".repeat(BAR), DIM);
            l.push("   0%", DIM);
            l.push(" ↻ ", DIM);
            l.push(fmt::pad("已重置", 6), DIM);
        }
        Some(w) => {
            let c = color(w);
            let filled = ((w.utilization.min(1.0) * BAR as f64).round() as usize).min(BAR);
            l.push("━".repeat(filled), c);
            l.push("─".repeat(BAR - filled), DIM);
            let pct = (w.utilization * 100.0).round().min(999.0) as i64;
            l.push(format!(" {pct:>3}%"), c);
            l.push(" ↻ ", DIM);
            l.push(format!("{:<6}", fmt::countdown(w.resets_at - now)), PLAIN);
        }
    }
}

fn expiry(l: &mut Line, a: &Account, today: i64) {
    let Some(exp) = a.expiry() else { return };
    let left = exp - today;
    l.push(" · ", DIM);
    if left < 0 {
        l.push(format!("已过期（{}）", fmt::fmt_date(exp)), RED);
    } else if left == 0 {
        l.push("今天到期", RED);
    } else if left <= 30 {
        l.push(format!("{left} 天后到期"), YELLOW);
    } else {
        l.push(format!("到期 {}", fmt::fmt_date(exp)), DIM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(created: Option<&str>) -> Account {
        Account {
            account: "a@email.com".into(),
            token: "sk-ant-oat01-aaaaaaaaaaaaaaaa".into(),
            created: created.map(String::from),
            expires: None,
            extra: Default::default(),
        }
    }

    fn cx(now: i64) -> Ctx {
        Ctx {
            now,
            today: fmt::parse_date("2026-12-03").unwrap(),
            name_width: 11,
            spin: '⠋',
            refreshing: false,
            forced_since: None,
        }
    }

    #[test]
    fn renders_quota_and_expiry() {
        let now = 1_000_000;
        let e = Entry {
            fp: cache::fingerprint("sk-ant-oat01-aaaaaaaaaaaaaaaa"),
            checked_at: now,
            ok_at: Some(now),
            five_hour: Some(Window { utilization: 0.32, resets_at: now + 2 * 3600 + 13 * 60, status: None }),
            seven_day: Some(Window { utilization: 0.0, resets_at: now + 4 * 86_400 + 3 * 3600, status: None }),
            ..Default::default()
        };
        let s = row(&acct(Some("2026-12-03")), Some(&e), &cx(now), Some(true), false).render(false, None);
        assert_eq!(
            s,
            "❯   a@email.com    5h ━━────  32% ↻ 2h13m  · week ──────   0% ↻ 4d03h  · 到期 2027-12-03"
        );
    }

    #[test]
    fn renders_states() {
        let now = 1_000_000;
        let none = row(&acct(None), None, &cx(now), None, true).render(false, None);
        assert_eq!(none, "● a@email.com    暂无额度数据");
        let bad = Entry { fp: "x".into(), checked_at: now, invalid: true, ..Default::default() };
        let s = row(&acct(Some("2025-12-01")), Some(&bad), &cx(now), None, false).render(false, None);
        assert!(s.contains("✗ token 无效"), "{s}");
        assert!(s.contains("已过期（2026-12-01）"), "{s}");
        let near = row(&acct(Some("2025-12-20")), None, &cx(now), None, false).render(false, None);
        assert!(near.contains("17 天后到期"), "{near}");
    }

    #[test]
    fn used_up_row_is_not_stale_and_says_when_it_recovers() {
        let now = 1_000_000;
        let old = now - 3600; // older than TTL, but the account is full, so not stale
        let e = Entry {
            fp: "x".into(),
            checked_at: old,
            ok_at: Some(old),
            five_hour: Some(Window { utilization: 1.0, resets_at: now + 2 * 3600 + 5 * 60, status: Some("rejected".into()) }),
            seven_day: Some(Window { utilization: 0.4, resets_at: now + 3 * 86_400, status: None }),
            status: Some("rejected".into()),
            ..Default::default()
        };
        let mut c = cx(now);
        c.refreshing = true; // an automatic refresh skips it, so no spinner
        let s = row(&acct(None), Some(&e), &c, None, false).render(false, None);
        assert!(s.contains("5h ━━━━━━ 100% ↻ 2h05m"), "{s}");
        assert!(s.contains("已用满，2h05m 后恢复"), "{s}");
        assert!(!s.contains('⠋'), "{s}");

        // A forced refresh (r) probes it: spinner until the row is checked again.
        c.forced_since = Some(now - 5);
        let s = row(&acct(None), Some(&e), &c, None, false).render(false, None);
        assert!(s.contains('⠋'), "{s}");
        let done = Entry { checked_at: now - 1, ..e };
        let s = row(&acct(None), Some(&done), &c, None, false).render(false, None);
        assert!(!s.contains('⠋'), "{s}");
    }
}
