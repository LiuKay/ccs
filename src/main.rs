//! ccs — switch Claude Code accounts in the current shell via CLAUDE_CODE_OAUTH_TOKEN.

mod cache;
mod fmt;
mod probe;
mod refresh;
mod store;
mod ui;
mod view;

use std::io::{self, IsTerminal, Read, Write};
use std::time::{Duration, Instant};
use store::Account;

const HELP: &str = "\
ccs — Claude Code 账号切换

用法:
  ccs                    选择账号，切换当前终端（↑↓/jk 移动，Enter 确认，1-9 直选，r 刷新额度，q 取消）
  ccs use <名字>          不弹列表，直接切换（名字可以只写开头，只要不重复）
  ccs add <名字>          添加账号，粘贴 claude setup-token 生成的 token
      --expires YYYY-MM-DD  手动指定到期日（默认：添加当天 + 365 天）
      --no-check            不验证 token
      -f, --force           同名账号直接覆盖，不再询问
  ccs rm <名字> [-y]      删除账号
  ccs ls [-r]             列出账号和额度（-r 强制重新查询）
  ccs refresh [--force]   查询额度并写入缓存
  ccs probe <名字>        调试：显示 Claude Code 返回的原始额度数据（总会真正查询）

  已用满、还没到重置时间的账号不会被自动查询，到了重置时间自动恢复；
  按 r、ccs ls -r 或 --force 时照常查询。

  新开的终端会自动沿用最近一次选择的账号（该终端已经设置了 CLAUDE_CODE_OAUTH_TOKEN 时不会覆盖）。
  ccs init [zsh|bash]     输出 shell 集成函数

首次使用:
  1. 在 ~/.zshrc 里加一行  eval \"$(ccs init zsh)\"  然后重开终端
  2. claude setup-token        生成 token（每个账号做一次）
  3. ccs add 你的账号名         粘贴 token
  4. ccs                       选好账号后，在这个终端里运行 claude 就是用这个账号

文件:
  账号  ~/.config/ccs/accounts.json   （环境变量 CCS_CONFIG 可以改路径）
  缓存  ~/.cache/ccs/usage.json        （额度缓存，不含 token）
";

/// Defines `ccs` as a shell function: `ccs` / `ccs use <name>` export the chosen token into
/// the current shell; everything else is passed through to the binary.
/// The binary prints exactly `<name>\t<token>` on success (both validated to contain no tabs,
/// newlines or shell metacharacters), and nothing with a non-zero status on cancel.
/// At shell startup, if no token is set yet, the most recently picked account is restored
/// silently (`pick --last`: no UI, no quota query, no output on failure).
const INIT: &str = r#"# ccs shell integration
ccs() {
  case "${1-}" in
    ""|use)
      local __ccs_out
      __ccs_out="$(command ccs pick "${@:2}")" || return
      export CCS_ACCOUNT="${__ccs_out%%$'\t'*}"
      export CLAUDE_CODE_OAUTH_TOKEN="${__ccs_out#*$'\t'}"
      ;;
    *) command ccs "$@" ;;
  esac
}
# New shells start on the account picked most recently, unless a token is already set.
if [ -z "${CLAUDE_CODE_OAUTH_TOKEN-}" ] && __ccs_out="$(command ccs pick --last 2>/dev/null)"; then
  export CCS_ACCOUNT="${__ccs_out%%$'\t'*}"
  export CLAUDE_CODE_OAUTH_TOKEN="${__ccs_out#*$'\t'}"
fi
unset __ccs_out
"#;

fn main() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ui::restore_terminal();
        prev(info);
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ccs: {e}");
            2
        }
    };
    std::process::exit(code);
}

fn run(args: &[String]) -> Result<i32, String> {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let rest = args.get(1..).unwrap_or(&[]);
    match cmd {
        "" | "pick" | "use" => cmd_pick(rest),
        "add" => cmd_add(rest),
        "rm" | "remove" => cmd_rm(rest),
        "ls" | "list" => cmd_ls(rest),
        "refresh" => cmd_refresh(rest),
        "probe" => cmd_probe(rest),
        "init" => cmd_init(rest),
        "-h" | "--help" | "help" => {
            print!("{HELP}");
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            println!("ccs {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        other => Err(format!("未知命令 {other:?}，运行 ccs --help 查看用法")),
    }
}

// ---------------------------------------------------------------------------------------------
// pick / use

fn cmd_pick(rest: &[String]) -> Result<i32, String> {
    if rest.first().map(String::as_str) == Some("--last") {
        return cmd_pick_last(&rest[1..]);
    }
    if rest.len() > 1 {
        return Err("用法: ccs use <账号名>".into());
    }
    if io::stdout().is_terminal() {
        // Not captured by the shell function, so the switch could never reach this shell.
        // Refuse rather than print the token onto the screen.
        return Err(not_integrated());
    }
    let path = store::path()?;
    let accounts = store::load(&path)?;
    if accounts.is_empty() {
        return Err(no_accounts());
    }
    let warnings = env_warnings();
    let idx = match rest.first() {
        Some(q) => find(&accounts, q)?,
        None => match ui::pick(&accounts, &warnings, current_index(&accounts))? {
            Some(i) => i,
            None => return Ok(1),
        },
    };
    let a = &accounts[idx];

    let mut out = io::stdout().lock();
    writeln!(out, "{}\t{}", a.account, a.token)
        .and_then(|()| out.flush())
        .map_err(|e| format!("输出失败: {e}"))?;
    cache::save_last(&a.account);

    let mut msg = fmt::Line::default();
    msg.push("✓ ", fmt::GREEN)
        .push("当前终端已切换到 ", fmt::PLAIN)
        .push(&a.account, fmt::PLAIN.bold());
    eprintln!("{}", msg.render(stderr_color(), None));
    for w in &warnings {
        eprintln!("  ⚠ {w}");
    }
    Ok(0)
}

/// Shell-startup restore: print the most recently picked account, silently. Exits 1 with no
/// output when there is nothing safe to restore: no remembered account, it was removed (exact
/// name match only, never a prefix), its token is past its expiry date, or the cache knows the
/// token is invalid. Never shows UI and never queries quota.
fn cmd_pick_last(rest: &[String]) -> Result<i32, String> {
    if !rest.is_empty() {
        return Err("用法: ccs pick --last".into());
    }
    if io::stdout().is_terminal() {
        return Err(not_integrated());
    }
    let Some(name) = cache::load_last() else { return Ok(1) };
    let accounts = store::load(&store::path()?)?;
    let Some(a) = accounts.iter().find(|a| a.account == name) else { return Ok(1) };
    if a.expiry().is_some_and(|exp| exp < fmt::today()) {
        return Ok(1);
    }
    if cache::lookup(&cache::load(), a).is_some_and(|e| e.invalid) {
        return Ok(1);
    }
    let mut out = io::stdout().lock();
    writeln!(out, "{}\t{}", a.account, a.token)
        .and_then(|()| out.flush())
        .map_err(|e| format!("输出失败: {e}"))?;
    Ok(0)
}

fn find(accounts: &[Account], q: &str) -> Result<usize, String> {
    if let Some(i) = accounts.iter().position(|a| a.account == q) {
        return Ok(i);
    }
    let ql = q.to_lowercase();
    let exact: Vec<usize> = (0..accounts.len()).filter(|&i| accounts[i].account.to_lowercase() == ql).collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    let prefix: Vec<usize> = (0..accounts.len())
        .filter(|&i| accounts[i].account.to_lowercase().starts_with(&ql))
        .collect();
    match prefix.len() {
        1 => Ok(prefix[0]),
        0 => Err(format!("没有名为 {q:?} 的账号。已有: {}", names(accounts))),
        _ => Err(format!(
            "{q:?} 匹配到多个账号: {}，请写得更完整",
            prefix.iter().map(|&i| accounts[i].account.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn current_index(accounts: &[Account]) -> Option<usize> {
    let t = std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok()?;
    accounts.iter().position(|a| a.token == t)
}

/// Things that would make Claude Code ignore CLAUDE_CODE_OAUTH_TOKEN.
fn env_warnings() -> Vec<String> {
    let mut w = Vec::new();
    for k in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
        if store::env_nonempty(k).is_some() {
            w.push(format!(
                "当前环境设置了 {k}，它的优先级高于 CLAUDE_CODE_OAUTH_TOKEN，选中的账号可能不生效（可执行 unset {k}）"
            ));
        }
    }
    for k in ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"] {
        if store::env_nonempty(k).is_some_and(|v| v != "0" && v != "false") {
            w.push(format!("当前环境设置了 {k}，Claude Code 会走第三方平台，选中的账号不会生效"));
        }
    }
    if let Some(settings) = claude_user_settings() {
        if settings.get("apiKeyHelper").is_some() {
            w.push("Claude Code 的 settings.json 配置了 apiKeyHelper，它的优先级高于 CLAUDE_CODE_OAUTH_TOKEN".into());
        }
        if let Some(env) = settings.get("env").and_then(|e| e.as_object()) {
            for k in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
                if env.contains_key(k) {
                    w.push(format!("Claude Code 的 settings.json 的 env 里设置了 {k}，选中的账号可能不生效"));
                }
            }
        }
    }
    w
}

fn claude_user_settings() -> Option<serde_json::Value> {
    let dir = match store::env_nonempty("CLAUDE_CONFIG_DIR") {
        Some(d) => std::path::PathBuf::from(d),
        None => store::home().ok()?.join(".claude"),
    };
    let text = std::fs::read_to_string(dir.join("settings.json")).ok()?;
    serde_json::from_str(&text).ok()
}

// ---------------------------------------------------------------------------------------------
// add / rm

fn cmd_add(rest: &[String]) -> Result<i32, String> {
    let mut name: Option<String> = None;
    let mut check = true;
    let mut expires: Option<String> = None;
    let mut force = false;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--no-check" => check = false,
            "-f" | "--force" => force = true,
            "--expires" => {
                let d = it.next().ok_or("--expires 需要一个日期，例如 --expires 2027-12-03")?;
                expires = Some(d.clone());
            }
            s if s.starts_with('-') => return Err(format!("未知参数 {s}")),
            s => {
                if name.replace(s.to_string()).is_some() {
                    return Err("只能指定一个账号名（名字里有空格请用引号括起来）".into());
                }
            }
        }
    }
    let name = name.ok_or("用法: ccs add <账号名> [--expires YYYY-MM-DD] [--no-check] [-f]")?;
    store::validate_name(&name)?;
    if let Some(e) = &expires {
        if fmt::parse_date(e).is_none() {
            return Err(format!("--expires 的日期格式应为 YYYY-MM-DD，实际是 {e:?}"));
        }
    }

    let path = store::path()?;
    let mut accounts = store::load(&path)?;
    let existing = accounts.iter().position(|a| a.account == name);
    if existing.is_some() && !force {
        if !io::stdin().is_terminal() {
            return Err(format!("账号 {name} 已存在，覆盖请加 -f"));
        }
        if !confirm(&format!("账号 {name} 已存在，用新 token 覆盖？[y/N] "))? {
            return Ok(1);
        }
    }

    let token = read_token()?;
    store::validate_token(&token)?;
    if let Some(other) = accounts.iter().find(|a| a.token == token && a.account != name) {
        return Err(format!("这个 token 已经保存在账号 {} 下了", other.account));
    }

    let mut outcome = None;
    if check {
        let tty = io::stderr().is_terminal();
        eprint!("正在用 Claude Code 验证 token 并查询额度（约 5–10 秒）…");
        let _ = io::stderr().flush();
        let o = probe::probe(&token, &cache::probe_cwd());
        if tty {
            eprint!("\r\x1b[K");
        } else {
            eprintln!();
        }
        match &o {
            probe::Outcome::Auth(msg) => {
                return Err(format!(
                    "token 无效，没有保存。\n  Claude Code 返回: {msg}\n  请确认粘贴的是 claude setup-token 最后输出的完整 token。"
                ));
            }
            probe::Outcome::Fail(msg) => eprintln!("ccs: 警告: 暂时无法验证 token（{msg}），仍然保存"),
            probe::Outcome::Ok(_) => {}
        }
        outcome = Some(o);
    }

    let mut acct = Account {
        account: name.clone(),
        token,
        created: Some(fmt::fmt_date(fmt::today())),
        expires,
        extra: Default::default(),
    };
    match existing {
        Some(i) => {
            acct.extra = std::mem::take(&mut accounts[i].extra);
            accounts[i] = acct.clone();
        }
        None => accounts.push(acct.clone()),
    }
    store::save(&path, &accounts)?;

    let now = fmt::now_secs();
    let _ = cache::update(|c| {
        c.remove(&name);
        if let Some(o) = &outcome {
            cache::record(c, &acct, o, now);
        }
    });

    let mut msg = fmt::Line::default();
    msg.push("✓ ", fmt::GREEN).push(format!("已保存 {name}"), fmt::PLAIN);
    eprintln!("{}（{}）", msg.render(stderr_color(), None), path.display());
    let entries = cache::load();
    let cx = view::Ctx {
        now,
        today: fmt::today(),
        name_width: fmt::str_width(&name).min(32),
        spin: ' ',
        refreshing: false,
        forced_since: None,
    };
    let row = view::row(&acct, cache::lookup(&entries, &acct), &cx, None, false);
    eprintln!("{}", row.render(stderr_color(), None));
    Ok(0)
}

fn read_token() -> Result<String, String> {
    let raw = if io::stdin().is_terminal() {
        ui::read_secret("粘贴 claude setup-token 生成的 token 后回车（输入不会显示）: ")?
    } else {
        let mut s = String::new();
        io::stdin().read_to_string(&mut s).map_err(|e| format!("读取 token 失败: {e}"))?;
        s
    };
    Ok(raw.trim().to_string())
}

fn cmd_rm(rest: &[String]) -> Result<i32, String> {
    let mut yes = false;
    let mut name: Option<String> = None;
    for arg in rest {
        match arg.as_str() {
            "-y" | "--yes" => yes = true,
            s if s.starts_with('-') => return Err(format!("未知参数 {s}")),
            s => {
                if name.replace(s.to_string()).is_some() {
                    return Err("一次只能删除一个账号".into());
                }
            }
        }
    }
    let name = name.ok_or("用法: ccs rm <账号名> [-y]")?;
    let path = store::path()?;
    let mut accounts = store::load(&path)?;
    let Some(i) = accounts.iter().position(|a| a.account == name) else {
        return Err(format!("没有名为 {name:?} 的账号（删除需要写完整名字）。已有: {}", names(&accounts)));
    };
    if !yes {
        if !io::stdin().is_terminal() {
            return Err("非交互环境下删除请加 -y".into());
        }
        if !confirm(&format!("确定删除账号 {name}？[y/N] "))? {
            return Ok(1);
        }
    }
    let removed = accounts.remove(i);
    store::save(&path, &accounts)?;
    let _ = cache::update(|c| {
        c.remove(&name);
    });
    cache::clear_last_if(&name);
    eprintln!("✓ 已删除 {name}");
    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().as_deref() == Some(removed.token.as_str()) {
        eprintln!("  注意: 当前终端仍在使用这个账号的 token，执行 ccs 换一个账号或重开终端。");
    }
    Ok(0)
}

fn confirm(prompt: &str) -> Result<bool, String> {
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin().read_line(&mut line).map_err(|e| format!("读取输入失败: {e}"))?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

// ---------------------------------------------------------------------------------------------
// ls / refresh / probe / init

fn cmd_ls(rest: &[String]) -> Result<i32, String> {
    let mut force = false;
    for arg in rest {
        match arg.as_str() {
            "-r" | "--refresh" => force = true,
            s => return Err(format!("未知参数 {s}")),
        }
    }
    let accounts = store::load(&store::path()?)?;
    if accounts.is_empty() {
        println!("{}", no_accounts());
        return Ok(0);
    }
    let now = fmt::now_secs();
    let snapshot = cache::load();
    if force || accounts.iter().any(|a| cache::is_stale(cache::lookup(&snapshot, a), now)) {
        refresh_with_progress(force, false)?;
    }

    let entries = cache::load();
    let cx = view::Ctx {
        now: fmt::now_secs(),
        today: fmt::today(),
        name_width: view::name_width(&accounts),
        spin: ' ',
        refreshing: false,
        forced_since: None,
    };
    let current = current_index(&accounts);
    let color = io::stdout().is_terminal() && fmt::color_enabled();
    let mut out = io::stdout().lock();
    for (i, a) in accounts.iter().enumerate() {
        let line = view::row(a, cache::lookup(&entries, a), &cx, None, current == Some(i));
        writeln!(out, "{}", line.render(color, None)).map_err(|e| format!("输出失败: {e}"))?;
    }
    Ok(0)
}

/// Run a refresh in the foreground; if one is already running (e.g. started by the picker),
/// wait for it instead. Returns how many accounts this call probed (None if it waited).
fn refresh_with_progress(force: bool, quiet: bool) -> Result<Option<usize>, String> {
    let tty = !quiet && io::stderr().is_terminal();
    let ran = refresh::run(force, |done, total| {
        if tty && total > 0 {
            eprint!("\r\x1b[K查询额度中 {done}/{total}…");
            let _ = io::stderr().flush();
        }
    })?;
    if ran.is_none() {
        let start = Instant::now();
        while cache::refresher_running() && start.elapsed() < Duration::from_secs(90) {
            if tty {
                eprint!("\r\x1b[K等待正在进行的额度查询…");
                let _ = io::stderr().flush();
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    if tty {
        eprint!("\r\x1b[K");
        let _ = io::stderr().flush();
    }
    Ok(ran)
}

fn cmd_refresh(rest: &[String]) -> Result<i32, String> {
    let mut force = false;
    let mut quiet = false;
    for arg in rest {
        match arg.as_str() {
            "-f" | "--force" => force = true,
            "-q" | "--quiet" => quiet = true,
            s => return Err(format!("未知参数 {s}")),
        }
    }
    if quiet {
        // Background mode (started by the picker): never wait, never print.
        refresh::run(force, |_, _| {})?;
        return Ok(0);
    }
    match refresh_with_progress(force, false)? {
        Some(0) => eprintln!(
            "没有需要查询的账号：额度数据都在 {} 分钟内（强制刷新用 --force），或账号已用满、还没到重置时间",
            cache::TTL / 60
        ),
        Some(n) => eprintln!("✓ 已刷新 {n} 个账号的额度"),
        None => eprintln!("✓ 已等待另一个正在进行的额度查询完成"),
    }
    Ok(0)
}

fn cmd_probe(rest: &[String]) -> Result<i32, String> {
    let [q] = rest else { return Err("用法: ccs probe <账号名>".into()) };
    let accounts = store::load(&store::path()?)?;
    if accounts.is_empty() {
        return Err(no_accounts());
    }
    let a = &accounts[find(&accounts, q)?];
    eprintln!("正在用 {} 查询 {} 的额度…", probe::claude_bin(), a.account);
    let (outcome, raw) = probe::probe_debug(&a.token, &cache::probe_cwd());
    println!("--- Claude Code 输出中与额度相关的行:");
    if raw.is_empty() {
        println!("(没有)");
    }
    for line in &raw {
        println!("{}", compact(line));
    }
    println!("--- 解析结果:");
    println!("{outcome:#?}");
    let _ = cache::update(|c| cache::record(c, a, &outcome, fmt::now_secs()));
    Ok(if matches!(outcome, probe::Outcome::Ok(_)) { 0 } else { 1 })
}

/// Drop bulky fields from a stream-json line for display.
fn compact(line: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(serde_json::Value::Object(mut m)) => {
            for k in ["usage", "modelUsage", "model_usage_since_last_result", "subagent_stats", "message", "uuid", "session_id"] {
                m.remove(k);
            }
            serde_json::to_string(&m).unwrap_or_else(|_| line.to_string())
        }
        _ => line.to_string(),
    }
}

fn cmd_init(rest: &[String]) -> Result<i32, String> {
    match rest.first().map(String::as_str).unwrap_or(detect_shell()) {
        "zsh" | "bash" => {
            print!("{INIT}");
            Ok(0)
        }
        other => Err(format!("不支持的 shell {other:?}，目前支持 zsh 和 bash")),
    }
}

// ---------------------------------------------------------------------------------------------
// helpers

fn detect_shell() -> &'static str {
    if std::env::var("SHELL").unwrap_or_default().ends_with("bash") {
        "bash"
    } else {
        "zsh"
    }
}

fn not_integrated() -> String {
    let sh = detect_shell();
    format!(
        "还没有启用 shell 集成，切换无法作用到当前终端。\n\
         请把下面这行加到 ~/.{sh}rc，然后重开终端（或执行 source ~/.{sh}rc）:\n\n    \
         eval \"$(ccs init {sh})\"\n"
    )
}

fn no_accounts() -> String {
    "还没有账号。先运行 claude setup-token 生成 token，再用 ccs add <账号名> 添加。".into()
}

fn names(accounts: &[Account]) -> String {
    if accounts.is_empty() {
        return "（无）".into();
    }
    accounts.iter().map(|a| a.account.as_str()).collect::<Vec<_>>().join(", ")
}

fn stderr_color() -> bool {
    io::stderr().is_terminal() && fmt::color_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(name: &str) -> Account {
        Account {
            account: name.into(),
            token: format!("sk-ant-oat01-{}0123456789", name.replace(['@', '.'], "")),
            created: None,
            expires: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn find_matches() {
        let v = vec![acct("work@a.com"), acct("Personal@b.com"), acct("work2@a.com")];
        assert_eq!(find(&v, "work@a.com"), Ok(0));
        assert_eq!(find(&v, "personal@b.com"), Ok(1));
        assert_eq!(find(&v, "pers"), Ok(1));
        assert_eq!(find(&v, "work2"), Ok(2));
        assert!(find(&v, "work").is_err()); // ambiguous
        assert!(find(&v, "zzz").is_err());
    }
}
