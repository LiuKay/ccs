//! The accounts file (`~/.config/ccs/accounts.json`): load, validate, save atomically.

use crate::fmt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// `claude setup-token` issues tokens valid for one year.
pub const TOKEN_LIFETIME_DAYS: i64 = 365;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Account {
    pub account: String,
    pub token: String,
    /// Date the token was added (YYYY-MM-DD); expiry defaults to this + 365 days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// Explicit expiry date (YYYY-MM-DD); overrides `created`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// Any other fields the user keeps in the file are preserved as-is.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Account {
    /// Expiry as days since epoch, if known.
    pub fn expiry(&self) -> Option<i64> {
        if let Some(e) = &self.expires {
            return fmt::parse_date(e);
        }
        self.created
            .as_deref()
            .and_then(fmt::parse_date)
            .map(|d| d + TOKEN_LIFETIME_DAYS)
    }
}

pub fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub fn home() -> Result<PathBuf, String> {
    env_nonempty("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "无法确定 HOME 目录".to_string())
}

/// `$CCS_CONFIG`, else `$XDG_CONFIG_HOME/ccs/accounts.json`, else `~/.config/ccs/accounts.json`.
pub fn path() -> Result<PathBuf, String> {
    if let Some(p) = env_nonempty("CCS_CONFIG") {
        return Ok(PathBuf::from(p));
    }
    let base = match env_nonempty("XDG_CONFIG_HOME") {
        Some(x) => PathBuf::from(x),
        None => home()?.join(".config"),
    };
    Ok(base.join("ccs").join("accounts.json"))
}

/// Missing file → empty list. Any syntax or validation error is returned, never "fixed":
/// the file is only ever written by an explicit `add`/`rm` after a successful load.
pub fn load(path: &Path) -> Result<Vec<Account>, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    warn_if_readable_by_others(path);
    let accounts = parse(&text).map_err(|e| format!("{} 格式错误: {e}", path.display()))?;
    validate_all(&accounts).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(accounts)
}

/// Accepts a JSON array of accounts, or a single account object.
fn parse(text: &str) -> Result<Vec<Account>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("JSON 语法错误: {e}"))?;
    let items = match v {
        Value::Array(a) => a,
        obj @ Value::Object(_) => vec![obj],
        _ => return Err("顶层应该是一个数组 [ {...}, {...} ]".into()),
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, it)| {
            serde_json::from_value::<Account>(it)
                .map_err(|e| format!("第 {} 个账号: {e}（需要 account 和 token 两个字段）", i + 1))
        })
        .collect()
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("账号名不能为空".into());
    }
    if name != name.trim() {
        return Err("账号名首尾不能有空格".into());
    }
    if name.chars().any(char::is_control) {
        return Err("账号名不能包含制表符、换行等控制字符".into());
    }
    if name.starts_with('-') {
        return Err("账号名不能以 - 开头".into());
    }
    if name.chars().count() > 64 {
        return Err("账号名太长（最多 64 个字符）".into());
    }
    Ok(())
}

/// Tokens from `claude setup-token` look like `sk-ant-oat01-<base64url>`.
/// Restricting to this charset also guarantees the shell function can never be fed
/// anything but a plain word.
pub fn validate_token(t: &str) -> Result<(), String> {
    let ok = t.starts_with("sk-ant-")
        && t.len() >= 20
        && t.len() <= 1024
        && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err("token 格式不对：应以 sk-ant- 开头，只包含字母、数字、- 和 _（即 claude setup-token 最后输出的那一整串）".into())
    }
}

fn validate_all(accounts: &[Account]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (i, a) in accounts.iter().enumerate() {
        let ctx = |e: String| format!("第 {} 个账号（{}）: {e}", i + 1, a.account);
        validate_name(&a.account).map_err(&ctx)?;
        validate_token(&a.token).map_err(&ctx)?;
        for (key, val) in [("created", &a.created), ("expires", &a.expires)] {
            if let Some(d) = val {
                if fmt::parse_date(d).is_none() {
                    return Err(ctx(format!("{key} 应为 YYYY-MM-DD 格式，实际是 {d:?}")));
                }
            }
        }
        if !seen.insert(a.account.as_str()) {
            return Err(ctx("账号名重复".into()));
        }
    }
    Ok(())
}

fn warn_if_readable_by_others(path: &Path) {
    if let Ok(m) = fs::metadata(path) {
        let mode = m.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            eprintln!(
                "ccs: 警告: {} 的权限是 {:o}，其他用户也能读取 token。建议执行: chmod 600 {}",
                path.display(),
                mode,
                path.display()
            );
        }
    }
}

pub fn save(path: &Path, accounts: &[Account]) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(accounts).map_err(|e| e.to_string())?;
    text.push('\n');
    write_atomic(path, text.as_bytes(), 0o600).map_err(|e| format!("写入 {} 失败: {e}", path.display()))
}

/// Write to a temp file in the same directory, fsync, then rename over the target.
/// A crash at any point leaves either the old file or the new one, never a partial file.
/// Symlinks are followed so the link itself is preserved.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ccs".into());
    let tmp = dir.join(format!(".{name}.tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Copy of a user's own file, made beside it before it is changed. Never replaces an earlier one.
pub fn back_up(path: &Path, data: &[u8], mode: u32) -> io::Result<PathBuf> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".bak-ccs-{}-{}", fmt::fmt_date(fmt::today()), fmt::now_secs()));
    let path = PathBuf::from(name);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(path)
}

/// A path as one word of shell code.
pub fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./+-@".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "sk-ant-oat01-AbC_dEf-1234567890abcdef";

    #[test]
    fn token_validation() {
        assert!(validate_token(T).is_ok());
        assert!(validate_token("sk-ant-oat01-abc def1234567890").is_err());
        assert!(validate_token("sk-ant-oat01-abc\tdef1234567890").is_err());
        assert!(validate_token("sk-ant-oat01-abc'$(x)1234567890").is_err());
        assert!(validate_token("xx-ant-oat01-abcdef1234567890").is_err());
        assert!(validate_token("sk-ant-").is_err());
    }

    #[test]
    fn shell_words() {
        assert_eq!(shell_word("/Users/a-b/.local/ccs"), "/Users/a-b/.local/ccs");
        assert_eq!(shell_word("/a b/ccs"), "'/a b/ccs'");
        assert_eq!(shell_word("a'$(x)"), "'a'\\''$(x)'");
        assert_eq!(shell_word(""), "''");
    }

    #[test]
    fn name_validation() {
        assert!(validate_name("a@email.com").is_ok());
        assert!(validate_name("工作号").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name(" a").is_err());
        assert!(validate_name("a\tb").is_err());
        assert!(validate_name("-a").is_err());
    }

    #[test]
    fn parse_array_object_and_extras() {
        let text = format!(r#"[{{"account":"a@x.com","token":"{T}","note":"max","created":"2026-12-03"}}]"#);
        let v = parse(&text).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].extra.get("note").and_then(Value::as_str), Some("max"));
        assert_eq!(v[0].expiry(), fmt::parse_date("2027-12-03"));
        let out = serde_json::to_string(&v).unwrap();
        assert!(out.contains(r#""note":"max""#));

        let single = format!(r#"{{"account":"a@x.com","token":"{T}"}}"#);
        assert_eq!(parse(&single).unwrap().len(), 1);
        assert!(parse("").unwrap().is_empty());
        assert!(parse("[1]").is_err());
        assert!(parse("[{\"account\":\"a\"}]").is_err());
        assert!(parse("[{").is_err());
    }

    #[test]
    fn validate_rejects_bad_entries() {
        let a = |name: &str, created: Option<&str>| Account {
            account: name.into(),
            token: T.into(),
            created: created.map(String::from),
            expires: None,
            extra: Default::default(),
        };
        assert!(validate_all(&[a("x", Some("2026-12-03")), a("y", None)]).is_ok());
        assert!(validate_all(&[a("x", None), a("x", None)]).is_err());
        assert!(validate_all(&[a("x", Some("2026/12/03"))]).is_err());
    }

    #[test]
    fn explicit_expiry_wins() {
        let acct = Account {
            account: "x".into(),
            token: T.into(),
            created: Some("2026-01-01".into()),
            expires: Some("2026-06-01".into()),
            extra: Default::default(),
        };
        assert_eq!(acct.expiry(), fmt::parse_date("2026-06-01"));
    }
}
