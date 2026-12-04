# ccs

在命令行里切换 Claude Code 账号。账号保存为 `claude setup-token` 生成的 token；选中一个账号后，`ccs` 会在**当前终端**里设置 `CLAUDE_CODE_OAUTH_TOKEN`，并在列表里显示每个账号的 5 小时和每周额度，以及 token 的到期日。

```
 选择 Claude 账号   ↑↓ 选择 · Enter 确认 · 1-9 直选 · r 刷新额度 · q 取消
❯ ● a@email.com    5h ━━────  32% ↻ 2h13m  · week ━─────  12% ↻ 4d03h  · 到期 2027-12-03
    b@email.com    5h ──────   0% ↻ 4h59m  · week ──────   3% ↻ 6d11h  · 到期 2027-06-01
```

## 安装

```sh
cargo install --path .
echo 'eval "$(ccs init zsh)"' >> ~/.zshrc   # bash: ccs init bash >> ~/.bashrc
source ~/.zshrc
```

## 使用

```sh
claude setup-token          # 每个账号做一次，复制最后输出的 token
ccs add a@email.com         # 粘贴 token（输入不显示），会先验证再保存
ccs                         # 选择账号，当前终端立即生效
claude                      # 用选中的账号
```

| 命令 | 作用 |
|---|---|
| `ccs` | 弹出列表选择账号 |
| `ccs use <名字>` | 直接切换（名字只写开头也行，只要不重复） |
| `ccs add <名字> [--expires YYYY-MM-DD] [--no-check] [-f]` | 添加或覆盖账号 |
| `ccs rm <名字> [-y]` | 删除账号 |
| `ccs ls [-r]` | 列出账号和额度 |
| `ccs refresh [--force]` | 查询额度 |
| `ccs probe <名字>` | 调试：显示 Claude Code 返回的原始额度数据 |

## 工作方式

- **切换**：子进程改不了父 shell 的环境变量，所以 `ccs` 是一个 shell 函数。二进制把界面画在 `/dev/tty` 上，选中后只往 stdout 输出 `名字<TAB>token`，函数再 `export`。取消时什么都不改。
- **额度**：setup-token 生成的 token 只能用来调模型，查不了账号接口。所以 ccs 让 Claude Code 自己发一次最小的请求（`claude -p`，haiku，不带工具），然后读它输出的 `rate_limit_event`。查询在一个后台 `ccs refresh` 进程里跑，结果缓存 5 分钟，列表马上就能用，不用等查询结束。每次查询都是一次真实请求，会用掉极少的额度；如果账号的 5 小时窗口还没开始，查一次会让它开始计时。缓存显示已用满、还没到重置时间的账号不会被自动查询，列表里显示“已用满，X 后恢复”，到了重置时间自动恢复；按 `r`、`ccs ls -r` 或 `--force` 时照常查询。
- **新终端**：每次切换都会记下账号名（`~/.cache/ccs/last`，不含 token）。新开的终端如果还没有设置 `CLAUDE_CODE_OAUTH_TOKEN`，会静默沿用这个账号；这一步不查额度、不输出任何内容。账号已删除、token 已过期或已知无效时不会沿用。已经打开的终端不受影响。
- **到期**：token 本身不带到期时间。`ccs add` 会记下添加日期，到期日 = 添加日 + 365 天，也可以用 `--expires` 手动指定。

## 文件

`~/.config/ccs/accounts.json`（权限 600，可以手动编辑，`CCS_CONFIG` 可以改路径）：

```json
[
  { "account": "a@email.com", "token": "sk-ant-oat01-...", "created": "2026-12-03" },
  { "account": "b@email.com", "token": "sk-ant-oat01-...", "expires": "2027-06-01" }
]
```

额度缓存在 `~/.cache/ccs/usage.json`，里面不含 token。
