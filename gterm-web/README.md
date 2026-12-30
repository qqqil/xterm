# gterm-web

把服务器上的 tmux 会话交给浏览器：手机、平板、电脑看到的是同一个终端，谁输入都即时生效。
桌面端的 [gterm](../gterm/README.md) 通过 SSH 接入同一个会话，两端共享。

```
手机浏览器 ──HTTPS/WSS──┐
电脑 gterm ──SSH───────┼──▶ 服务器：tmux 会话（常驻）
SSH 客户端 ────────────┘         └─ gterm-web（浏览器 ↔ tmux 客户端的桥）
```

## 它解决什么

gterm 是本机原生界面，本身不联网。会话放在服务器的 tmux 里之后：

- 手机锁屏、断网、浏览器被系统回收都不丢进度——重连后接回同一个 tmux 会话；
- 电脑上的 gterm、手机浏览器、SSH 客户端可以同时接入同一个会话；
- gterm-web 本身不保存任何会话状态：每个浏览器连接就是一个 `tmux new-session -A -s <名字>` 客户端，断开即 detach。

没有 tmux 时会退回 shell 模式：每个连接起一个独立 shell，不共享、断开即结束（页面上有提示）。

## 构建

```bash
cd gterm-web
cargo build --release        # 产物 target/release/gterm-web：单文件，页面资源已内嵌
```

需要 Rust stable（当前在 1.95 上验证）和 Linux。

## 部署到服务器

以 `8.148.197.229`、普通用户 `andy` 为例。

**1. 装 tmux**（没有它就只是单机 shell）

```bash
sudo apt install tmux        # Debian / Ubuntu
sudo yum install tmux        # Alibaba Cloud Linux / CentOS / RHEL
```

**2. 放二进制**

```bash
scp target/release/gterm-web andy@8.148.197.229:~/bin/
```

在服务器上直接编译也可以（`cargo build --release`），能省掉 glibc 版本不匹配的麻烦。

**3. 生成自签证书**（把 IP 写进证书，否则手机浏览器会报域名不符）

```bash
mkdir -p ~/.config/gterm-web && cd ~/.config/gterm-web
openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 365 \
  -subj "/CN=gterm-web" -addext "subjectAltName=IP:8.148.197.229" \
  -keyout key.pem -out cert.pem
chmod 600 key.pem
```

**4. 启动**

```bash
export GTERM_WEB_TOKEN=$(openssl rand -hex 16)     # 记下这个令牌
~/bin/gterm-web --listen 0.0.0.0:7681 \
  --tls-cert ~/.config/gterm-web/cert.pem --tls-key ~/.config/gterm-web/key.pem
```

**5. 放行端口**：在云服务器的安全组里放行 TCP `7681`。

**6. 手机打开** `https://8.148.197.229:7681/`，页面会提示输入令牌，粘贴进去即可（也可以直接用 `https://8.148.197.229:7681/?token=<令牌>` 一步进入）。自签证书第一次会提示"连接不是私密连接"，选"高级 → 继续访问"。之后用浏览器菜单"添加到主屏幕"，就是全屏的 App 体验。

想常驻运行，用 systemd（令牌放在只有 root 能读的环境文件里）：

```ini
# /etc/systemd/system/gterm-web.service
[Unit]
Description=gterm-web
After=network.target

[Service]
User=andy
EnvironmentFile=/etc/gterm-web.env
ExecStart=/home/andy/bin/gterm-web --listen 0.0.0.0:7681 --tls-cert /home/andy/.config/gterm-web/cert.pem --tls-key /home/andy/.config/gterm-web/key.pem
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
```

```bash
# /etc/gterm-web.env（权限 600）
GTERM_WEB_TOKEN=0123456789abcdef0123456789abcdef
```

不要用 root 跑：终端里就是这个用户的 shell。

## 电脑端怎么接

gterm 里新建连接（`8.148.197.229`）→ 打开 SSH 标签 → 执行：

```bash
tmux new -A -s main
```

和手机上看到的是同一个会话。

## 手机端

- **浏览器**（Android 的 Chrome / Edge / Firefox；iOS 未实测）：按键栏补上软键盘没有的键——
  Esc、Tab、粘滞的 Ctrl / Alt（点一下，再敲下一个键）、方向键、Home / End、PgUp / PgDn、`- | ~ /`、^C ^D ^Z ^L、tmux 前缀 C-b、粘贴。
- **触摸滑动**：tmux 里 `set -g mouse on` 之后，手指上下滑就是滚历史（进入复制模式，`q` 退出）。
- **不想用浏览器**：JuiceSSH、Termius 等 SSH 客户端连服务器后 `tmux new -A -s main`，同样共享。
- **多个终端同时在线**时，一个窗口只有一个尺寸，由 tmux 决定：tmux 3.1（2020 年）起默认 `window-size latest`，窗口跟随最近有输入的那个客户端；更早的版本会缩到最小的那个客户端。手机上打字时，电脑上的窗口会缩成手机那么小，反之亦然。可以在服务器的 `~/.tmux.conf` 里改成 `set -g window-size smallest`（两端看到完全一样的内容）或 `set -g window-size largest`（尽量用大屏的尺寸）；`~/.tmux.conf` 只在 tmux 服务器启动时读一次，改完执行 `tmux source-file ~/.tmux.conf` 生效。

## 选项

| 选项 | 说明 |
|---|---|
| `-l, --listen <地址:端口>` | 默认 `127.0.0.1:7681`；也可用 `GTERM_WEB_LISTEN` |
| `-t, --token <令牌>` | 至少 16 个字符；也可用 `GTERM_WEB_TOKEN`；不给就随机生成并在启动时打印 |
| `-s, --session <名称>` | 默认会话名，默认 `main`；也可用 `GTERM_WEB_SESSION` |
| `--tls-cert <文件>` `--tls-key <文件>` | PEM 证书与私钥，必须成对 |
| `--tmux <路径>` / `--no-tmux` | 指定 tmux 可执行文件 / 不用 tmux |
| `--shell <路径>` | 不用 tmux 时的 shell，默认 `$SHELL` |
| `--max-sessions <数量>` | 同时允许的终端连接数，默认 8 |
| `--insecure` | 允许在非回环地址上以明文 HTTP 监听（不推荐） |
| `--trust-proxy` | 信任本机回环地址发来的 `X-Forwarded-For`（放在 nginx 等反向代理后面时打开） |

会话名只能用字母、数字、下划线、连字符，最长 32 个字符，不能以 `-` 开头。

## 安全

- **令牌是唯一凭据**。比较用恒定时间；同一来源地址 60 秒内失败 10 次后暂时拒绝（最长 1 分钟），IPv6 按 /64 聚合。放在 nginx 后面时必须开 `--trust-proxy`：否则所有客户端在服务端看来都是 `127.0.0.1`，一个人试错十次会把所有人一起拒掉。令牌在地址栏里只出现一次，随后存进浏览器的 localStorage 并从地址栏抹掉。令牌不会传给终端里的进程（会话里 `env` 看不到它）。
- **令牌会出现在 WebSocket 的地址里**。浏览器不允许给 WebSocket 加请求头，所以 `/ws?token=…` 只能带在地址里；服务端不记日志，但反向代理的访问日志会记到。`/api/sessions` 用 `Authorization` 头，不带令牌。放在 nginx 后面时，给这个 location 配一份不带查询串的日志格式。
- **非回环地址上必须 TLS**，否则拒绝启动（除非 `--insecure`）。自签证书只解决加密，不解决"对方是不是真的服务器"——首次访问时要自己确认证书；浏览器重启后通常要重新确认一次，终端的 WebSocket 连接也依赖这次确认。
- **想要受信任的证书**：Let's Encrypt 从 2026-01-15 起给 IP 地址签发证书（6 天有效期），不需要域名；需要支持 `shortlived` profile 的 ACME 客户端，并且 80 或 443 端口能被验证节点访问。gterm-web 每小时重读一次证书文件，续期后不用重启。

## 已知限制

- 服务端不保存回滚内容：重连后看到的是 tmux 当前屏幕（tmux 会重绘），历史在 tmux 里。
- 终端尺寸不同时由 tmux 仲裁（见上面"多个终端同时在线"）。
- tmux 没开 `mouse` 时，手机上滑不动 tmux 的历史（没有鼠标上报可转发）；不开 tmux 的 shell 模式下滑动滚的是本地回滚。
- 粘贴按钮依赖浏览器的剪贴板权限；自签证书下浏览器不给权限，会提示改用长按粘贴。

## 代码结构

| 文件 | 职责 |
|---|---|
| `src/main.rs` | 入口：解析参数、起服务、TLS 与证书热加载、退出信号 |
| `src/config.rs` | 命令行与环境变量 → 配置与校验 |
| `src/auth.rs` | 令牌恒定时间比较、失败限流 |
| `src/tmux.rs` | 会话名规则、接入参数、会话列表解析 |
| `src/pty.rs` | PTY 会话：读/写线程、尺寸、断开时结束子进程 |
| `src/server.rs` | 路由、鉴权、WebSocket 桥接 |
| `src/assets.rs` | 内嵌页面资源与 ETag |
| `web/` | 手机端页面：`index.html`、`style.css`、`app.js`、`sw.js`、`manifest.webmanifest`；`vendor/` 是 xterm.js 6.0.0 与 addon-fit 0.11.0 的原样拷贝（MIT） |

## 协议

- `GET /` 页面；`GET /sw.js`、`/manifest.webmanifest`、`/assets/*` 静态资源；`GET /healthz` 探针。
- `GET /api/sessions?token=…`：现有 tmux 会话（JSON）。
- `GET /ws?token=…&session=…`：终端。浏览器发二进制帧 = 原始输入字节，文本帧 `{"type":"resize","cols":N,"rows":M}`；
  服务端回二进制帧 = PTY 原始输出，文本帧 `hello`（会话名、是否共享）/ `exit`（退出码）/ `error`（启动失败原因）。

## 测试

```bash
cargo test     # 36 项单测 + 15 项集成测试（真实起服务 + WebSocket 客户端）
```
