//! `ccs statusline`: record the quota Claude Code already knows, so ccs need not ask for it.
//!
//! Claude Code hands its statusLine command a JSON object on stdin whose `rate_limits` holds the
//! 5-hour and weekly windows from its own last reply. The user's statusLine command pipes that
//! JSON here. It makes no request, prints nothing and always succeeds: it must never disturb the
//! status line.
//!
//! `ccs statusline --install` adds that pipe to the user's statusLine command. Only the user runs
//! it, and only a command of a known shape is changed.

use crate::cache::{self, Window};
use crate::chats;
use crate::store::{self, Account};
use crate::fmt;
use serde_json::Value;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const MAX_INPUT: u64 = 4 * 1024 * 1024;

pub fn run() {
    let mut text = String::new();
    if std::io::stdin().lock().take(MAX_INPUT).read_to_string(&mut text).is_err() {
        return;
    }
    let (session, transcript, five_hour, seven_day) = parse(&text);
    let pane = chats::own_pane();
    if five_hour.is_none() && seven_day.is_none() && pane.is_none() {
        return;
    }
    let Ok(accounts) = store::path().and_then(|p| store::load(&p)) else { return };
    let token = store::env_nonempty("CLAUDE_CODE_OAUTH_TOKEN");
    let name = store::env_nonempty("CCS_ACCOUNT");
    let account = session_account(&accounts, token.as_deref(), name.as_deref());
    if let Some(p) = pane {
        chats::note(&p, &session, &transcript, account.map(|a| a.account.as_str()), fmt::now_secs());
    }
    if let Some(a) = account {
        cache::record_live(a, &session, five_hour, seven_day, fmt::now_secs());
    }
}

/// The account this session runs on. The token decides when it is visible: `CCS_ACCOUNT` may be
/// left over from before the token was changed by hand. A token ccs doesn't know is nobody's.
fn session_account<'a>(accounts: &'a [Account], token: Option<&str>, name: Option<&str>) -> Option<&'a Account> {
    match token {
        Some(t) => accounts.iter().find(|a| a.token == t),
        None => accounts.iter().find(|a| Some(a.account.as_str()) == name),
    }
}

/// The session id, its transcript file and its two windows.
fn parse(text: &str) -> (String, String, Option<Window>, Option<Window>) {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    let limits = &v["rate_limits"];
    let word = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    (word("session_id"), word("transcript_path"), window(&limits["five_hour"]), window(&limits["seven_day"]))
}

/// `used_percentage` is 0–100, `resets_at` unix seconds.
fn window(v: &Value) -> Option<Window> {
    let used = v["used_percentage"].as_f64()?;
    let resets = v["resets_at"].as_f64()?;
    (used.is_finite() && used >= 0.0 && resets.is_finite() && resets > 0.0).then(|| Window {
        utilization: used / 100.0,
        resets_at: resets.round() as i64,
        status: None,
    })
}

// ---------------------------------------------------------------------------------------------
// --install

/// Pipes the JSON the command has read into `var` to ccs (called as `cmd`), in the background and
/// silently.
fn snippet(var: &str, cmd: &str) -> String {
    format!("printf '%s' \"${var}\" | {cmd} statusline >/dev/null 2>&1 &")
}

#[derive(Debug, PartialEq)]
enum Plan {
    /// The command calls ccs already.
    Present,
    /// The whole settings file with the command changed and nothing else.
    Edit { text: String, command: String },
    /// Left to the user, for this reason.
    Manual(&'static str),
}

/// 0 when the command records quota now, 1 when that is left to the user.
pub fn install(settings: &Path, cmd: &str) -> Result<i32, String> {
    let shown = settings.display();
    let text = match fs::read_to_string(settings) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => "{}".into(),
        Err(e) => return Err(format!("读取 {shown} 失败: {e}")),
    };
    match plan(&text, cmd).map_err(|e| format!("{shown} {e}，没有修改"))? {
        Plan::Present => {
            eprintln!("✓ statusLine 命令里已经有 ccs statusline，不需要修改（{shown}）");
            Ok(0)
        }
        Plan::Manual(why) => {
            eprintln!("{why}，没有修改 {shown}\n\n{}", manual_steps(cmd));
            Ok(1)
        }
        Plan::Edit { text: new, command } => {
            let mode = fs::metadata(settings).map_err(|e| format!("读取 {shown} 失败: {e}"))?.permissions().mode() & 0o777;
            let backup = store::back_up(settings, text.as_bytes(), mode).map_err(|e| format!("备份 {shown} 失败，没有修改: {e}"))?;
            store::write_atomic(settings, new.as_bytes(), mode).map_err(|e| format!("写入 {shown} 失败: {e}"))?;
            eprintln!("✓ 已修改 {shown} 的 statusLine 命令，状态栏的显示不变\n  备份: {}\n  现在的命令:\n\n{command}", backup.display());
            Ok(0)
        }
    }
}

fn plan(text: &str, cmd: &str) -> Result<Plan, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("不是有效的 JSON（{e}）"))?;
    let status = &v["statusLine"];
    if status.is_null() {
        return Ok(Plan::Manual("还没有设置 statusLine"));
    }
    let Some(command) = status["command"].as_str() else {
        return Ok(Plan::Manual("statusLine 里没有 command"));
    };
    if command.contains("ccs statusline") || command.contains("ccs' statusline") {
        return Ok(Plan::Present);
    }
    let Some(new_command) = insert(command, cmd) else {
        return Ok(Plan::Manual("statusLine 命令不是以 input=$(cat); 开头的写法，无法确定该加在哪里"));
    };
    // Replace the string where it stands, so the rest of the file keeps its formatting, then
    // make sure that changed this one value and nothing else.
    let quoted = |s: &str| Value::from(s).to_string();
    let old = quoted(command);
    let mut expected = v.clone();
    expected["statusLine"]["command"] = Value::from(new_command.as_str());
    let new_text = text.replacen(&old, &quoted(&new_command), 1);
    if text.matches(&old).count() != 1 || serde_json::from_str::<Value>(&new_text).ok() != Some(expected) {
        return Ok(Plan::Manual("无法只修改 statusLine 命令而不影响其他内容"));
    }
    Ok(Plan::Edit { text: new_text, command: new_command })
}

/// The command with the snippet right after a leading `NAME=$(cat)` (or `NAME="$(cat)"`) that
/// stands as a statement of its own. None for any other shape.
fn insert(command: &str, cmd: &str) -> Option<String> {
    let start = command.len() - command.trim_start().len();
    let (var, rest) = command[start..].split_once('=')?;
    let name_ok = var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && var.bytes().next().is_some_and(|b| !b.is_ascii_digit());
    if !name_ok {
        return None;
    }
    let rest = ["$(cat)", "\"$(cat)\""].iter().find_map(|read| rest.strip_prefix(read))?;
    let body = rest.trim_start_matches([' ', '\t']);
    let end = body.chars().next()?;
    let after = &body[1..].strip_prefix(' ').unwrap_or(&body[1..]);
    // `;;`, `;&` and the like are not a plain end of statement.
    if !matches!(end, ';' | '\n') || after.starts_with([';', '&', '|']) {
        return None;
    }
    let head = &command[..command.len() - body.len()];
    let gap = if end == '\n' { "\n" } else { " " };
    let first = if end == '\n' { "\n" } else { "; " };
    let tail = if after.is_empty() { String::new() } else { format!("{gap}{after}") };
    Some(format!("{head}{first}{}{tail}", snippet(var, cmd)))
}

fn manual_steps(cmd: &str) -> String {
    format!(
        "手动添加的方法:\n\
         \n\
         · statusLine 是一条命令: 先把 stdin 存进变量，再转给 ccs，后面用 \"$input\" 代替 stdin:\n\
         \n    input=$(cat); {0} 原来的命令\n\
         \n\
         · statusLine 是一个 shell 脚本: 在脚本里读取 stdin 之后加一行（变量名换成脚本里用的；已经加过就不用再加）:\n\
         \n    {0}\n\
         \n\
         · 还没有设置 statusLine: 在 settings.json 里加上（不会显示任何内容）:\n\
         \n    \"statusLine\": {{ \"type\": \"command\", \"command\": \"{cmd} statusline\" }}",
        snippet("input", cmd)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNIPPET: &str = r#"printf '%s' "$input" | ccs statusline >/dev/null 2>&1 &"#;

    #[test]
    fn inserts_after_reading_stdin() {
        let ok = |from: &str, to: String| assert_eq!(insert(from, "ccs"), Some(to), "{from}");
        ok("input=$(cat); echo hi", format!("input=$(cat); {SNIPPET} echo hi"));
        ok("input=$(cat);echo hi", format!("input=$(cat); {SNIPPET} echo hi"));
        ok("input=\"$(cat)\" ; echo hi", format!("input=\"$(cat)\" ; {SNIPPET} echo hi"));
        ok("input=$(cat)\necho hi\n", format!("input=$(cat)\n{SNIPPET}\necho hi\n"));
        ok("input=$(cat);", format!("input=$(cat); {SNIPPET}"));
        ok("J_1=$(cat); echo", format!("J_1=$(cat); {} echo", SNIPPET.replace("input", "J_1")));
    }

    #[test]
    fn unknown_shapes_are_left_alone() {
        for c in [
            "",
            "~/.claude/statusline.sh",
            "jq -r .model.id",
            "input=$(cat)",
            "input=$(cat) && echo hi",
            "input=$(cat | jq .); echo",
            "input=$(cat) jq -n 1",
            "input=$(cat);; echo",
            "echo hi; input=$(cat); echo",
            "bash -c 'input=$(cat); echo'",
            "1a=$(cat); echo",
            "=$(cat); echo",
        ] {
            assert_eq!(insert(c, "ccs"), None, "{c}");
        }
    }

    #[test]
    fn plan_changes_one_value_and_keeps_formatting() {
        let text = "{\n   \"a\": [1,2],\n   \"statusLine\": {\"type\":\"command\", \"command\": \"input=$(cat); printf '\\\\033[1m➜ %s' \\\"$input\\\"\"},\n   \"z\": 1.0\n}\n";
        let Plan::Edit { text: new, command } = plan(text, "ccs").unwrap() else { panic!() };
        assert_eq!(command, format!("input=$(cat); {SNIPPET} printf '\\033[1m➜ %s' \"$input\""));
        assert!(new.starts_with("{\n   \"a\": [1,2],\n   \"statusLine\": {\"type\":\"command\", ") && new.ends_with("\"},\n   \"z\": 1.0\n}\n"));
        assert_eq!(plan(&new, "ccs"), Ok(Plan::Present)); // running it again changes nothing
        // Called by a path, also one that needs quoting.
        for cmd in ["/x/ccs", "'/x y/ccs'"] {
            let Plan::Edit { text: new, command } = plan(text, cmd).unwrap() else { panic!() };
            assert!(command.contains(&format!("| {cmd} statusline")));
            assert_eq!(plan(&new, "ccs"), Ok(Plan::Present));
        }
    }

    #[test]
    fn plan_leaves_the_rest_to_the_user() {
        let manual = |t: &str| assert!(matches!(plan(t, "ccs"), Ok(Plan::Manual(_))), "{t}");
        manual("{}");
        manual("[]");
        manual(r#"{"statusLine":{"type":"command"}}"#);
        manual(r#"{"statusLine":{"command":"~/sl.sh"}}"#);
        // the same string twice: no telling which one is the command
        manual(r#"{"x":"input=$(cat); a","statusLine":{"command":"input=$(cat); a"}}"#);
        assert!(plan("{ // comment\n}", "ccs").is_err());
        assert!(manual_steps("ccs").contains(SNIPPET));
    }

    #[test]
    fn install_backs_up_first() {
        let dir = std::env::temp_dir().join(format!("ccs-test-install-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let old = r#"{"statusLine":{"command":"input=$(cat); echo"}}"#;
        fs::write(&file, old).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(install(&file, "ccs"), Ok(0));
        let new = fs::read_to_string(&file).unwrap();
        assert!(new.contains("ccs statusline"));
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        let backups = || {
            let all = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
            all.filter(|p| p.to_string_lossy().contains(".bak-ccs-")).collect::<Vec<_>>()
        };
        assert_eq!(backups().len(), 1);
        assert_eq!(fs::read_to_string(&backups()[0]).unwrap(), old);
        assert_eq!(fs::metadata(&backups()[0]).unwrap().permissions().mode() & 0o777, 0o600);

        // Nothing to do, or nothing it may do: no write, no backup.
        assert_eq!(install(&file, "ccs"), Ok(0));
        fs::write(&file, "{}").unwrap();
        assert_eq!(install(&file, "ccs"), Ok(1));
        assert_eq!(fs::read_to_string(&file).unwrap(), "{}");
        assert_eq!(backups().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_rate_limits() {
        let (session, transcript, five, seven) = parse(
            r#"{"session_id":"s1","transcript_path":"/x/s1.jsonl","model":{"id":"x"},"rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1797070461},"seven_day":{"used_percentage":100,"resets_at":1797500000}}}"#,
        );
        assert_eq!((session.as_str(), transcript.as_str()), ("s1", "/x/s1.jsonl"));
        assert_eq!(five, Some(Window { utilization: 0.425, resets_at: 1_797_070_461, status: None }));
        assert_eq!(seven.unwrap().utilization, 1.0);
    }

    #[test]
    fn missing_or_odd_input_is_ignored() {
        for text in ["", "not json", "[]", "{}", r#"{"rate_limits":null}"#, r#"{"rate_limits":{"five_hour":{"resets_at":5}}}"#] {
            assert_eq!(parse(text), (String::new(), String::new(), None, None), "{text}");
        }
        let (_, _, five, seven) = parse(r#"{"rate_limits":{"seven_day":{"used_percentage":3,"resets_at":1797500000}}}"#);
        assert!(five.is_none() && seven.is_some());
    }

    #[test]
    fn token_decides_over_name() {
        let acct = |name: &str, token: &str| Account {
            account: name.into(),
            token: token.into(),
            created: None,
            expires: None,
            extra: Default::default(),
        };
        let v = [acct("a", "tok-a"), acct("b", "tok-b")];
        let pick = |t, n| session_account(&v, t, n).map(|a| a.account.as_str());
        assert_eq!(pick(None, Some("b")), Some("b"));
        assert_eq!(pick(Some("tok-a"), Some("b")), Some("a"));
        assert_eq!(pick(Some("other"), Some("b")), None);
        assert_eq!(pick(None, None), None);
        assert_eq!(pick(None, Some("zzz")), None);
    }
}
