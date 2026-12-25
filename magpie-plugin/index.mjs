// ccs for Magpie: the quota of the Claude Code accounts kept in ccs, and which one
// terminals use.
//
// Usage only, on purpose. Tokens stay in ccs and are only ever used by Claude Code itself: this
// plugin offers no models, relays no requests, makes no network calls, keeps nothing but account
// names in Magpie, and switches accounts only when the user picks one.
//
// Magpie treats every export of this file as a plugin, so there is just the one.
import fs from "node:fs"
import path from "node:path"
import {
  PROVIDER, cacheDir, cardOf, ccs, ccsList, ccsState, childEnv, decide, isDue, magpieDir, maxAge,
  nameError, ourLogins, redact, run, tokenError,
} from "./lib.mjs"

// Magpie gives a usage read 20 seconds; a query can take longer, and finishes on its own.
const WAIT_FOR_QUERY = 12_000
const RETRY_AFTER = 5 * 60_000

const nowSecs = () => Math.floor(Date.now() / 1000)
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const SETUP = {
  id: "enable-terminals",
  label: "Enable switching in terminals",
  labels: { zh: "启用终端切换" },
  confirm:
    "This adds a line to ~/.zshrc, so terminals use the account picked here, and lets ccs read the quota from Claude Code's status line command in its settings.json. Both files are backed up first.",
  confirms: {
    zh: "将在 ~/.zshrc 末尾加入一行，让终端使用这里选择的账号；并在 Claude Code 的 settings.json 里，让状态栏命令把额度告诉 ccs。两个文件都会先备份。",
  },
}

const nameOf = (auth) => auth?.metadata?.email ?? ""

export async function CcsPlugin({ client, magpie } = {}) {
  // Errors only, and never an account name or a token.
  const log = (message) => {
    try {
      client?.app?.log?.({ body: { service: PROVIDER, level: "error", message: redact(message) } })
    } catch {}
  }

  const logins = path.join(magpieDir(), "logins.json")
  const readLogins = () => {
    try {
      return ourLogins(fs.readFileSync(logins, "utf8"))
    } catch {
      return null
    }
  }

  // ---- queries: one at a time, each at most once at a time per account ----

  let queue = Promise.resolve()
  const querying = new Map()
  const retryAt = new Map()

  function query(acct) {
    const { name } = acct
    if (querying.has(name)) return querying.get(name)
    if ((retryAt.get(name) ?? 0) > Date.now()) return Promise.resolve()
    const job = queue.then(async () => {
      try {
        await ccs(["refresh", "--quiet", "--older-than", String(maxAge(acct)), name])
        retryAt.delete(name)
      } catch (e) {
        retryAt.set(name, Date.now() + RETRY_AFTER)
        log(`quota query failed: ${e.message}`)
      } finally {
        querying.delete(name)
      }
    })
    queue = job
    querying.set(name, job)
    return job
  }

  // ---- keeping Magpie's first account and ccs's default the same ----

  // Remembered on disk, so a pick made while this host wasn't running is still seen as one.
  const stateFile = path.join(cacheDir(), "magpie.json")
  const loadState = () => {
    try {
      const s = JSON.parse(fs.readFileSync(stateFile, "utf8"))
      return Array.isArray(s?.names) ? s : null
    } catch {
      return null
    }
  }
  const saveState = (s) => {
    const text = JSON.stringify(s)
    if (text === JSON.stringify(loadState())) return
    fs.mkdirSync(path.dirname(stateFile), { recursive: true, mode: 0o700 })
    const tmp = `${stateFile}.tmp${process.pid}`
    fs.writeFileSync(tmp, text, { mode: 0o600 })
    fs.renameSync(tmp, stateFile)
  }

  async function setMagpieFirst(name) {
    if (!process.env.MAGPIE_EXE) throw new Error("this Magpie doesn't say where its command is")
    // That command loads the plugins too: the mark keeps the copy there from syncing back.
    const env = { ...childEnv(), CCS_MAGPIE_CHILD: "1" }
    const r = await run(process.env.MAGPIE_EXE, ["accounts", "switch", PROVIDER, name], { env, timeout: 45_000 })
    if (r.code !== 0) throw new Error(`magpie accounts switch exited with ${r.code}`)
    // Taken on trust, an unchanged first account would next look like the user picking it.
    if (readLogins()?.first !== name) throw new Error("magpie accounts switch changed nothing")
  }
  let gaveUp = "" // the change that failed last: not tried again until something else changes

  async function syncOnce() {
    const ours = readLogins()
    if (!ours) return
    const last = (await ccsList()).find((a) => a.default)?.name ?? null
    const seen = { ...ours, last }
    let act = decide(loadState(), seen)
    if (act?.to === "ccs") {
      try {
        await ccs(["default", act.name], { timeout: 10_000 })
        seen.last = act.name
        act = null
      } catch (e) {
        // expired or refused: put Magpie's pick back to the account really in use
        log(`switch failed: ${e.message}`)
        act = last && ours.names.includes(last) ? { to: "magpie", name: last } : null
      }
    }
    const change = act && JSON.stringify([act.name, seen.first])
    if (change && change !== gaveUp) {
      try {
        await setMagpieFirst(act.name)
        seen.first = act.name
        gaveUp = ""
      } catch (e) {
        gaveUp = change
        log(`could not update Magpie's first account: ${e.message}`)
      }
    }
    saveState(seen)
  }

  let syncing = null
  let again = false
  function sync() {
    if (process.env.CCS_MAGPIE_CHILD) return
    again = true
    syncing ??= (async () => {
      while (again) {
        again = false
        await syncOnce().catch((e) => log(`sync failed: ${e.message}`))
      }
      syncing = null
    })()
  }

  // A pick in Magpie rewrites logins.json and `ccs` in a terminal rewrites last; Magpie tells a
  // plugin of neither. Each usage read compares them too, should a watch miss one.
  function watch(file) {
    let timer
    try {
      const w = fs.watch(path.dirname(file), { persistent: false }, (_event, changed) => {
        if (changed && changed !== path.basename(file)) return
        clearTimeout(timer)
        timer = setTimeout(sync, 200)
      })
      w.on("error", () => w.close())
    } catch {} // no such folder yet
  }
  if (!process.env.CCS_MAGPIE_CHILD) {
    watch(logins)
    watch(path.join(cacheDir(), "last"))
  }

  // ---- what Magpie is given ----

  const added = (name) => ({ type: "success", key: `ccs:${name}`, metadata: { email: name } })
  const failed = (e) => ({ type: "failed", error: redact(e.message) })

  const addToken = {
    type: "api",
    label: "Paste a new setup token",
    labels: { zh: "粘贴新的 setup token" },
    keyless: true, // the questions below ask for everything
    prompts: [
      { type: "text", key: "name", message: "Account name (as shown in ccs)", messages: { zh: "账号名（ccs 里显示的名字）" }, placeholder: "a@email.com", validate: nameError },
      { type: "password", key: "token", message: "Token printed by claude setup-token", messages: { zh: "claude setup-token 输出的 token（只保存到 ccs）" }, placeholder: "sk-ant-oat01-…", validate: tokenError },
    ],
    async authorize(inputs, { signal } = {}) {
      const name = inputs?.name ?? ""
      const problem = nameError(name) ?? tokenError(inputs?.token)
      if (problem) return { type: "failed", error: problem }
      try {
        // ccs has Claude Code check the token before keeping it.
        await ccs(["add", name], { input: `${inputs.token.trim()}\n`, signal })
        return added(name)
      } catch (e) {
        return failed(e)
      }
    },
  }

  const importAccount = {
    type: "api",
    label: "Import an account already in ccs",
    labels: { zh: "导入 ccs 已有账号" },
    keyless: true,
    async ask(inputs) {
      if (inputs?.name) return null
      const all = await ccsList()
      if (!all.length) throw new Error("ccs 里还没有账号，请选择“粘贴新的 setup token”")
      const have = new Set(readLogins()?.names)
      const options = all.filter((a) => !have.has(a.name)).map((a) => ({ label: a.name, value: a.name, hint: a.expires ? `到期 ${a.expires}` : "" }))
      if (!options.length) throw new Error("ccs 里的账号都已经在这里了")
      return { type: "select", key: "name", message: "Which account?", messages: { zh: "选择要导入的账号" }, placeholder: "", options }
    },
    async authorize(inputs) {
      try {
        if (!(await ccsList()).some((a) => a.name === inputs?.name)) throw new Error("ccs 里没有这个账号")
        return added(inputs.name)
      } catch (e) {
        return failed(e)
      }
    },
  }

  return {
    async config(config) {
      config.provider ??= {}
      config.provider[PROVIDER] = { ...config.provider[PROVIDER], name: "Claude Code (ccs)", npm: "@ai-sdk/openai-compatible", models: {} }
    },
    auth: {
      provider: PROVIDER,
      methods: [importAccount, addToken],
      async loader() {
        return {
          async fetch() {
            throw new Error("ccs 账号只用于查看额度，不能通过 Magpie 发送请求")
          },
        }
      },
      async usage(getAuth) {
        const name = nameOf(await getAuth())
        sync()
        let ready
        const read = async () => {
          const state = await ccsState()
          ready = state.shell_ready
          return state.accounts.find((a) => a.name === name)
        }
        let acct = await read()
        if (acct && isDue(acct, nowSecs())) {
          await Promise.race([query(acct), sleep(WAIT_FOR_QUERY)])
          acct = await read()
        }
        const card = cardOf(acct, nowSecs())
        return ready === false && magpie?.cardActions ? { ...card, actions: [SETUP] } : card
      },
      // Runs only when the user clicks the button and agrees to what it says.
      async action(_getAuth, _provider, { id } = {}) {
        if (id !== SETUP.id) throw new Error("未知操作")
        return { message: (await ccs(["setup"], { timeout: 15_000 })).trim() }
      },
    },
  }
}
