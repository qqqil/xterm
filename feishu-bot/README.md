# feishu-bot —— 用飞书远程控制桌面机上的不同 agent CLI

```
手机飞书 ─▶ 飞书云 ──长连接(出站443)──▶ 服务器 8.148.197.229 的 bot.py
                                              │ ssh -i /root/.ssh/feishu_agent -p 7000 andy@127.0.0.1
                                              │ （复用已有的 ssh-reverse-tunnel.service 反向隧道）
                                              ▼
                                    桌面机 agentctl.py ──▶ tmux 面板 fs-<agent>-<n> ──▶ qwen / kimi / mimo / mcode / pi
```

飞书适配层放在服务器上（出站长连，不用新开安全组端口），经现有反向隧道 SSH 回桌面，
在 tmux 面板里驱动各个 CLI；bot 定时抓屏，屏幕静默后把新增输出推回飞书。
桌面 sshd 只授了一把**受限 key**（`restrict,command=…agentctl.py ssh`），只能调 agentctl 的白名单子命令。

## 目录

- `desktop/agentctl.py`：桌面侧 tmux 控制器（Python 标准库，`/usr/bin/python3` 即可）。
  子命令：`list` / `new <agent> [dir]` / `send <session>`（文本走 stdin） / `capture <session> [history]` / `key <session> <键…>` / `kill <session>` / `exists <session>`；`ssh` 为强制命令入口，读 `SSH_ORIGINAL_COMMAND` 并白名单校验。
- `server/bot.py`：飞书长连接 bot（依赖 `lark-oapi`，见 `server/requirements.txt`）。
  `bot.py replay <文本>…` 可不连云回放自测。
- `config.example.json`：服务器端配置模板。
- `deploy/feishu-bot.service`：服务器 systemd unit。

## 桌面机（已配置好）

1. 安装 tmux（`sudo pacman -S tmux`）。
2. `~/.config/agentctl/agents.json` 定义可用 agent：
   ```json
   {
     "default_dir": "/home/andy/work",
     "agents": {
       "qwen": {"cmd": ["qwen"]},
       "kimi": {"cmd": ["kimi"]},
       "mimo": {"cmd": ["mimo"]},
       "mcode": {"cmd": ["mcode"]},
       "pi": {"cmd": ["pi"]}
     }
   }
   ```
   每个 agent 也可以单独加 `"dir": "/path"`（不写则用 `default_dir`）；`path` 字段可覆盖传给面板的 PATH。
3. `~/.ssh/authorized_keys` 里放服务器 root 的专用公钥（`/root/.ssh/feishu_agent.pub`）：
   ```
   restrict,command="/usr/bin/python3 /home/andy/work/github/xterm/feishu-bot/desktop/agentctl.py ssh" ssh-ed25519 AAAA… feishu-bot@8.148.197.229
   ```
4. 已有 `ssh-reverse-tunnel.service` 把服务器 `127.0.0.1:7000` 转到桌面 `:22`。

首次打开 kimi / mimo 会有信任目录 / 隐私协议确认界面，用 `/key Enter`（mimo 先 `/key Tab`）过一下。

## 服务器（8.148.197.229）

1. 虚拟环境与依赖：
   ```bash
   /root/.local/bin/uv venv /opt/feishu-bot/venv --python /root/.local/share/uv/python/cpython-3.12-linux-x86_64-gnu/bin/python3.12
   /root/.local/bin/uv pip install --python /opt/feishu-bot/venv/bin/python -i https://pypi.tuna.tsinghua.edu.cn/simple lark-oapi
   scp server/bot.py root@8.148.197.229:/opt/feishu-bot/bot.py
   ```
2. 配置 `/etc/feishu-bot/config.json`（权限 600），字段见 `config.example.json`：
   - `feishu.app_id` / `feishu.app_secret`：飞书自建应用凭据
   - `allowed_open_ids`：白名单（留空时收到消息会回显对方 open_id，填进去后重启即生效）
   - `desktop`：隧道 SSH 目标与 key
   - `idle_seconds`：屏幕静默多久算回复结束（默认 3.0s）；`slow_notice_seconds` 运行中提示阈值；`hard_timeout_seconds` 总超时
3. systemd：
   ```bash
   cp deploy/feishu-bot.service /etc/systemd/system/
   systemctl daemon-reload && systemctl enable --now feishu-bot
   journalctl -u feishu-bot -f
   ```
4. 换 bot.py 后 `systemctl restart feishu-bot`。

### 飞书开放平台配置

1. 创建**企业自建应用** → 添加「机器人」能力。
2. 事件与回调 → 订阅方式选「**使用长连接接收事件**」→ 添加事件 `im.message.receive_v1`。
3. 权限：开通 `im:message`（收发消息）相关权限，至少能读私聊消息、以机器人身份发消息。
4. 发布应用并设置可用范围为自己（或管理员审批通过）。
5. 手机飞书里私聊该机器人，发任意消息：若白名单为空，机器人会回复你的 open_id；把它填进 `allowed_open_ids` 并重启。

## 飞书里的命令

| 命令 | 作用 |
|---|---|
| `/agents` | 看可用 agent 与当前 agent |
| `/use <agent>` | 选 agent（有存活会话就切过去，没有就新建） |
| `/use <fs-会话名>` | 切到指定已有会话 |
| `/new <agent> [目录]` | 新建并切到新会话（默认目录 `/home/andy/work`） |
| `/sessions` | 列出运行中的会话（★ 为当前） |
| `/capture [会话]` | 拉当前屏幕末尾 80 行 |
| `/key <键…>` | 给当前会话发按键：`Enter` `Escape` `Tab` `Up` `Down` `C-c` …（过 TUI 确认框用） |
| `/kill [会话]` | 关闭会话（默认当前） |
| 直接发文字 | 发给当前 agent；完成后把新输出推回来（运行超 15s 先提示一次） |
| `/help` | 帮助 |

## 注意

- 输出是「屏幕差异」：按屏幕静默判定完成，TUI 动画符号会在哈希里被忽略（mimo 的星星动画不会阻塞判断）。
- 部分 TUI 状态栏行会被过滤（`context: x%`、`➜ …` 等，见 `CHROME_PATTERNS`）；需要完整屏幕用 `/capture`。
- 桌面上的 agent CLI 用的还是桌面本机的登录配置和订阅额度；某个 agent 自身报错（如额度用尽、接口 404）会原样转回来。
- 这个 bot 能驱动能执行命令的 agent，只给自己用：务必保持 `allowed_open_ids` 白名单；服务器上的 Agent Secret 与隧道私钥按 root-only 权限保存。
