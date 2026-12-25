// What the plugin shows and how it runs ccs. Nothing here touches Alma.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

type Window = { utilization: number; resets_at: number } | null;
export type Account = {
    name: string;
    default: boolean;
    expired: boolean;
    invalid: boolean;
    blocked_until: number | null;
    five_hour: Window;
    seven_day: Window;
};
export type Chat = { pane: string; title: string; account: string; resets_at: number | null };
export type Result = { pane: string; title: string; ok: boolean; error: string | null };

const left = (w: Window, now: number) => {
    if (!w) return '未知';
    return w.resets_at <= now ? '100%' : `${Math.max(0, Math.floor((1 - w.utilization) * 100))}%`;
};

/** Accounts that can take over now, in ccs's own order: the choice is the user's. */
export function accountItems(accounts: Account[], now: number) {
    return accounts
        .filter((a) => !a.expired && !a.invalid && !((a.blocked_until ?? 0) > now))
        .map((a) => ({
            label: a.name,
            description: `5 小时剩 ${left(a.five_hour, now)} · 每周剩 ${left(a.seven_day, now)}${a.default ? ' · 当前选中' : ''}`,
            value: a.name,
        }));
}

export const chatItems = (chats: Chat[]) =>
    chats.map((c) => ({ label: c.title || c.pane, description: `${c.account} 额度用完`, value: c.pane }));

export function summary(account: string, results: Result[]) {
    const bad = results.filter((r) => !r.ok);
    const good = results.length - bad.length;
    if (!bad.length) return { ok: true, text: `已切换到 ${account}，${good} 个会话已继续` };
    const why = bad.map((r) => `${r.title || r.pane}：${r.error ?? '未知原因'}`).join('\n');
    return { ok: false, text: `已切换到 ${account}，${good} 个会话已继续，${bad.length} 个没有成功：\n${why}` };
}

/** The user's own ccs, else the copy the Magpie plugin keeps. */
export function ccsBin(env: NodeJS.ProcessEnv = process.env, home = os.homedir()) {
    const data = env.XDG_DATA_HOME && path.isAbsolute(env.XDG_DATA_HOME) ? env.XDG_DATA_HOME : path.join(home, '.local/share');
    const places = [env.CCS_BIN, path.join(home, '.cargo/bin/ccs'), path.join(data, 'ccs/bin/ccs')];
    const found = places.find((p) => p && fs.existsSync(p));
    if (!found) throw new Error('找不到 ccs 命令，请先安装 ccs');
    return found;
}

/** Alma's environment without any sign-in, and without a chat ccs could take for its own. */
export function childEnv(env: NodeJS.ProcessEnv = process.env, home = os.homedir()) {
    const out: NodeJS.ProcessEnv = {};
    for (const [k, v] of Object.entries(env)) {
        if (!/^(ANTHROPIC_|CLAUDE_CODE_|CCS_ACCOUNT$|HC_|HERDR_)/.test(k)) out[k] = v;
    }
    out.PATH = [env.PATH, path.join(home, '.local/bin'), '/opt/homebrew/bin', '/usr/local/bin', '/usr/bin', '/bin'].filter(Boolean).join(':');
    return out;
}

/** Run ccs, without a shell, and give the JSON it prints. */
export function ccs(args: string[], timeout: number): Promise<any> {
    return new Promise((resolve, reject) => {
        const child = spawn(ccsBin(), args, { env: childEnv(), timeout, stdio: ['ignore', 'pipe', 'pipe'] });
        let stdout = '';
        let stderr = '';
        child.stdout.setEncoding('utf8').on('data', (d) => (stdout += d));
        child.stderr.setEncoding('utf8').on('data', (d) => (stderr += d));
        child.on('error', reject);
        child.on('close', (code) => {
            if (code !== 0) return reject(new Error(reasonOf(stderr)));
            try {
                resolve(JSON.parse(stdout));
            } catch {
                reject(new Error('ccs 版本不匹配，请重新安装 ccs'));
            }
        });
    });
}

export function reasonOf(stderr: string) {
    const text = stderr.replace(/sk-ant-[\w-]+/g, 'sk-ant-…').trim();
    const at = text.lastIndexOf('ccs: ');
    const why = (at < 0 ? text : text.slice(at + 5)).trim() || 'ccs 执行失败';
    return /未知命令/.test(why) ? 'ccs 版本太旧，请重新安装 ccs' : why.slice(0, 400);
}
