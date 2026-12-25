// The parts of the plugin that don't touch Magpie: what a card shows, when an account is
// queried, which side of a switch wins, and running the ccs command.
import { spawn } from "node:child_process"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { fileURLToPath } from "node:url"

export const PROVIDER = "ccs"

// How old an account's data may be before ccs is asked to query it (seconds). The account in
// use is normally kept fresh by Claude Code's status line and rarely gets this old.
export const MAX_AGE_CURRENT = 30 * 60
export const MAX_AGE_OTHER = 6 * 60 * 60

export const maxAge = (acct) => (acct.default ? MAX_AGE_CURRENT : MAX_AGE_OTHER)

/** Whether to ask ccs for a query. ccs checks again under its own lock; this only saves the call. */
export function isDue(acct, now) {
  if (acct.expired || (acct.blocked_until ?? 0) > now) return false
  if (acct.checked_at == null || now - acct.checked_at >= maxAge(acct)) return true
  // used up when last checked, and reset since
  return [acct.five_hour, acct.seven_day].some((w) => w && w.utilization >= 1 && w.resets_at > acct.checked_at && w.resets_at <= now)
}

const WINDOWS = [
  ["five_hour", "5 hours", 5 * 3600],
  ["seven_day", "7 days", 7 * 86400],
]

/** An account of `ccs ls --json` as Magpie's usage card. */
export function cardOf(acct, now) {
  if (!acct) return { windows: [], signIn: "expired", error: "ccs 里已经没有这个账号了，请在这里移除它" }
  const again = `请运行 claude setup-token，再用 ccs add ${acct.name} -f 更新`
  if (acct.expired) return { windows: [], signIn: "expired", error: `token 已于 ${acct.expires} 到期，${again}` }
  if (acct.invalid) return { windows: [], signIn: "expired", error: `token 已失效，${again}` }
  if (acct.ok_at == null) {
    return { windows: [], signIn: "kept", error: acct.error ? redact(acct.error) : "正在查询额度，稍后会自动显示" }
  }
  const windows = []
  for (const [key, name, span] of WINDOWS) {
    const w = acct[key]
    if (!w) continue
    // Past its reset the window is empty again until the account is next used.
    windows.push(w.resets_at > now ? { name, span, used: w.utilization * 100, resetsAt: w.resets_at } : { name, span, used: 0 })
  }
  return {
    windows,
    signIn: "renewed",
    ...(acct.expires ? { until: new Date(`${acct.expires}T23:59:59`).toISOString(), renew: "off" } : {}),
  }
}

/** Our accounts in Magpie's logins.json. Other providers' entries, which hold their sign-ins, are
 *  dropped here and go no further. */
export function ourLogins(text) {
  let all
  try {
    all = JSON.parse(text)
  } catch {
    return null
  }
  if (!Array.isArray(all)) return null
  const ours = all.filter((l) => l?.agent === `plugin:${PROVIDER}` && typeof l.user === "string" && !l.hidden)
  return { names: ours.map((l) => l.user), first: ours.find((l) => l.first === true)?.user ?? null }
}

/**
 * Magpie's first account and ccs's default are the same choice kept in two places. `prev` is how
 * both stood when they were last compared (null the first time). Returns the side to change.
 *
 * Only the user picking another account in Magpie may change ccs. Magpie also moves its first
 * account by itself when the first one is removed, and that must not switch anything.
 */
export function decide(prev, { names, first, last }) {
  const removed = prev?.names.some((n) => !names.includes(n))
  if (prev && first && first !== prev.first && first !== last && !removed && prev.names.includes(first)) {
    return { to: "ccs", name: first }
  }
  if (last && names.includes(last) && first !== last) return { to: "magpie", name: last }
  return null
}

/** Never let anything that looks like a token into a message. */
export const redact = (s) => String(s).replace(/sk-ant-[\w-]+/g, "sk-ant-…")

/** The reason in ccs's stderr: what follows its last "ccs: " prefix. */
export function reasonOf(stderr) {
  const text = redact(stderr).trim()
  const at = text.lastIndexOf("ccs: ")
  return (at < 0 ? text : text.slice(at + 5)).trim().slice(0, 400) || "ccs 执行失败"
}

export function nameError(v) {
  const s = v ?? ""
  if (!s.trim()) return "请填写账号名"
  if (s !== s.trim()) return "账号名首尾不能有空格"
  if (s.startsWith("-")) return "账号名不能以 - 开头"
  if (/\p{Cc}/u.test(s)) return "账号名不能包含控制字符"
  if ([...s].length > 64) return "账号名太长（最多 64 个字符）"
}

export function tokenError(v) {
  const s = (v ?? "").trim()
  if (!/^sk-ant-[\w-]{13,1017}$/.test(s)) return "请粘贴 claude setup-token 最后输出的完整 token（以 sk-ant- 开头）"
}

// ---- files and processes -------------------------------------------------------------------

const absolute = (p) => (p && path.isAbsolute(p) ? p : "")
const home = () => os.homedir()
export const cacheDir = (env = process.env) => path.join(absolute(env.XDG_CACHE_HOME) || path.join(home(), ".cache"), "ccs")
export const magpieDir = (env = process.env) => path.join(absolute(env.XDG_CONFIG_HOME) || path.join(home(), ".config"), "magpie")

// An app opened from the Dock doesn't have the shell's PATH.
const binDirs = () => [
  path.join(home(), ".cargo/bin"),
  path.join(home(), ".local/bin"),
  path.join(home(), ".claude/local"),
  path.join(home(), ".bun/bin"),
  "/opt/homebrew/bin",
  "/usr/local/bin",
]

/** Where ccs may be. PATH is not searched: other programs are called ccs too. */
export function ccsPlaces(env = process.env) {
  return {
    // installed by the user
    installed: env.CCS_BIN || path.join(home(), ".cargo/bin/ccs"),
    // this plugin's copy: shell startup files name it, so it can't be inside the plugin, whose
    // folder is replaced by an update
    kept: path.join(absolute(env.XDG_DATA_HOME) || path.join(home(), ".local/share"), "ccs/bin/ccs"),
    // what the plugin came with
    bundled: fileURLToPath(new URL(`./bin/ccs-${process.platform}`, import.meta.url)),
  }
}

/** Put the bundled ccs at `kept`, whole or not at all: a shell may be starting it right now. */
export function keepCopy({ kept, bundled }) {
  const data = fs.readFileSync(bundled)
  if (fs.existsSync(kept) && fs.readFileSync(kept).equals(data)) return
  fs.mkdirSync(path.dirname(kept), { recursive: true })
  const tmp = `${kept}.tmp${process.pid}`
  try {
    fs.writeFileSync(tmp, data, { mode: 0o755 })
    fs.renameSync(tmp, kept)
  } finally {
    fs.rmSync(tmp, { force: true })
  }
}

/** The ccs to run: the user's own, else the plugin's copy, brought up to date with the plugin. */
export function ccsBin(places = ccsPlaces()) {
  if (fs.existsSync(places.installed)) return places.installed
  if (fs.existsSync(places.bundled)) keepCopy(places)
  if (fs.existsSync(places.kept)) return places.kept
  throw new Error("这个插件没有自带适合本机的 ccs，请先自己安装 ccs")
}

const PROXY = /^(https?|all|no)_proxy$/i
const PASSED = /^(HOME|USER|LOGNAME|SHELL|ZDOTDIR|TMPDIR|LANG|LC_\w+|TZ|XDG_\w+|CLAUDE_CONFIG_DIR|CCS_CONFIG|CCS_CLAUDE|NODE_EXTRA_CA_CERTS|SSL_CERT_FILE|SSL_CERT_DIR)$/

/** What ccs gets of Magpie's environment: no keys of Magpie's or of any vendor's. Magpie hands a
 *  plugin the user's proxy settings under MAGPIE_ names; `claude` needs them under their own. */
export function childEnv(env = process.env) {
  const out = {}
  for (const [k, v] of Object.entries(env)) {
    if (PASSED.test(k) || PROXY.test(k)) out[k] = v
    else if (k.startsWith("MAGPIE_") && PROXY.test(k.slice(7))) out[k.slice(7)] = v
  }
  out.PATH = [...new Set([...(env.PATH ?? "").split(path.delimiter), ...binDirs()])].filter(Boolean).join(path.delimiter)
  return out
}

/** Run a program without a shell. `input` goes to its stdin: a token is never an argument, which
 *  other programs could see. */
export function run(file, args, { input = "", env = childEnv(), signal, timeout = 90_000 } = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(file, args, { env, signal, timeout, stdio: ["pipe", "pipe", "pipe"] })
    let stdout = ""
    let stderr = ""
    child.stdout.setEncoding("utf8").on("data", (d) => (stdout += d))
    child.stderr.setEncoding("utf8").on("data", (d) => (stderr += d))
    child.on("error", (e) => reject(new Error(redact(e.message))))
    child.on("close", (code) => resolve({ code, stdout, stderr }))
    child.stdin.on("error", () => {}) // it may exit without reading
    child.stdin.end(input)
  })
}

export async function ccs(args, opts = {}) {
  const r = await run(ccsBin(), args, opts)
  if (r.code !== 0) throw new Error(reasonOf(r.stderr))
  return r.stdout
}

/** { accounts, shell_ready }: shell_ready is false when a switch wouldn't reach terminals yet, and
 *  null when ccs can't tell. */
export async function ccsState() {
  const v = JSON.parse(await ccs(["ls", "--json"], { timeout: 10_000 }))
  if (v?.version !== 1 || !Array.isArray(v.accounts)) throw new Error("ccs 版本不匹配，请重新安装 ccs")
  return v
}

export const ccsList = async () => (await ccsState()).accounts
