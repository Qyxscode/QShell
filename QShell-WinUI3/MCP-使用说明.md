# QShell MCP 使用说明（给 Agent 与用户）

适用版本：QShell 1.0.16 起的 MCP 接口（测试版 344 起包含 `list_hosts` / `open_session` / `close_session`，测试版 347 起增加 `update_host` / `delete_host`）。

QShell 的 MCP 接口让外部 Agent 通过一个本地 stdio 桥接进程，操作 QShell 里已经打开的终端会话，并且可以读取/新增主机、打开或关闭 SSH 会话。

---

## 1. 开启 MCP 接口

在 QShell 的「偏好设置 → 高级功能」里勾选 **MCP 接口**。

- 可选勾选「只读模式」：此时外部 Agent 只能读，不能写、执行命令、新建或关闭会话。
- 可选「记录调试日志」：调用会写入 `%APPDATA%\QShell\mcp.log`。
- 开启后主程序会在 `127.0.0.1:47831` 提供本机 HTTP 接口，并自动生成 token 写入 `%APPDATA%\QShell\mcp.json`。stdio 桥接进程读同一个文件，Agent 不需要手写 token。
- 更改设置后立即生效，不需要重启 QShell。

---

## 2. 给 Agent 客户端配置 stdio 服务

在 Agent / MCP 客户端的配置里加入一个 stdio server（路径换成 QShell 实际的 exe 路径，JSON 里反斜杠写双份）：

```json
{
  "mcpServers": {
    "qshell": {
      "command": "C:\\Program Files\\QShell\\QShell.exe",
      "args": ["--mcp"]
    }
  }
}
```

- `QShell.exe --mcp` 只做协议桥接，不会启动窗口，也不受单实例互斥影响。
- 主程序没启动或没开启 MCP 接口时，桥接进程的工具调用会返回错误「连接 QShell MCP 接口失败」或「MCP 接口未启用」。
- 同一个 `mcp.json` 对主程序和桥接都有效，不需要把 token 交给 Agent。
- **Agent 不需要额外挂载本文件也能用**：MCP 协议 `initialize` 会在 `instructions` 字段里返回完整的用法要点，`tools/list` 会返回 9 个工具及参数说明；本文件是给人和排查问题看的完整版。

---

## 3. Agent 第一轮先做的事

1. 调 `list_sessions` 看当前开着哪些会话、分屏布局、活动会话和每个会话在哪一屏（`pane` / `pane_position`）。
2. 要连接已保存的主机：先调 `list_hosts`，用返回的 `uid`（`host_uid`）去 `open_session`。
3. 要连接一台全新主机：直接调 `open_session` 传 `host`、`username`（以及 `password` 或 `key_path`/`passphrase`、可选的 `port`），会自动建主机并连接。
4. 遇到密码/地址不对：用 `update_host` 按 `host_uid` 改字段（只传要改的），再 `close_session` + `open_session(host_uid)` 重连。
5. 对会话执行命令用 `exec`；传会话 `id` 或分屏槽位 `p1`~`p4` 都可以。
6. 用完自己打开的会话记得 `close_session`；测试/废弃的主机可用 `delete_host` 清理。

不要逐个工具猜测能力；下面列出的就是全部支持的操作。

---

## 4. 工具清单

### `list_sessions`
无参数。返回当前 QShell 会话列表。

响应字段：
- `layout`：当前分屏数（1~4）
- `active_session`：当前活动会话 id
- `sessions[]`：每个会话包含 `id`、`kind`（`ssh`/`telnet`/`serial`/`local`/`raw`/`rlogin`）、`host`、`port`、`username`（SSH 才有）；可见的会话还有 `pane`（`p1`~`p4`）和 `pane_position`。

### `list_hosts`
无参数。返回已保存的主机列表（设备列表分组 + 主机管理页，按 uid 去重）。

每个主机包含：`uid`、`name`、`group`、`protocol`、`host`、`alt_hosts`、`port`、`username`、`has_password`、`has_key`、`use_agent`、`proxy_host`、`proxy_port`、`proxy_user`。
**不会返回**密码、密钥路径、口令等敏感内容。

### `update_host`
按 `host_uid`（来自 `list_hosts`）修改已保存的主机，只修改传入的字段：

- 可改：`name`、`host`、`port`、`username`、`password`、`key_path`、`passphrase`、`group`、`alt_hosts`、`use_agent`、`proxy_host`、`proxy_port`、`proxy_user`、`proxy_pwd`、`proxy_key`、`proxy_passphrase`。
- 传 `group` 会把主机移动到对应分组；不传则留在原分组。
- 修改后界面主机列表会自动刷新；**已经打开的会话不会自动换新配置**，需要 `close_session` 后重新 `open_session(host_uid)`。
- 返回更新后的主机摘要（仍不含密码）。

### `delete_host`
按 `host_uid` 从主机列表中删除匹配 uid 的主机（设备列表与主机管理里同 uid 的条目）；同地址但 uid 不同的记录不受影响。不影响已经打开的会话。

### `open_session`
新建并连接一个 SSH 会话。两种用法二选一：

- 连接已保存主机：`{"host_uid": "在 list_hosts 里拿到的 uid"}`
- 直接提供 SSH 信息：
  - `host`（必填）、`username`（必填）、`port`（默认 22）
  - 可选认证：`password` 或 `key_path` + `passphrase`
  - 可选：`name`（默认用 host）、`group`（默认「未分组」）
  - `save`（默认 `true`）：把新主机保存进主机列表；`false` 则只连接不保存
  - 可选：`pane`（`p1`~`p4`，必须是当前空闲的屏位；不传则自动分配）
  - 可选代理：`proxy_host`、`proxy_port`、`proxy_user`、`proxy_pwd`、`proxy_key`、`proxy_passphrase`

返回：`session_id`、`name`、`host`、`port`、`username`、`pane`、`pane_position`、`saved`。

说明：
- 仅支持 SSH 协议的主机；指向 telnet/serial/local 的 uid 会报错。
- 指定的 `pane` 已被占用时返回错误，不会顶掉原会话；不传 `pane` 则由 QShell 自动选择/扩屏。
- 只读模式下该工具返回 403。
- **自动清理**：由 `open_session` 打开但连接失败的标签会被自动关闭；连上之后如果因网络等原因异常断开，QShell 也会自动关闭该标签，不会留下死标签。需要重试时重新 `list_sessions` 再 `open_session` 即可。用户自己手动打开的会话断开后仍按原有逻辑保留（可回车重连）。

### `close_session`
参数：`session_id`（真实会话 id 或 `p1`~`p4` 别名均可）。

关闭该会话并移除标签；只读模式下返回 403。

### `exec`
参数：
- `session_id`：真实会话 id 或 `p1`~`p4`
- `command`：一条 shell 命令
- `timeout_ms`：可选，默认 30000（最小 1000，最大 600000）

返回：`output`（去掉 ANSI 后的文本）、`exit_code`（超时为 `null`）、`timed_out`（bool）。

说明：
- 命令写入用户当前这个交互式终端的同一个 shell 里执行，所以会共用当前目录、环境变量和已提权状态；命令回显会出现在 output 中，这是正常的。
- QShell 会在命令末尾自动附加一行完成标记；用户会看到灰字 `[QShell MCP] 完成 · 退出码 N · #tag`。这行不属于命令输出，不要自己伪造它。
- 仅 SSH 会话支持；generic 会话（telnet/serial/local）请用 `write` + `read_output`。
- 超时只停止等待，不会强行终止远端已经在跑的命令；该命令可能继续输出并影响后续操作。
- 建议执行单行、非交互的命令；如果用户当前在 vim、top、密码提示或未提交的输入行里，结果可能不可靠。
- 执行期间（以及原始写入后的很短时间）该会话在 QShell 界面上会显示「Agent 操作中 · 输入临时锁定」，此时用户键盘/粘贴会暂时不可用，结束后自动解除。

### `write`
参数：`session_id`（id 或 `p1`~`p4`）、`data`（原始输入，不自动补换行；需要回车就自己带 `\r` 或 `\n`）。

向会话写入原始输入，适合交互式输入或 generic 会话；写入后前端也会短暂锁定用户输入约 1.5 秒。只读模式下返回 403。

### `read_output`
参数：`session_id`（id 或 `p1`~`p4`）、`after_seq`（可选，默认 0）。

读取环形缓冲里 `seq > after_seq` 的新增输出，返回 `output` 和 `next_seq`；下次用上一次的 `next_seq` 可以只取新内容。

---

## 5. 分屏槽位（`p1`~`p4`）位置对照

| 分屏数 | p1 | p2 | p3 | p4 |
|---|---|---|---|---|
| 1 屏 | 全屏 | — | — | — |
| 2 屏 | 左 | 右 | — | — |
| 3 屏 | 左（整列） | 右上 | 右下 | — |
| 4 屏 | 左上 | 右上 | 左下 | 右下 |

单屏时只有当前活动会话在 `p1`；其它后打开的会话在后台，不带 `pane` 字段。
`list_sessions` 的 `pane_position` 会直接给出「左上/右上/左下/右下/左/右/全屏」等文字。

---

## 6. 只读模式与界面提示

- 设置里的「MCP 只读模式」是全局的：开启后 `exec`、`write`、`open_session`、`close_session` 都会返回 403；`list_sessions`、`list_hosts`、`read_output` 仍可用。
- 「Agent 操作中 · 输入临时锁定」只针对正在被 Agent 操作的会话，是前端临时锁，不会改动用户自己的「只读模式」开关，也不会被保存到配置/会话快照里。
- 单屏时徽标显示在右上角；分屏时徽标显示在**对应会话所在窗格**的右上角状态条里（延迟/断开按钮旁），不会误显示到整个窗口右上角。操作频繁时徽标会连续停留，结束后短暂宽限约 1.8 秒再消失，不会闪烁。
- 锁定时用户敲键盘或粘贴会看到提示，稍候或等 `exec` 返回后自动恢复。
- 用户主动开启「只读模式」的会话，Agent 仍然可以通过 `exec`/`write` 操作（只读锁只管用户输入），但该会话仍会显示只读/Agent 操作徽标。

---

## 7. 限制与注意事项

- `open_session` 目前仅支持 SSH 主机；`exec` 也只支持 SSH 会话。generic 会话只支持 `write` / `read_output`。
- 已保存主机可以通过 `update_host` 修改、`delete_host` 删除（按 uid 命中，只动 uid 相同的记录）；新增主机通过带 `save=true` 的 `open_session` 完成。
- 直接给 SSH 信息并保存时，新主机放在设备列表的指定分组（默认「未分组」）里；「主机管理」页不会自动多出一张卡片。
- `open_session` 直接给 SSH 信息时默认「先保存主机，再连接」；连接失败也可能在列表留下一条主机记录。
- 会话 id 在关闭后失效，重开是新 id；跨多次操作请重新 `list_sessions` 或使用 `p1`~`p4`。
- 密码/私钥不会出现在 `list_hosts` 返回值；但调用 `open_session` 时作为参数传入的密码会被 Agent 的对话/日志看到，能用 `host_uid` 或密钥认证就优先用。
- 本接口只监听 `127.0.0.1`，靠 `mcp.json` 里的随机 token 鉴权；不要把 token 文件或本机端口转发到公网。
- 以前通过 QShell 设置「开机自启」或托盘隐藏等行为不受 MCP 影响。

---

## 8. 典型调用顺序示例

1. `list_hosts` → 找到「示例主机」的 `uid`。
2. `open_session {"host_uid": "...", "pane": "p2"}` → 得到新会话 `session_id`，在右上屏。
3. `exec {"session_id": "p2", "command": "uptime", "timeout_ms": 10000}` → 看 `output` / `exit_code`。
4. `close_session {"session_id": "p2"}` → 关闭会话，释放分屏槽位。

如果只是想临时连一台还没保存的机器：

`open_session {"host": "10.0.0.5", "port": 22, "username": "root", "password": "...", "group": "本地", "save": true}`
