import { expect, test } from "bun:test"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { cardOf, ccsBin, childEnv, decide, isDue, nameError, ourLogins, reasonOf, redact, tokenError } from "./lib.mjs"

const NOW = 1_800_000_000
const acct = (over = {}) => ({
  name: "a@x.com", default: false, expires: "2027-06-01", expired: false, invalid: false, error: null,
  checked_at: NOW - 60, ok_at: NOW - 60, blocked_until: null,
  five_hour: { utilization: 0.32, resets_at: NOW + 600 }, seven_day: { utilization: 0.12, resets_at: NOW + 86400 },
  ...over,
})

test("queries: 30 minutes in use, 6 hours otherwise, never while used up", () => {
  expect(isDue(acct(), NOW)).toBe(false)
  expect(isDue(acct({ checked_at: null }), NOW)).toBe(true)
  expect(isDue(acct({ checked_at: NOW - 1800 }), NOW)).toBe(false)
  expect(isDue(acct({ checked_at: NOW - 1800, default: true }), NOW)).toBe(true)
  expect(isDue(acct({ checked_at: NOW - 1799, default: true }), NOW)).toBe(false)
  expect(isDue(acct({ checked_at: NOW - 6 * 3600 }), NOW)).toBe(true)
  expect(isDue(acct({ checked_at: NOW - 99999, blocked_until: NOW + 1 }), NOW)).toBe(false)
  expect(isDue(acct({ checked_at: null, expired: true }), NOW)).toBe(false)
  // reset since it was seen used up
  expect(isDue(acct({ five_hour: { utilization: 1, resets_at: NOW - 5 } }), NOW)).toBe(true)
})

test("card: windows, expiry and problems", () => {
  const card = cardOf(acct(), NOW)
  expect(card.windows).toEqual([
    { name: "5 hours", span: 18000, used: 32, resetsAt: NOW + 600 },
    { name: "7 days", span: 604800, used: 12, resetsAt: NOW + 86400 },
  ])
  expect(card.renew).toBe("off")
  expect(card.error).toBeUndefined()
  expect(cardOf(acct({ five_hour: { utilization: 0.9, resets_at: NOW - 1 } }), NOW).windows[0]).toEqual({ name: "5 hours", span: 18000, used: 0 })
  expect(cardOf(acct({ error: "offline" }), NOW).error).toBeUndefined() // older data still shows
  expect(cardOf(acct({ ok_at: null, error: "offline" }), NOW)).toMatchObject({ error: "offline", signIn: "kept" })
  expect(cardOf(acct({ invalid: true }), NOW).signIn).toBe("expired")
  expect(cardOf(acct({ expired: true }), NOW).signIn).toBe("expired")
  expect(cardOf(undefined, NOW).signIn).toBe("expired")
})

test("logins.json: only our names come out", () => {
  const text = JSON.stringify([
    { agent: "codex", user: "z@x.com", first: true, auth: { secret: "s3cret" } },
    { agent: "plugin:ccs", user: "a", home: "ccs", auth: null },
    { agent: "plugin:ccs", user: "b", home: "ccs#1", first: true, auth: null },
    { agent: "plugin:ccs", user: "gone", hidden: "x" },
  ])
  expect(ourLogins(text)).toEqual({ names: ["a", "b"], first: "b" })
  expect(ourLogins("{")).toBeNull()
  expect(ourLogins("{}")).toBeNull()
})

test("sync: only a pick by the user changes ccs", () => {
  const names = ["a", "b", "c"]
  const prev = { names, first: "a", last: "a" }
  expect(decide(prev, prev)).toBeNull()
  expect(decide(prev, { names, first: "b", last: "a" })).toEqual({ to: "ccs", name: "b" }) // picked in Magpie
  expect(decide(prev, { names, first: "a", last: "c" })).toEqual({ to: "magpie", name: "c" }) // picked in a terminal
  // never compared before: ccs is right
  expect(decide(null, { names, first: "b", last: "a" })).toEqual({ to: "magpie", name: "a" })
  expect(decide(null, { names, first: null, last: null })).toBeNull()
  // the first one removed in Magpie, which moves on to the next by itself
  expect(decide(prev, { names: ["b", "c"], first: "b", last: "a" })).toBeNull()
  // another one removed
  expect(decide(prev, { names: ["a", "c"], first: "a", last: "a" })).toBeNull()
  // one added, and made first by Magpie
  expect(decide(prev, { names: [...names, "d"], first: "d", last: "a" })).toEqual({ to: "magpie", name: "a" })
  // ccs's account isn't in Magpie
  expect(decide(prev, { names, first: "a", last: "z" })).toBeNull()
})

test("tokens never reach a message or a child's environment", () => {
  expect(redact("bad sk-ant-oat01-Ab_c-9 token")).toBe("bad sk-ant-… token")
  expect(reasonOf("正在验证…\nccs: token 无效，没有保存。\n  sk-ant-oat01-zzz")).toBe("token 无效，没有保存。\n  sk-ant-…")
  const env = childEnv({ HOME: "/h", PATH: "/bin", ANTHROPIC_API_KEY: "k", CLAUDE_CODE_OAUTH_TOKEN: "t", MAGPIE_KEY: "m", MAGPIE_HTTPS_PROXY: "http://127.0.0.1:1", CCS_ACCOUNT: "a" })
  expect(Object.keys(env).sort()).toEqual(["HOME", "HTTPS_PROXY", "PATH"])
  expect(env.PATH.split(":")[0]).toBe("/bin")
})

test("the form's checks", () => {
  expect(nameError("a@email.com")).toBeUndefined()
  expect(nameError("工作号")).toBeUndefined()
  for (const bad of ["", " a", "-a", "a\tb", "x".repeat(65)]) expect(nameError(bad)).toBeString()
  expect(tokenError("sk-ant-oat01-AbC_dEf-1234567890\n")).toBeUndefined()
  for (const bad of ["", "sk-ant-", "sk-ant-oat01-abc def1234567890"]) expect(tokenError(bad)).toBeString()
})

test("which ccs runs", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ccs-plugin-test-"))
  const places = { installed: path.join(dir, "installed"), kept: path.join(dir, "share/ccs"), bundled: path.join(dir, "bundled") }
  try {
    expect(() => ccsBin(places)).toThrow()
    // the bundled one runs from its copy, which follows the plugin's version
    for (const version of ["one", "two"]) {
      fs.writeFileSync(places.bundled, version)
      expect(ccsBin(places)).toBe(places.kept)
      expect(fs.readFileSync(places.kept, "utf8")).toBe(version)
      expect(fs.statSync(places.kept).mode & 0o777).toBe(0o755)
    }
    expect(fs.readdirSync(path.dirname(places.kept))).toEqual(["ccs"])
    // still there without the plugin's
    fs.rmSync(places.bundled)
    expect(ccsBin(places)).toBe(places.kept)
    // the user's own comes first
    fs.writeFileSync(places.installed, "")
    expect(ccsBin(places)).toBe(places.installed)
  } finally {
    fs.rmSync(dir, { recursive: true })
  }
})

test("the plugin: no models, no relayed requests", async () => {
  process.env.CCS_MAGPIE_CHILD = "1" // no watching, no syncing
  const entry = await import("./index.mjs")
  expect(Object.keys(entry)).toEqual(["CcsPlugin"])
  const hooks = await entry.CcsPlugin({})
  const config = {}
  await hooks.config(config)
  expect(config.provider.ccs.models).toEqual({})
  expect(hooks.auth.methods.map((m) => [m.type, m.keyless])).toEqual([["api", true], ["api", true]])
  const { fetch } = await hooks.auth.loader()
  expect(fetch("https://example.com")).rejects.toThrow()
  expect(hooks.auth.action(null, null, { id: "other" })).rejects.toThrow()
  // refused before ccs is ever run
  expect(await hooks.auth.methods[1].authorize({ name: "-x", token: "sk-ant-oat01-AbC_dEf-1234567890" })).toMatchObject({ type: "failed" })
})
