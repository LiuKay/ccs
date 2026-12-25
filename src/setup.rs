//! `ccs setup`: everything outside ccs that switching needs, in one step. Adds the shell
//! integration to `.zshrc` and the quota recording to Claude Code's statusLine command. Each file
//! is backed up first, and one that is set up already is left alone.
//!
//! Only the user starts it: by running it, or by confirming the button in the Magpie plugin.

use crate::{statusline, store};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Whether zsh loads the integration, for `ls --json`. None when that can't be told, or when
/// `run` couldn't change it anyway (another shell).
pub fn shell_ready() -> Option<bool> {
    let text = read_or_empty(&zshrc()?).ok()?;
    Some(loads_ccs(&String::from_utf8_lossy(&text)))
}

/// `cmd` is how shell code calls this binary.
pub fn run(cmd: &str, settings: &Path) -> Result<i32, String> {
    let line = init_line(cmd);
    let Some(rc) = zshrc() else {
        return Err(format!(
            "只能自动设置 zsh（并且 .zshrc 在默认位置），没有修改任何文件。请手动把下面这行加到 shell 的启动文件，bash 把 zsh 换成 bash:\n\n    {line}\n"
        ));
    };
    match add_to_rc(&rc, &line)? {
        Some(backup) => {
            eprintln!("✓ 已在 {} 末尾加入 shell 集成", rc.display());
            if let Some(b) = backup {
                eprintln!("  备份: {}", b.display());
            }
        }
        None => eprintln!("✓ {} 里已经有 shell 集成，不需要修改", rc.display()),
    }
    // Without it quota is still queried now and then, so this is no reason to fail.
    let recorded = match statusline::install(settings, cmd) {
        Ok(code) => code == 0,
        Err(e) => {
            eprintln!("ccs: 警告: {e}");
            false
        }
    };
    println!(
        "终端切换已启用，重开终端后生效。{}",
        if recorded { "" } else { "状态栏命令没有修改，当前账号的额度最多每 30 分钟查询一次。" }
    );
    Ok(0)
}

fn zshrc() -> Option<PathBuf> {
    if !store::env_nonempty("SHELL")?.ends_with("/zsh") {
        return None;
    }
    if let Some(d) = store::env_nonempty("ZDOTDIR") {
        return Some(PathBuf::from(d).join(".zshrc"));
    }
    let home = store::home().ok()?;
    // An app started from the Dock doesn't see a ZDOTDIR set there: better not to guess.
    let moved = [home.join(".zshenv"), "/etc/zshenv".into()]
        .iter()
        .any(|f| fs::read(f).is_ok_and(|t| String::from_utf8_lossy(&t).contains("ZDOTDIR")));
    (!moved).then(|| home.join(".zshrc"))
}

fn read_or_empty(path: &Path) -> Result<Vec<u8>, String> {
    match fs::read(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("读取 {} 失败: {e}", path.display())),
    }
}

fn loads_ccs(rc: &str) -> bool {
    rc.lines()
        .map(str::trim_start)
        .any(|l| !l.starts_with('#') && (l.contains("ccs init") || l.contains("ccs' init")))
}

/// Does nothing in a shell started after ccs is gone.
fn init_line(cmd: &str) -> String {
    format!("command -v {cmd} >/dev/null && eval \"$({cmd} init zsh)\"")
}

/// Append `line`. None if the integration is there already, else the backup made (none for a new
/// file). The file may hold any bytes; they are kept.
fn add_to_rc(rc: &Path, line: &str) -> Result<Option<Option<PathBuf>>, String> {
    let old = read_or_empty(rc)?;
    if loads_ccs(&String::from_utf8_lossy(&old)) {
        return Ok(None);
    }
    let (mode, backup) = match fs::metadata(rc) {
        Ok(m) => {
            let mode = m.permissions().mode() & 0o777;
            let b = store::back_up(rc, &old, mode).map_err(|e| format!("备份 {} 失败，没有修改: {e}", rc.display()))?;
            (mode, Some(b))
        }
        Err(_) => (0o644, None),
    };
    let mut new = old;
    if !new.is_empty() {
        new.extend_from_slice(if new.ends_with(b"\n") { b"\n" } else { b"\n\n" });
    }
    new.extend_from_slice(format!("# ccs: use the Claude account picked most recently\n{line}\n").as_bytes());
    store::write_atomic(rc, &new, mode).map_err(|e| format!("写入 {} 失败: {e}", rc.display()))?;
    Ok(Some(backup))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_integration() {
        assert!(loads_ccs("a\n  eval \"$(ccs init zsh)\"\n"));
        assert!(loads_ccs(&init_line("ccs")));
        assert!(loads_ccs(&init_line("/a/b/ccs")));
        assert!(loads_ccs(&init_line("'/a b/ccs'")));
        assert!(!loads_ccs("# eval \"$(ccs init zsh)\"\nalias x=ccs\n"));
        assert!(!loads_ccs(""));
    }

    #[test]
    fn appends_once_after_a_backup() {
        let dir = std::env::temp_dir().join(format!("ccs-test-setup-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rc = dir.join(".zshrc");
        let line = init_line("ccs");

        // No file yet: made, nothing to back up.
        assert_eq!(add_to_rc(&rc, &line), Ok(Some(None)));
        assert_eq!(add_to_rc(&rc, &line), Ok(None));

        // Bytes that aren't UTF-8 and a missing last newline survive.
        let old = b"export A=1\n# \xff\nalias b=c";
        fs::write(&rc, old).unwrap();
        fs::set_permissions(&rc, fs::Permissions::from_mode(0o600)).unwrap();
        let backup = add_to_rc(&rc, &line).unwrap().unwrap().unwrap();
        assert_eq!(fs::read(&backup).unwrap(), old);
        let new = fs::read(&rc).unwrap();
        assert!(new.starts_with(b"export A=1\n# \xff\nalias b=c\n\n# ccs"));
        assert!(new.ends_with(format!("{line}\n").as_bytes()));
        assert_eq!(fs::metadata(&rc).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }
}
