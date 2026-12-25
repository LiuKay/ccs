import { expect, test } from 'bun:test';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { type Account, accountItems, ccsBin, childEnv, reasonOf, summary } from './lib';
import { activate } from './main';

const NOW = 1_800_000_000;
const acct = (name: string, over: Partial<Account> = {}): Account => ({
    name, default: false, expired: false, invalid: false, blocked_until: null,
    five_hour: { utilization: 0.325, resets_at: NOW + 60 }, seven_day: { utilization: 0.9, resets_at: NOW - 1 }, ...over,
});

test('only accounts that can take over are offered, in their own order', () => {
    const items = accountItems(
        [acct('full', { blocked_until: NOW + 5 }), acct('b', { default: true }), acct('old', { expired: true }), acct('bad', { invalid: true }), acct('a', { five_hour: null, blocked_until: NOW - 5 })],
        NOW
    );
    expect(items.map((i) => i.value)).toEqual(['b', 'a']);
    expect(items[0].description).toBe('5 小时剩 67% · 每周剩 100% · 当前选中');
    expect(items[1].description).toStartWith('5 小时剩 未知');
});

test('results name what failed', () => {
    const r = (ok: boolean) => ({ pane: 'hc:t1', title: 'T', ok, error: ok ? null : 'why' });
    expect(summary('a', [r(true), r(true)])).toEqual({ ok: true, text: '已切换到 a，2 个会话已继续' });
    const bad = summary('a', [r(true), r(false)]);
    expect(bad.ok).toBe(false);
    expect(bad.text).toContain('T：why');
});

test('ccs gets no sign-in, and its errors show no token', () => {
    const env = childEnv({ PATH: '/x', HOME: '/h', ALMA_PORT: '1', CLAUDE_CODE_OAUTH_TOKEN: 't', ANTHROPIC_API_KEY: 'k', CCS_ACCOUNT: 'a', HC_TERMINAL_ID: 't1' }, '/h');
    expect(Object.keys(env).sort()).toEqual(['ALMA_PORT', 'HOME', 'PATH']);
    expect(reasonOf('ccs: 警告\nccs: 坏了 sk-ant-oat01-abc')).toBe('坏了 sk-ant-…');
    expect(reasonOf('ccs: 未知命令 "continue"')).toContain('版本太旧');
});

test('which ccs runs', () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'ccs-alma-test-'));
    try {
        expect(() => ccsBin({}, home)).toThrow();
        for (const p of ['.local/share/ccs/bin/ccs', '.cargo/bin/ccs']) {
            fs.mkdirSync(path.dirname(path.join(home, p)), { recursive: true });
            fs.writeFileSync(path.join(home, p), '');
            expect(ccsBin({}, home)).toBe(path.join(home, p));
        }
    } finally {
        fs.rmSync(home, { recursive: true });
    }
});

test('it registers one command and one button, and cleans up', async () => {
    const manifest = JSON.parse(fs.readFileSync(path.join(import.meta.dir, 'manifest.json'), 'utf8'));
    let gone = 0;
    const item: any = { show() {}, dispose: () => gone++ };
    const commands: string[] = [];
    const plugin = await activate({
        id: manifest.id,
        ui: { createStatusBarItem: () => item },
        commands: { register: (id: string) => (commands.push(id), { dispose: () => gone++ }) },
    });
    expect(commands).toEqual(manifest.contributes.commands.map((c: any) => c.id));
    expect(item.command).toBe('ccs-continue.continue');
    plugin.dispose();
    expect(gone).toBe(2);
});
