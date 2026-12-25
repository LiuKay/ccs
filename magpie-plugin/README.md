# ccs 的 Magpie 插件

在 Magpie 的额度窗口和菜单栏面板里显示 ccs 中每个 Claude Code 账号的 5 小时、每周额度和到期日，并切换账号。

## 安装

```sh
cargo install --path .                      # 在 ccs 仓库根目录，更新 ccs 命令
magpie plugin add "$PWD/magpie-plugin"
```

然后在 Magpie 的「供应商」页找到 **Claude Code (ccs)**，添加账号：

- **导入 ccs 已有账号**：从 ccs 里选一个，每次导入一个。
- **粘贴新的 setup token**：填账号名和 `claude setup-token` 输出的 token。ccs 会先让 Claude Code 验证，再保存。

## 使用

- **切换**：在额度面板的账号下拉列表里选一个。所有终端里之后启动的 `claude` 都用这个账号；正在运行的 `claude` 不变，重新启动后生效。在终端里用 `ccs` 切换后，Magpie 也会跟着更新。
- **移除**：在 Magpie 里移除只是不再显示，token 还在 ccs 里，可以重新导入。彻底删除用 `ccs rm <名字>`。移除当前账号不会切换账号，请先选好另一个再移除。
- **更新到期的 token**：`ccs add <名字> -f`。

## 什么时候查询额度

| 账号 | 查询 |
|---|---|
| 正在 Claude Code 里使用 | 不查询，用状态栏带来的数据（需要先运行一次 `ccs statusline --install`） |
| 当前账号，数据超过 30 分钟没有更新 | 查询一次 |
| 其他账号 | 每 6 小时一次 |
| 已用满 | 重置之前不查询 |

间隔之内点刷新图标，显示的是已有数据。要立即查询：`ccs refresh <名字> --force`。

每次查询都是 Claude Code 自己发出的一次最小请求，会用掉极少的额度；如果 5 小时窗口还没开始，会让它开始计时。

## 边界

- 只看用量：不提供模型，不转发请求，Magpie 无法通过这些账号发请求。
- token 只保存在 ccs，只交给官方的 `claude` 命令使用；Magpie 里只存账号名。添加时填写的 token 会经过 Magpie 的表单传给 ccs，不会保存在 Magpie。
- 插件自己不联网，也不会自动切换账号；只有你选择时才切换。
- 为了知道你在下拉列表里选了谁，插件会读 Magpie 的 `logins.json`，只取其中 ccs 账号的名字和顺序。
- 不要同时使用 Magpie 自带的 Claude token「使用」功能：它会把 token 写进 Claude Code 的设置，和 ccs 冲突。

## 开发

```sh
bun test
```
