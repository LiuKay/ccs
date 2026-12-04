//! Dates, durations and styled terminal text with display-width-aware truncation.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const DAY: i64 = 86_400;

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Seconds east of UTC for the local timezone at time `t` (0 if unknown).
fn local_offset(t: i64) -> i64 {
    let tt = t as libc::time_t;
    // SAFETY: localtime_r only writes into the `tm` we own.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&tt, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff as i64
        }
    }
}

/// Today's local calendar date, as days since 1970-01-01.
pub fn today() -> i64 {
    let t = now_secs();
    (t + local_offset(t)).div_euclid(DAY)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// Strict `YYYY-MM-DD` → days since epoch. Rejects impossible dates like 2027-02-30.
pub fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if !s.is_ascii() || b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = &s[r];
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m as u32, d as u32);
    (civil_from_days(days) == (y, m as u32, d as u32)).then_some(days)
}

pub fn fmt_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Compact countdown: `<1m`, `45m`, `4h51m`, `2d23h`.
pub fn countdown(secs: i64) -> String {
    if secs < 60 {
        return "<1m".into();
    }
    let m = secs / 60;
    if m < 60 {
        return format!("{m}m");
    }
    let h = m / 60;
    if h < 24 {
        return format!("{h}h{:02}m", m % 60);
    }
    format!("{}d{:02}h", h / 24, h % 24)
}

pub fn str_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Pad with spaces on the right to `width` display columns.
pub fn pad(s: &str, width: usize) -> String {
    let w = str_width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

/// Truncate (with `…`) and pad to exactly `width` display columns.
pub fn fit(s: &str, width: usize) -> String {
    if str_width(s) <= width {
        return pad(s, width);
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    pad(&out, width)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct St {
    pub fg: u8,
    pub bold: bool,
    pub dim: bool,
}

pub const PLAIN: St = St { fg: 0, bold: false, dim: false };
pub const DIM: St = St { fg: 0, bold: false, dim: true };
pub const RED: St = St { fg: 31, bold: false, dim: false };
pub const GREEN: St = St { fg: 32, bold: false, dim: false };
pub const YELLOW: St = St { fg: 33, bold: false, dim: false };
pub const CYAN: St = St { fg: 36, bold: false, dim: false };

impl St {
    pub fn bold(self) -> St {
        St { bold: true, ..self }
    }
}

/// A line of styled segments.
#[derive(Default, Clone, Debug)]
pub struct Line {
    segs: Vec<(String, St)>,
}

impl Line {
    pub fn push(&mut self, text: impl Into<String>, st: St) -> &mut Self {
        self.segs.push((text.into(), st));
        self
    }

    pub fn append(&mut self, other: Line) -> &mut Self {
        self.segs.extend(other.segs);
        self
    }

    /// Same text, every segment dimmed (used for stale data).
    pub fn dimmed(mut self) -> Line {
        for (_, st) in &mut self.segs {
            st.dim = true;
            st.bold = false;
        }
        self
    }

    pub fn width(&self) -> usize {
        self.segs.iter().map(|(t, _)| str_width(t)).sum()
    }

    /// Render with optional ANSI colors, cut to at most `max` display columns (ending in `…`).
    pub fn render(&self, color: bool, max: Option<usize>) -> String {
        let limit = match max {
            Some(m) if self.width() > m => Some(m.saturating_sub(1)),
            _ => None,
        };
        let mut out = String::new();
        let mut used = 0;
        for (text, st) in &self.segs {
            let mut chunk = String::new();
            let mut cut = false;
            for c in text.chars() {
                let w = c.width().unwrap_or(0);
                if let Some(l) = limit {
                    if used + w > l {
                        cut = true;
                        break;
                    }
                }
                used += w;
                chunk.push(c);
            }
            push_styled(&mut out, &chunk, *st, color);
            if cut {
                break;
            }
        }
        if limit.is_some() {
            out.push('…');
        }
        out
    }
}

fn push_styled(out: &mut String, text: &str, st: St, color: bool) {
    if text.is_empty() {
        return;
    }
    if !color || st == PLAIN {
        out.push_str(text);
        return;
    }
    let mut params: Vec<String> = Vec::new();
    if st.bold {
        params.push("1".into());
    }
    if st.dim {
        params.push("2".into());
    }
    if st.fg != 0 {
        params.push(st.fg.to_string());
    }
    out.push_str("\x1b[");
    out.push_str(&params.join(";"));
    out.push('m');
    out.push_str(text);
    out.push_str("\x1b[0m");
}

/// Colors are on unless NO_COLOR is set (https://no-color.org).
pub fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").map_or(true, |v| v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        for z in -800_000..800_000 {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("2026-12-03").map(fmt_date).as_deref(), Some("2026-12-03"));
        assert_eq!(parse_date("2028-02-29").map(fmt_date).as_deref(), Some("2028-02-29"));
        assert!(parse_date("2027-02-29").is_none());
        assert!(parse_date("2027-13-01").is_none());
        assert!(parse_date("2027-1-01").is_none());
        assert!(parse_date("２027-01-01").is_none());
        assert!(parse_date("").is_none());
        assert_eq!(parse_date("2026-12-03").unwrap() + 365, parse_date("2027-12-03").unwrap());
    }

    #[test]
    fn countdowns() {
        assert_eq!(countdown(-5), "<1m");
        assert_eq!(countdown(59), "<1m");
        assert_eq!(countdown(45 * 60), "45m");
        assert_eq!(countdown(4 * 3600 + 51 * 60 + 30), "4h51m");
        assert_eq!(countdown(2 * DAY + 23 * 3600 + 59), "2d23h");
    }

    #[test]
    fn truncation_respects_width() {
        let mut l = Line::default();
        l.push("账号", PLAIN).push(" abcdef", RED);
        assert_eq!(l.width(), 11);
        assert_eq!(l.render(false, None), "账号 abcdef");
        assert_eq!(l.render(false, Some(11)), "账号 abcdef");
        let cut = l.render(false, Some(6));
        assert_eq!(cut, "账号 …");
        assert!(str_width(&cut) <= 6);
        assert_eq!(l.render(true, Some(3)), "账…");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(fit("账号名字", 5), "账号…");
    }
}
