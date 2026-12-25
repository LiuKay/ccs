//! ccs — switch Claude Code accounts in the current shell via CLAUDE_CODE_OAUTH_TOKEN.

mod cache;
mod chats;
mod fmt;
mod probe;
mod refresh;
mod setup;
mod statusline;
mod store;
mod ui;
mod view;

use std::io::{self, IsTerminal, Read, Write};
use std::time::{Duration, Instant};
use store::Account;

const HELP: &str = "\
ccs — Claude Code 账号切换

用法:
  ccs                    选择账号，切换所有终端（↑↓/jk 移动，Enter 确认，1-9 直选，r 刷新额度，q 取消）
  ccs use <名字>          不弹列表，直接切换（名字可以只写开头，只要不重复）
  ccs add <名字>          添加账号，粘贴 claude setup-token 生成的 token
      --expires YYYY-MM-DD  手动指定到期日（默认：添加当天 + 365 天）
      --no-check            不验证 token
      -f, --force           同名账号直接覆盖，不再询问
  ccs rm <名字> [-y]      删除账号
  ccs ls [-r]             列出账号和额度（-r 强制重新查询）
      --json                输出 JSON：只读缓存，不查询，不含 token
  ccs default [名字]      同 ccs use，给其他程序用（不需要 shell 集成）；不写名字则显示当前选择的账号
  ccs refresh [名字]      查询额度并写入缓存（不写名字则查询所有账号）
      --force               不管缓存多新、是否已用满，都重新查询
      --older-than <秒>     只查询缓存早于这个时间的账号（默认 300）
  ccs probe <名字>        调试：显示 Claude Code 返回的原始额度数据（总会真正查询）

  已用满、还没到重置时间的账号不会被自动查询，到了重置时间自动恢复；
  按 r、ccs ls -r 或 --force 时照常查询。

  所有终端都跟随最近一次选择的账号，不管是在哪个终端或 Magpie 里选的。正在运行的 claude 不受影响，
  退出后重新启动就会用新账号。自己手动设置了 CLAUDE_CODE_OAUTH_TOKEN 的终端不会被覆盖。
  ccs continue [名字]     换账号继续 Alma 里因额度用完停下的 Claude 会话：退出并恢复原会话，再发送“继续”
      --list                只列出这些会话
      --pane <编号>         只处理指定的会话，可以重复（编号见 --list 或 alma herdr chats）
      -y                    不再确认
      --json                输出 JSON（给其他程序用，要和 --list 或 -y 一起用）
  ccs setup               一次设置好终端切换和状态栏额度：修改 ~/.zshrc 和 Claude Code 的设置（都会先备份）
  ccs init [zsh|bash]     输出 shell 集成函数
  ccs statusline          给 Claude Code 的 statusLine 命令用：从 stdin 读它的 JSON，把额度记入缓存，没有输出
      --install             把它加进 Claude Code 的 statusLine 命令（先备份 settings.json；认不出的写法不会改）

首次使用:
  1. ccs setup                 然后重开终端（也可以自己在 ~/.zshrc 里加一行  eval \"$(ccs init zsh)\"）
  2. claude setup-token        生成 token（每个账号做一次）
  3. ccs add 你的账号名         粘贴 token
  4. ccs                       选好账号后，运行 claude 就是用这个账号

文件:
  账号  ~/.config/ccs/accounts.json   （环境变量 CCS_CONFIG 可以改路径）
  缓存  ~/.cache/ccs/usage.json        （额度缓存，不含 token）
";

/// Defines `ccs` as a shell function: `ccs` / `ccs use <name>` export the chosen token into
/// the current shell; everything else is passed through to the binary.
/// The binary prints exactly `<name>\t<token>` on success (both validated to contain no tabs,
/// newlines or shell metacharacters), and nothing with a non-zero status on cancel.
///
/// Every shell follows the account picked most recently, wherever it was picked. `__ccs_sync`
/// runs at startup and then before each command (zsh) or prompt (bash), so a `claude` started
/// afterwards uses it; one already running keeps the environment it was started with. It only
/// reads the small `last` file, and runs the binary (`pick --last`: no UI, no quota query, no
/// output on failure) when the name there is not this shell's.
/// `__ccs_bin` calls the binary, `CCS_BIN_CALL` being filled in by `init_script`.
/// `__ccs_token` (not exported) is the token ccs put here; when the variable holds anything
/// else the user set it by hand, and it is left alone.
const INIT: &str = r#"# ccs shell integration
__ccs_bin() { CCS_BIN_CALL "$@"; }
__ccs_set() {
  export CCS_ACCOUNT="${1%%$'\t'*}"
  export CLAUDE_CODE_OAUTH_TOKEN="${1#*$'\t'}"
  __ccs_token="$CLAUDE_CODE_OAUTH_TOKEN"
}
ccs() {
  case "${1-}" in
    ""|use)
      local __ccs_out
      __ccs_out="$(__ccs_bin pick "${@:2}")" || return
      __ccs_set "$__ccs_out"
      ;;
    *) __ccs_bin "$@" ;;
  esac
}
# Follow the account picked most recently in any terminal, unless a token was set by hand.
__ccs_sync() {
  local __ccs_status=$? __ccs_out
  if [ "${CLAUDE_CODE_OAUTH_TOKEN-}" = "${__ccs_token-}" ] &&
     { IFS= read -r __ccs_out < "${XDG_CACHE_HOME:-$HOME/.cache}/ccs/last"; } 2>/dev/null &&
     [ "$__ccs_out" != "${CCS_ACCOUNT-}" ] &&
     __ccs_out="$(__ccs_bin pick --last 2>/dev/null)"; then
    __ccs_set "$__ccs_out"
  fi
  return $__ccs_status
}
[ -n "${CLAUDE_CODE_OAUTH_TOKEN-}" ] || unset CCS_ACCOUNT
__ccs_token="${CCS_ACCOUNT:+${CLAUDE_CODE_OAUTH_TOKEN-}}"
__ccs_sync
if [ -n "${ZSH_VERSION-}" ]; then
  autoload -Uz add-zsh-hook && add-zsh-hook preexec __ccs_sync
else
  case "${PROMPT_COMMAND-}" in
    *__ccs_sync*) ;;
    *) PROMPT_COMMAND="__ccs_sync${PROMPT_COMMAND:+; $PROMPT_COMMAND}" ;;
  esac
fi
"#;

/// `cmd` is "ccs" or a path (`self_command`).
fn init_script(cmd: &str) -> String {
    // `command` looks past the function of the same name.
    let call = if cmd == "ccs" { "command ccs" } else { cmd };
    INIT.replace("CCS_BIN_CALL", call)
}

/// How shell code should call this binary: by name if it was found in PATH this time, else by its
/// path. The Magpie plugin keeps a copy outside PATH.
fn self_command() -> Result<String, String> {
    match std::env::args().next() {
        Some(a) if a.contains('/') => {
            let path = std::path::absolute(&a).map_err(|e| format!("无法确定 ccs 的位置: {e}"))?;
            Ok(store::shell_word(&path.to_string_lossy()))
        }
        _ => Ok("ccs".into()),
    }
}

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
        "default" => cmd_default(rest),
        "refresh" => cmd_refresh(rest),
        "continue" => cmd_continue(rest),
        "probe" => cmd_probe(rest),
        "init" => cmd_init(rest),
        "setup" if rest.is_empty() => setup::run(&self_command()?, &claude_settings_path()?),
        "setup" => Err("用法: ccs setup".into()),
        "statusline" => cmd_statusline(rest),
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
    let saved = cache::save_last(&a.account);

    let mut msg = fmt::Line::default();
    msg.push("✓ ", fmt::GREEN)
        .push("已切换到 ", fmt::PLAIN)
        .push(&a.account, fmt::PLAIN.bold());
    eprintln!("{}", msg.render(stderr_color(), None));
    for w in &warnings {
        eprintln!("  ⚠ {w}");
    }
    if !saved {
        // This shell would follow the old choice again at its next command.
        eprintln!("  ⚠ 无法写入 ~/.cache/ccs/last，这次选择不会保留");
    }
    Ok(0)
}

/// For shells following the last choice (`__ccs_sync`): print the most recently picked account, silently. Exits 1 with no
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
    if unusable(a, &cache::load(), fmt::today()).is_some() {
        return Ok(1);
    }
    let mut out = io::stdout().lock();
    writeln!(out, "{}\t{}", a.account, a.token)
        .and_then(|()| out.flush())
        .map_err(|e| format!("输出失败: {e}"))?;
    Ok(0)
}

/// Why shells must not follow the choice to this account, if there is a reason.
fn unusable(a: &Account, entries: &cache::Cache, today: i64) -> Option<String> {
    if let Some(exp) = a.expiry().filter(|&exp| exp < today) {
        return Some(format!("token 已于 {} 到期", fmt::fmt_date(exp)));
    }
    cache::lookup(entries, a).is_some_and(|e| e.invalid).then(|| "token 已失效".into())
}

/// Set (or show) the account all shells follow. It never prints a token; the shells pick the
/// change up by themselves (`__ccs_sync`). The shell function passes it straight through.
fn cmd_default(rest: &[String]) -> Result<i32, String> {
    let accounts = store::load(&store::path()?)?;
    let q = match rest {
        [] => {
            return Ok(match cache::load_last().filter(|n| accounts.iter().any(|a| a.account == *n)) {
                Some(name) => {
                    println!("{name}");
                    0
                }
                None => 1,
            });
        }
        [q] if !q.starts_with('-') => q,
        _ => return Err("用法: ccs default [账号名]".into()),
    };
    if accounts.is_empty() {
        return Err(no_accounts());
    }
    let a = &accounts[find(&accounts, q)?];
    if let Some(why) = unusable(a, &cache::load(), fmt::today()) {
        return Err(format!("{} 的{why}，没有切换", a.account));
    }
    if !cache::save_last(&a.account) {
        return Err("无法写入 ~/.cache/ccs/last，没有切换".into());
    }
    eprintln!("✓ 已切换到 {}（正在运行的 claude 重新启动后生效）", a.account);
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

fn claude_settings_path() -> Result<std::path::PathBuf, String> {
    let dir = match store::env_nonempty("CLAUDE_CONFIG_DIR") {
        Some(d) => std::path::PathBuf::from(d),
        None => store::home()?.join(".claude"),
    };
    Ok(dir.join("settings.json"))
}

fn claude_user_settings() -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(claude_settings_path().ok()?).ok()?;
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
    let mut json = false;
    for arg in rest {
        match arg.as_str() {
            "-r" | "--refresh" => force = true,
            "--json" => json = true,
            s => return Err(format!("未知参数 {s}")),
        }
    }
    let accounts = store::load(&store::path()?)?;
    if json {
        if force {
            return Err("--json 只读缓存，不能和 -r 一起用；要查询请先运行 ccs refresh".into());
        }
        let list = list_json(&accounts, &cache::load(), cache::load_last().as_deref(), fmt::now_secs(), fmt::today());
        let list = serde_json::json!({ "version": 1, "shell_ready": setup::shell_ready(), "accounts": list });
        writeln!(io::stdout().lock(), "{list:#}").map_err(|e| format!("输出失败: {e}"))?;
        return Ok(0);
    }
    if accounts.is_empty() {
        println!("{}", no_accounts());
        return Ok(0);
    }
    let now = fmt::now_secs();
    let snapshot = cache::load();
    if force || accounts.iter().any(|a| cache::is_stale(cache::lookup(&snapshot, a), now)) {
        refresh_with_progress(&refresh::Scope::all(force))?;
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

/// `ccs ls --json`, for other programs (the Magpie plugin). Never contains a token or its
/// fingerprint. `utilization` is a 0..1 fraction; times are unix seconds.
fn list_json(
    accounts: &[Account],
    entries: &cache::Cache,
    default: Option<&str>,
    now: i64,
    today: i64,
) -> Vec<serde_json::Value> {
    let window = |w: &Option<cache::Window>| {
        w.as_ref().map(|w| serde_json::json!({ "utilization": w.utilization, "resets_at": w.resets_at }))
    };
    accounts
        .iter()
        .map(|a| {
            let e = cache::lookup(entries, a);
            serde_json::json!({
                "name": a.account,
                "default": default == Some(a.account.as_str()),
                "expires": a.expiry().map(fmt::fmt_date),
                "expired": a.expiry().is_some_and(|exp| exp < today),
                "invalid": e.is_some_and(|e| e.invalid),
                "error": e.and_then(|e| e.error.clone()),
                "checked_at": e.map(|e| e.checked_at),
                "ok_at": e.and_then(|e| e.ok_at),
                "blocked_until": e.and_then(|e| cache::blocked_until(e, now)),
                "five_hour": e.and_then(|e| window(&e.five_hour)),
                "seven_day": e.and_then(|e| window(&e.seven_day)),
            })
        })
        .collect()
}

/// Run a refresh in the foreground; if one is already running (e.g. started by the picker),
/// wait for it instead. Returns how many accounts this call probed (None if it waited).
fn refresh_with_progress(scope: &refresh::Scope) -> Result<Option<usize>, String> {
    let tty = io::stderr().is_terminal();
    let ran = refresh::run(scope, |done, total| {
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
    let mut max_age = cache::TTL;
    let mut name: Option<&str> = None;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-f" | "--force" => force = true,
            "-q" | "--quiet" => quiet = true,
            "--older-than" => {
                max_age = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|&s: &i64| s >= 0)
                    .ok_or("--older-than 需要一个秒数，例如 --older-than 1800")?;
            }
            s if s.starts_with('-') => return Err(format!("未知参数 {s}")),
            s => {
                if name.replace(s).is_some() {
                    return Err("只能指定一个账号名".into());
                }
            }
        }
    }
    let only = match name {
        Some(q) => {
            let accounts = store::load(&store::path()?)?;
            Some(accounts[find(&accounts, q)?].account.clone())
        }
        None => None,
    };
    let scope = refresh::Scope { force, only: only.as_deref(), max_age };
    if quiet {
        // Background mode (started by the picker or the Magpie plugin): never wait, never print.
        refresh::run(&scope, |_, _| {})?;
        return Ok(0);
    }
    match refresh_with_progress(&scope)? {
        Some(0) => eprintln!(
            "没有需要查询的账号：额度数据都在 {} 分钟内（强制刷新用 --force），或账号已用满、还没到重置时间",
            max_age / 60
        ),
        Some(n) => eprintln!("✓ 已刷新 {n} 个账号的额度"),
        None => eprintln!("✓ 已等待另一个正在进行的额度查询完成"),
    }
    Ok(0)
}

fn cmd_continue(rest: &[String]) -> Result<i32, String> {
    let (mut list, mut yes, mut json) = (false, false, false);
    let mut panes: Vec<&str> = Vec::new();
    let mut name: Option<&str> = None;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--list" => list = true,
            "-y" | "--yes" => yes = true,
            "--json" => json = true,
            "--pane" => panes.push(it.next().ok_or("--pane 需要一个会话编号，例如 --pane hc:t3")?),
            s if s.starts_with('-') => return Err(format!("未知参数 {s}")),
            s => {
                if name.replace(s).is_some() {
                    return Err("只能指定一个账号名".into());
                }
            }
        }
    }
    if json && !(list || yes) {
        return Err("--json 要和 --list 或 -y 一起用".into());
    }
    let accounts = store::load(&store::path()?)?;
    if accounts.is_empty() {
        return Err(no_accounts());
    }

    let own = chats::own_pane();
    let known = chats::list()?;
    let picked: Vec<chats::Chat> = if panes.is_empty() {
        known.into_iter().filter(|c| c.limit.is_some() && !c.busy() && Some(&c.pane) != own.as_ref()).collect()
    } else {
        let find = |p: &str| {
            let c = known.iter().find(|c| c.pane == p).ok_or_else(|| {
                format!("ccs 没有 {p} 的记录：它不是打开的 Claude 会话，或者还没有通过状态栏告诉 ccs 它用的账号")
            })?;
            if c.busy() {
                return Err(format!("{p} 正在工作或已断开，没有处理"));
            }
            if Some(p) == own.as_deref() {
                return Err(format!("{p} 就是当前会话，不能由它自己重启"));
            }
            Ok(c.clone())
        };
        panes.iter().map(|p| find(p)).collect::<Result<_, String>>()?
    };

    if list && json {
        let rows: Vec<_> = picked
            .iter()
            .map(|c| serde_json::json!({ "pane": c.pane, "title": c.title, "account": c.account, "resets_at": c.limit.filter(|&t| t > 0) }))
            .collect();
        let v = serde_json::json!({ "version": 1, "chats": rows });
        writeln!(io::stdout().lock(), "{v:#}").map_err(|e| format!("输出失败: {e}"))?;
        return Ok(0);
    }
    if picked.is_empty() {
        eprintln!("没有因额度用完停下的 Claude 会话（只看 3 天内、已经通过状态栏让 ccs 知道的 Alma 会话）");
        return Ok(if list { 0 } else { 1 });
    }
    if !json {
        for c in &picked {
            eprintln!("  {}  {}（{}）", fmt::pad(&c.pane, 8), fmt::fit(&c.title, 60), c.account);
        }
    }
    if list {
        return Ok(0);
    }

    let idx = match name {
        Some(q) => find(&accounts, q)?,
        None if yes => return Err("用 -y 时要写明账号名".into()),
        None => match ui::pick(&accounts, &[], current_index(&accounts))? {
            Some(i) => i,
            None => return Ok(1),
        },
    };
    let a = &accounts[idx];
    let now = fmt::now_secs();
    let entries = cache::load();
    if let Some(why) = unusable(a, &entries, fmt::today()) {
        return Err(format!("{} 的{why}，没有切换", a.account));
    }
    if let Some(t) = cache::lookup(&entries, a).and_then(|e| cache::blocked_until(e, now)) {
        return Err(format!(
            "{} 也已用满，{} 后恢复，没有切换（如果数据不对，先运行 ccs refresh {} --force）",
            a.account,
            fmt::countdown(t - now),
            a.account
        ));
    }
    if !yes {
        if !io::stdin().is_terminal() {
            return Err("非交互环境下请加 -y".into());
        }
        let ask = format!("切换到 {}，并重启以上 {} 个会话继续？会话里还在跑的后台任务会中断 [y/N] ", a.account, picked.len());
        if !confirm(&ask)? {
            return Ok(1);
        }
    }

    if !cache::save_last(&a.account) {
        return Err("无法写入 ~/.cache/ccs/last，没有切换".into());
    }
    let mut results = Vec::new();
    let mut failed = false;
    chats::carry_on(&picked, &a.account, |c, r| {
        let error = r.err();
        failed |= error.is_some();
        if !json {
            match &error {
                None => eprintln!("✓ {}  {} 已继续", c.pane, fmt::fit(&c.title, 60)),
                Some(e) => eprintln!("✗ {}  {}\n    {e}", c.pane, fmt::fit(&c.title, 60)),
            }
        }
        results.push(serde_json::json!({ "pane": c.pane, "title": c.title, "ok": error.is_none(), "error": error }));
    });
    if json {
        let v = serde_json::json!({ "version": 1, "account": a.account, "chats": results });
        writeln!(io::stdout().lock(), "{v:#}").map_err(|e| format!("输出失败: {e}"))?;
        return Ok(0);
    }
    Ok(if failed { 1 } else { 0 })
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

fn cmd_statusline(rest: &[String]) -> Result<i32, String> {
    match rest {
        [] if io::stdin().is_terminal() => {
            Err("这个命令由 Claude Code 的 statusLine 调用。要把它加进 statusLine，请运行 ccs statusline --install".into())
        }
        [] => {
            statusline::run();
            Ok(0)
        }
        [a] if a == "--install" => statusline::install(&claude_settings_path()?, &self_command()?),
        _ => Err("用法: ccs statusline [--install]".into()),
    }
}

fn cmd_init(rest: &[String]) -> Result<i32, String> {
    match rest.first().map(String::as_str).unwrap_or(detect_shell()) {
        "zsh" | "bash" => {
            print!("{}", init_script(&self_command()?));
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
         请运行 ccs setup 然后重开终端；或者自己把下面这行加到 ~/.{sh}rc，然后重开终端（或执行 source ~/.{sh}rc）:\n\n    \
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

    #[test]
    fn json_list_has_no_secrets() {
        let mut a = acct("work@a.com");
        a.expires = Some("2027-06-01".into());
        let b = acct("b@b.com");
        let now = 1_000_000;
        let mut entries = cache::Cache::new();
        let full = cache::Window { utilization: 1.0, resets_at: now + 600, status: None };
        let data = probe::Data { five_hour: Some(full), seven_day: None, status: None, resets_at: None };
        cache::record(&mut entries, &a, &probe::Outcome::Ok(data), now - 5);

        let v = list_json(&[a.clone(), b], &entries, Some("work@a.com"), now, fmt::parse_date("2027-06-01").unwrap());
        let text = serde_json::Value::from(v.clone()).to_string();
        assert!(!text.contains("sk-ant-") && !text.contains(&cache::fingerprint(&a.token)));
        let one = &v[0];
        assert_eq!(one["name"], "work@a.com");
        assert_eq!(one["default"], true);
        assert_eq!(one["expires"], "2027-06-01");
        assert_eq!(one["expired"], false); // still good on its last day
        assert_eq!(one["five_hour"]["resets_at"], now + 600);
        assert_eq!(one["blocked_until"], now + 600);
        let two = &v[1];
        assert_eq!(two["default"], false);
        assert!(two["checked_at"].is_null() && two["five_hour"].is_null());
    }

    #[test]
    fn init_calls_ccs_by_name_or_path() {
        let by_name = init_script("ccs");
        assert!(by_name.contains(r#"__ccs_bin() { command ccs "$@"; }"#) && !by_name.contains("CCS_BIN_CALL"));
        assert!(init_script("'/a b/ccs'").contains(r#"__ccs_bin() { '/a b/ccs' "$@"; }"#));
    }

    #[test]
    fn unusable_accounts_are_not_defaults() {
        let mut a = acct("a@a.com");
        let day = fmt::parse_date("2027-06-01").unwrap();
        let mut entries = cache::Cache::new();
        assert_eq!(unusable(&a, &entries, day), None);
        a.expires = Some("2027-06-01".into());
        assert_eq!(unusable(&a, &entries, day), None);
        assert!(unusable(&a, &entries, day + 1).unwrap().contains("2027-06-01"));
        cache::record(&mut entries, &a, &probe::Outcome::Auth("401".into()), 1);
        assert!(unusable(&a, &entries, day).is_some());
    }
}
