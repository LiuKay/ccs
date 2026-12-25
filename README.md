# ccs

在命令行里切换 Claude Code 账号。账号保存为 `claude setup-token` 生成的 token；选中一个账号后，`ccs` 会在终端里设置 `CLAUDE_CODE_OAUTH_TOKEN`，所有终端都跟随这个选择，并在列表里显示每个账号的 5 小时和每周额度，以及 token 的到期日。

```
 选择 Claude 账号   ↑↓ 选择 · Enter 确认 · 1-9 直选 · r 刷新额度 · q 取消
❯ ● a@email.com    5h ━━────  32% ↻ 2h13m  · week ━─────  12% ↻ 4d03h  · 到期 2027-12-03
    b@email.com    5h ──────   0% ↻ 4h59m  · week ──────   3% ↻ 6d11h  · 到期 2027-06-01
```

## 安装

```sh
cargo install --path .
ccs setup                   # 修改 ~/.zshrc 和 Claude Code 的状态栏命令，都会先备份
```

然后重开终端。`ccs setup` 只支持 zsh；想自己设置，或者用 bash，就在启动文件里加一行 `eval "$(ccs init zsh)"`（bash 写 `ccs init bash`）。只想在 Magpie 里用的话，不用装 ccs，见 [magpie-plugin](magpie-plugin/README.md)。

## 使用

```sh
claude setup-token          # 每个账号做一次，复制最后输出的 token
ccs add a@email.com         # 粘贴 token（输入不显示），会先验证再保存
ccs                         # 选择账号，所有终端都会跟着切换
claude                      # 用选中的账号
```

| 命令 | 作用 |
|---|---|
| `ccs` | 弹出列表选择账号 |
| `ccs use <名字>` | 直接切换（名字只写开头也行，只要不重复） |
| `ccs add <名字> [--expires YYYY-MM-DD] [--no-check] [-f]` | 添加或覆盖账号 |
| `ccs rm <名字> [-y]` | 删除账号 |
| `ccs continue [名字] [--list] [--pane 编号] [-y]` | 换账号继续 Alma 里因额度用完停下的会话，见下文 |
| `ccs setup` | 一次设置好终端切换和状态栏额度 |
| `ccs ls [-r]` | 列出账号和额度 |
| `ccs ls --json` | 同上，输出 JSON；只读缓存，不查询，不含 token |
| `ccs default [名字]` | 同 `ccs use`，给其他程序用；不写名字则显示当前选择的账号 |
| `ccs refresh [名字] [--force] [--older-than 秒]` | 查询额度 |
| `ccs statusline [--install]` | 从 Claude Code 的状态栏数据里记录额度，见下文 |
| `ccs probe <名字>` | 调试：显示 Claude Code 返回的原始额度数据 |

## 工作方式

- **切换**：子进程改不了父 shell 的环境变量，所以 `ccs` 是一个 shell 函数。二进制把界面画在 `/dev/tty` 上，选中后只往 stdout 输出 `名字<TAB>token`，函数再 `export`。取消时什么都不改。
- **额度**：setup-token 生成的 token 只能用来调模型，查不了账号接口。所以 ccs 让 Claude Code 自己发一次最小的请求（`claude -p`，haiku，不带工具），然后读它输出的 `rate_limit_event`。查询在一个后台 `ccs refresh` 进程里跑，结果缓存 5 分钟，列表马上就能用，不用等查询结束。每次查询都是一次真实请求，会用掉极少的额度；如果账号的 5 小时窗口还没开始，查一次会让它开始计时。缓存显示已用满、还没到重置时间的账号不会被自动查询，列表里显示“已用满，X 后恢复”，到了重置时间自动恢复；按 `r`、`ccs ls -r` 或 `--force` 时照常查询。
- **所有终端跟随同一个选择**：每次切换都会记下账号名（`~/.cache/ccs/last`，不含 token）。shell 集成在终端启动时、以及每次执行命令之前读一下这个文件，名字变了就换成新账号的 token。所以在任何一个终端或 Magpie 里切换后，其他终端里新启动的 `claude` 都会用新账号；正在运行的 `claude` 不受影响，退出后重新启动才会换。这一步不查额度、不输出任何内容。
  - 账号已删除、token 已过期或已知无效时不会换过去。
  - 自己手动设置了 `CLAUDE_CODE_OAUTH_TOKEN` 的终端不会被覆盖；在里面运行一次 `ccs` 选账号后恢复跟随。
  - bash 是在显示提示符时检查。如果切换时那个终端已经停在提示符，先按一次回车。
- **到期**：token 本身不带到期时间。`ccs add` 会记下添加日期，到期日 = 添加日 + 365 天，也可以用 `--expires` 手动指定。

## 从状态栏获取额度（可选）

Claude Code 会把它已经知道的额度传给 `statusLine` 命令。把这份 JSON 转给 ccs，正在使用的账号就不需要另外查询：

```sh
ccs statusline --install
```

它先把 `~/.claude/settings.json` 备份成同目录下的 `settings.json.bak-ccs-…`，再在 `statusLine` 命令里加一段，其他内容不变；已经加过就不再改。它只认以 `input=$(cat);` 开头的命令（变量名不限），其他写法（例如调用脚本，或还没有设置 `statusLine`）不会改，只提示怎么手动加。加好之后的命令是这样：

```sh
input=$(cat); printf '%s' "$input" | ccs statusline >/dev/null 2>&1 & ……原来的命令，用 "$input"……
```

`ccs statusline` 不发请求、没有输出，只在读数有变化时更新缓存。

## 换账号继续停下的会话（Alma）

额度用完后，在 Alma 里停下的 Claude 会话可以一次性换账号继续：

```sh
ccs continue            # 列出停下的会话，选账号，确认
ccs continue --list     # 只看有哪些
```

它会切换账号，让 Alma 退出并恢复每个会话，从状态栏确认已经是新账号，再发送“继续”。正在工作的会话不会动。账号总是由你来选，不会自动切换。需要先运行过 `ccs setup`；会话要在更新 ccs 之后刷新过状态栏，才会出现在列表里。

想在 Alma 界面里点击操作，见 [alma-plugin](alma-plugin/README.md)。

## Magpie 插件

`magpie-plugin/` 在 [Magpie](https://github.com/yetone/magpie) 的额度窗口里显示 ccs 的账号，并切换账号。见 [magpie-plugin/README.md](magpie-plugin/README.md)。

## 文件

`~/.config/ccs/accounts.json`（权限 600，可以手动编辑，`CCS_CONFIG` 可以改路径）：

```json
[
  { "account": "a@email.com", "token": "sk-ant-oat01-...", "created": "2026-12-03" },
  { "account": "b@email.com", "token": "sk-ant-oat01-...", "expires": "2027-06-01" }
]
```

额度缓存在 `~/.cache/ccs/usage.json`，里面不含 token。
