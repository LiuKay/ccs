// ccs for Alma: when a usage limit stops Claude Code chats, carry them on with another account.
//
// The click is the point: it runs only when the user asks, on the account and the chats they
// pick. It never watches for a limit, never chooses an account, and never sees a token; ccs does
// the work (`ccs continue`).
import { type Account, type Chat, accountItems, ccs, chatItems, summary } from './lib';

const ALL = '*';
const SOME = '?';
const icon =
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M4 8h13m-3-3 3 3-3 3M20 16H7m3 3-3-3 3-3"/></svg>';

export async function activate(context: any) {
    const { ui } = context;
    let busy = false;

    async function pickChats(chats: Chat[]): Promise<string[] | undefined> {
        if (chats.length === 1) return [chats[0].pane];
        const items = chatItems(chats);
        const picked = await ui.showQuickPick(
            [{ label: `全部 ${chats.length} 个会话`, value: ALL }, { label: '选择几个…', value: SOME }, ...items],
            { title: '继续哪些会话？' }
        );
        if (picked === ALL) return chats.map((c) => c.pane);
        if (picked !== SOME) return picked ? [picked] : undefined;
        const some = await ui.showQuickPick(items, { title: '勾选要继续的会话', canSelectMany: true });
        return some?.length ? some : undefined;
    }

    async function run() {
        const [{ chats }, { accounts }]: [{ chats: Chat[] }, { accounts: Account[] }] = await Promise.all([
            ccs(['continue', '--list', '--json'], 30_000),
            ccs(['ls', '--json'], 10_000),
        ]);
        if (!chats.length) return ui.showNotification('没有因额度用完停下的 Claude 会话', { type: 'info' });

        const choices = accountItems(accounts, Date.now() / 1000);
        if (!choices.length) return ui.showWarning('没有可用的账号：都已用满、到期或失效');
        const account = await ui.showQuickPick(choices, { title: '切换到哪个账号？' });
        if (!account) return;
        const panes = await pickChats(chats);
        if (!panes) return;

        const names = chats.filter((c) => panes.includes(c.pane)).map((c) => `· ${c.title || c.pane}`);
        const go = await ui.showConfirmDialog(
            `所有终端会切换到 ${account}，并重启下面的会话再发送“继续”。会话里还在跑的后台任务会中断。\n\n${names.join('\n')}`,
            { title: '切换账号并继续', confirmLabel: '切换并继续', cancelLabel: '取消' }
        );
        if (!go) return;

        const args = ['continue', account, '-y', '--json', ...panes.flatMap((p) => ['--pane', p])];
        const done = await ui.withProgress({ title: `正在切换到 ${account}，继续 ${panes.length} 个会话…` }, () =>
            ccs(args, 6 * 60_000 * Math.ceil(panes.length / 4))
        );
        const { ok, text } = summary(account, done.chats);
        ui.showNotification(text, ok ? { type: 'success' } : { type: 'warning', duration: 30_000 });
    }

    const command = context.commands.register('continue', {
        title: '切换账号并继续停下的 Claude 会话',
        handler: async () => {
            if (busy) return ui.showNotification('上一次切换还没有完成', { type: 'info' });
            busy = true;
            try {
                await run();
            } catch (e: any) {
                ui.showError(e?.message ?? String(e));
            } finally {
                busy = false;
            }
        },
    });

    const item = ui.createStatusBarItem({ id: 'continue', alignment: 'right', priority: 10 });
    item.icon = icon;
    item.text = '换账号继续';
    item.tooltip = '额度用完时，切换 ccs 账号并继续停下的 Claude 会话';
    item.command = `${context.id}.continue`;
    item.show();

    return {
        dispose() {
            item.dispose();
            command.dispose();
        },
    };
}
