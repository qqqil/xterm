# gterm

基于 **cpui + rio-vt + portable-pty** 的原生终端管理器（原 Electron 版 `xterm` 已移除）。
单个原生二进制，没有 Chromium，没有 IPC —— PTY、终端仿真、界面全在同一进程里；界面与终端网格都由 cpui 渲染。

![gterm 运行截图](out/shot-cpui.png)

## 多端共享（手机 / 平板）

gterm 是本机原生界面，本身不联网。想在手机上操作同一批终端，把会话放到服务器的 tmux 里：

- 电脑：gterm 新建 SSH 标签连服务器，执行 `tmux new -A -s main`；
- 手机：用浏览器打开服务器上的 [gterm-web](../gterm-web/README.md)（同一个 tmux 会话，带按键栏和触摸滑动），或用 JuiceSSH / Termius 等 SSH 客户端 `tmux new -A -s main`。

两端是同一个画面，谁输入都即时生效；tmux 会话常驻，手机锁屏或断网不丢进度。

## 当前状态（v0.1）

已经能用：

| 功能 | 说明 |
|---|---|
| 多标签 | 新建/切换/关闭/双击重命名；中键关闭；运行中的标签关闭前确认 |
| 分页 | 当前分页可左右分页（`Ctrl+Shift+D`）、上下分页（`Ctrl+Shift+E`），支持嵌套；拖动分隔条用鼠标调整大小（也可用方向键）；点击分页切换焦点；`Ctrl+Shift+K` 关闭当前分页 |
| 本地终端 | `$SHELL`（bash/zsh 自动带 `-l -i`），可在设置里指定 Shell |
| SSH 终端 | `ssh -t [-p 端口] [-i 密钥] user@host`，密码交给 ssh 自己交互 |
| 连接管理 | 侧边栏列表 + 搜索 + 新建/编辑/删除，字段与 Electron 版完全兼容 |
| 终端渲染 | cpui `Frame::cell_char` 网格：SGR 颜色（16 色/256 色/真彩）、粗体、斜体、下划线、删除线、反显、光标形状、中文双宽字符与盒绘/块元素贴合 |
| 选区与复制 | 鼠标拖选、选中即复制（默认开启，可关闭，自动复制不弹提示）、有选区时 `Ctrl+C` 复制（无选区时仍为 SIGINT）、`Ctrl+Shift+C` / `Ctrl+Insert` 显式复制、双击选词、三击选行、`Shift+点击` 扩展选区、鼠标上报模式下 `Shift+拖动` 本地选区、菜单（复制/粘贴/全选/清除选区） |
| 粘贴 | 右键直接粘贴（默认开启，可在设置关闭）、`Shift+右键` 打开菜单粘贴、`Ctrl+V` / `Ctrl+Shift+V`，程序开了 bracketed paste 时自动包裹 |
| 滚回 | 滚轮、`Shift+PageUp/PageDown/Home/End`、右侧滚动条拖拽 |
| 鼠标上报 | 按 `?1000/?1002/?1003/?1006` 模式向 vim/tmux 等程序上报，SGR 与传统编码都支持 |
| 链接与路径 | `Ctrl+点击`：`http(s)://` 链接用浏览器打开；目录路径用文件管理器打开，文件路径打开其所在目录（支持 `~/`、相对当前目录、`:行号[:列号]` / `#L行号` 后缀） |
| 输入法 | cpui/winit 原生 `Ime` 事件（commit/preedit），预编辑串显示在左下角，候选框跟随终端光标 |
| 缩放 | `Ctrl+=` / `Ctrl+-` / `Ctrl+0`，状态栏按钮，字号持久化 |
| 设置 | 字号、回滚行数、主题（3 套）、Shell、自定义字体、光标闪烁、选中即复制、右键直接粘贴、命令通知开关与最短时长、OSC 52 剪贴板读写开关（写入默认开、上限 1 MiB；读取默认关） |
| 命令状态圆点 | 标签标题旁小圆点：黄=命令运行中、绿=完成（含空闲就绪）、红=非零退出/出错；悬停提示含退出码 |
| 命令结束通知 | 命令运行结束通过系统通知服务（`cpui-notify` / D-Bus）弹窗提醒，失败时标题带退出码；默认开启、最短时长 3 秒可配；点击通知聚焦窗口并切到对应标签 |
| 退出重连 | 进程退出后在该分页显示重连面板，可一键重连（保持标签与分页位置） |
| 状态栏 | 当前目录、终端尺寸、回滚行数、IME 上屏次数 |

还没做（按优先级）：

1. **OSC 8 超链接**（rio-vt 的 `Extras` 里有 hyperlink，需要接 `extras_table`；纯文本 URL/路径已支持 `Ctrl+点击`）
2. 右键菜单补充清屏/重置项与标签页右键菜单（`Shift+右键` 菜单已有复制/粘贴/全选/清除选区）
3. **标签拖拽排序**（Electron 版有，这里还没接）
4. **键位协议**：kitty keyboard protocol、`modifyOtherKeys`；当前是自实现的 cpui `Shortcut` 映射层
5. 块选择（Alt+拖选）
6. 中间键粘贴（cpui Linux 剪贴板只读 X11 `CLIPBOARD`，没有 PRIMARY selection 接口）
7. 内联图片（sixel / kitty graphics；rio-vt 支持，渲染层要自己画）
8. 分发打包（`.desktop` 与图标安装已由根目录 `install.sh` 处理）

已知限制：

- **剪贴板**：Wayland 会话下通过 `wl-clipboard`（`wl-paste` / `wl-copy`）读写 Wayland 剪贴板，同时仍写入 X11 `CLIPBOARD` 以兼容 XWayland 应用；未安装 `wl-clipboard` 或非 Wayland 会话时回退到 cpui 的 X11 实现。KDE Wayland 下 X11 与 Wayland 剪贴板可能互不同步（gterm 选中即复制会一直持有 X11 剪贴板，之后 Wayland 应用复制的新内容进不到 X11），因此 Wayland 会话以 Wayland 剪贴板为准。
- **OSC 52 读取默认关闭**：终端里的程序（包括 SSH 远端）默认不能读本机剪贴板，可在设置里打开；写入默认开启，超过 1 MiB 的内容会被忽略。
- **字体文件改动需重启**：cpui 的 `FontSet` 在启动时通过 `Options::fonts` 传入，运行中可即时改字号与主题，但替换自定义字体文件要重启 gterm。
- **设置里的 Shell / 回滚行数**对新开终端生效（应在创建会话时确定）。
- **命令状态检测**：本地 bash/zsh 自动注入 OSC 133 集成脚本（放在 `~/.config/gterm/shell-integration/`，不改用户的 `.bashrc`/`.zshrc`），精确上报开始与退出码；其它 shell 在 Linux 下回退用 `/proc/<pid>/stat` 前台进程组检测（无退出码时完成显示绿色）。SSH 会话若远端 shell 支持 OSC 133 也会上报状态。
- 本机 IME 中文组字上屏尚未做 fcitx5 端到端回归；输入编码与预编辑绘制路径已接通。

## 构建与运行

`rio-vt` 所属 workspace 声明 MSRV 1.96.1，所以用 stable（本机 1.98）：

```bash
cd gterm
cargo build --release
./target/release/gterm
```

依赖：`cpui 0.4.0`（当前用本机工作区路径 `../../cpui/crates/cpui`，含 IME/canvas 最新修复；
正式发布时可换成 crates.io 的 `cpui = "0.4"`）、`rio-vt 0.5.28`、`portable-pty 0.9`、`serde/serde_json`、
unix 下的 `libc`（关闭分页时给进程组发信号）。
Wayland 会话下可选依赖系统命令 `wl-clipboard`（`wl-paste` / `wl-copy`）读写 Wayland 剪贴板，缺少时回退 X11 剪贴板。

## 快捷键

| 快捷键 | 作用 |
|---|---|
| `Ctrl+Shift+T` | 新建本地终端 |
| `Ctrl+Shift+W` | 关闭当前标签（含其中全部分页，运行中会确认） |
| `Ctrl+Shift+K` | 关闭当前分页（若标签只剩一个分页则关闭标签） |
| `Ctrl+Shift+R` | 重新连接当前分页（运行中会先确认） |
| `Ctrl+Shift+D` | 在当前分页右侧新增分页（左右分页） |
| `Ctrl+Shift+E` | 在当前分页下方新增分页（上下分页） |
| `Ctrl+Shift+N` | 新建连接 |
| `Ctrl+Shift+P` | 设置 |
| `Ctrl+Shift+B` | 收起/展开侧边栏 |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | 下一个 / 上一个标签 |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | 放大 / 缩小 / 恢复默认字号 |
| `Ctrl+Shift+C` / `Ctrl+Insert` | 复制选区 |
| `Ctrl+C` | 有选区时复制选区；无选区时发送 SIGINT（`Ctrl+C` 中断命令） |
| 鼠标左键拖选 / 双击 / 三击 / `Shift+点击` / `Shift+拖动` | 普通选区（松开自动复制，可在设置关闭）/ 选词 / 选行 / 扩展选区 / 鼠标上报模式下强制本地选择 |
| 鼠标右键 | 直接粘贴剪贴板内容（默认；设置里可改为弹出菜单） |
| `Shift+鼠标右键` | 打开终端右键菜单：复制 / 粘贴 / 全选 / 清除选区 |
| `Ctrl+V` / `Ctrl+Shift+V` | 粘贴 |
| `Shift+PageUp/PageDown/Home/End` | 翻看回滚缓冲 |
| 标签上双击 / 中键 | 重命名 / 关闭 |

## 数据文件

| 路径 | 内容 |
|---|---|
| `~/.config/gterm/connections.json` | 连接列表（字段 `id/name/host/port/user/authType/keyPath`，与 Electron 版一致） |
| `~/.config/gterm/settings.json` | 设置 |
| `~/.config/gterm/shell-integration/` | 自动生成的 bash/zsh OSC 133 集成启动脚本 |
| `~/.config/xterm/connections.json` | 首次启动若 gterm 自己的配置不存在，会从这里导入一次 |

## 渲染

- 终端区是一个 cpui `custom_area`（`App::paint`），带 `revision`：终端内容、滚动位置、选区、光标闪烁相位、IME 预编辑串、主题/字号、缩放与字体版本都没变时不重绘；
- 绘制时先在状态锁内把可见网格拍成快照，锁外再画（读线程解析输出不会被绘制卡住）：
  - `Frame::metrics(Font::mono(font_size))` 得到统一格宽/基线；
  - 背景按连续同色段合并成矩形；
  - 文本逐格调用 `Frame::cell_char`（宽字符占 2 格，盒绘/块元素自动贴合像素网格，粗体/斜体由 `Font::bold/italic` 合成）；
  - 光标、滚动条、下划线/删除线、IME 预编辑串直接画在同一个 `Frame` 上。
- 不再维护 egui 时代的 `GridCache` 行形状缓存；字形缓存、文字排版和损伤重绘由 cpui 渲染器负责。
- 界面外壳（标签栏、侧栏、状态栏、弹窗、Toast）用 cpui 组件实现，主题由终端 `Palette` 派生。

## 代码结构

| 文件 | 职责 |
|---|---|
| `src/main.rs` | 入口、cpui `Options`（窗口尺寸、字体栈）、开发开关 |
| `src/app.rs` | 应用外壳：标签栏、分页渲染（cpui `resizable` 嵌套分栏）、侧边栏、弹窗、状态栏、快捷键、`Action` 分发、`App::ui/paint` |
| `src/layout.rs` | 标签内的分页布局树：左右/上下切分、删除塌缩 + 单测 |
| `src/session.rs` | 一个会话：PTY + rio-vt 状态 + 读取线程（cpui `Waker` 唤醒重绘）、尺寸联动、退出状态、标题、命令状态接入 |
| `src/cmdwatch.rs` | OSC 133 字节流过滤（跨块重组/剥离）、命令状态机（开始/耗时/退出码）、shell 集成脚本生成 + 单测 |
| `src/view.rs` | 终端网格绘制（cpui `Frame`）、度量、命中测试、滚动条几何 + 单测 |
| `src/input.rs` | cpui `Shortcut`/IME/粘贴 → 终端字节（键位、bracketed paste、鼠标协议）+ 单测 |
| `src/theme.rs` | 3 套配色、ANSI 颜色解析、cpui `FontSet` 与 `Theme` 派生 |
| `src/config.rs` | 连接与设置的读写、Electron 格式兼容 + 单测 |
| `src/dev.rs` | 开发辅助：自动探测与洪泛压测（`GTERM_PROBE` / `GTERM_FLOOD`） |

面板函数把用户意图收集成 `Action`，最后统一在 `apply_actions` 里改状态——
这样避免借用冲突，也让"一个操作"只有一条执行路径。

## 测试与验证

```bash
cargo test                                     # 69 项单测：输入编码、鼠标协议、配置兼容、分页布局树、配色、度量/命中、命令状态与 OSC 133、重绘版本号、唤醒合并、写线程不阻塞、关闭不阻塞、原子写入
GTERM_PROBE=1 cargo run                        # 自动执行探测命令并每 2s 打印 PTY/帧统计
GTERM_PROBE=1 GTERM_FLOOD=10000 cargo run      # 压力测试：灌入 1 万行带色中文输出
GTERM_TABS=3 GTERM_PROBE=1 cargo run           # 多标签
```

本机已实测通过的链路（KDE Wayland，debug 构建）：本地 shell 启动、带色/中文网格渲染、
真实键盘输入并执行命令、`Ctrl+C` 发送 SIGINT、X11 剪贴板粘贴（`xclip`）、
多标签与 `GTERM_FLOOD` 万行输出压力测试。

`GTERM_PROBE=1` 在连接列表为空时会往内存里塞两条示例连接（**不写盘**）。

`ui-test.sh` / `ui-test-key.sh` 用于 X11(XWayland) 下 `xdotool` 真实点击/按键后截图（`import -window`）。

## 踩过的坑（cpui 版）

- **Tab 被 cpui 焦点系统用于切换焦点**：终端聚焦时在 `App::ui` 开头用 `ui.take_key(Key::Tab)` 取走并写入 PTY，否则按 Tab 会跳去侧栏按钮。`take_key` 会连带删掉带 Ctrl/Shift 的 Tab 快捷键，所以只取无修饰键的 Tab，带 Ctrl 的留给标签切换。
- **`custom_area` 的 `revision`**：不带时每帧都重绘；带上后只有 revision 或位置变了才重绘。revision 必须覆盖所有会影响画面的状态（内容、滚动位置、选区、光标闪烁、预编辑串、主题字号、缩放、字体版本）。
- **portable-pty 的 `Child::kill()` 在 unix 上是 SIGHUP + 同步等 200ms 再 SIGKILL**：关闭分页不能直接调它（会卡 UI 线程），改成后台线程给 shell 的进程组发 SIGHUP、宽限 300ms 后 SIGKILL。
- **PTY 写入会阻塞**（子进程不读 stdin、缓冲写满）：键盘、粘贴和协议应答都交给专用写线程，读线程在持有状态锁时不再写 PTY。
- **Ctrl+C/X/A/Z 在 cpui 里是编辑键**：`input.shortcuts` 仍保留原始 `Ctrl+字符`；编码层自己把无 Shift 的 Ctrl+C 还原成 `0x03`、Ctrl+X 还原成 `0x18`，Ctrl+Shift+C 才是复制；粘贴由 cpui 把剪贴板文本放进 `Ime::text()` 并带 `pasted` 标志。
- **`Input` 按帧聚合**：`text` 与 `shortcuts` 分开给出，同帧内粘贴/按键与文本混排的极窄时序边界需要实测；普通输入和粘贴路径正常。
- **cpui `Frame` 裁剪**：绘制时把 `custom_area` 的 `rect` 作为 `clip` 传入，越界内容不会溢出到侧栏/状态栏。
- **rio-vt 历史行可能比当前列数短**：换过行宽后回滚旧内容时，按当前列数取格必须用 `row.inner.get(col)` 兜底。
- 依赖体量：cpui 自带渲染器/字体栈，比 egui 版更轻；首次编译仍会拉取 winit/wayland/x11/fontconfig 等平台依赖。

## 安装与旧数据迁移

原 Electron 版应用代码已从仓库移除。运行根目录的 `./install.sh` 会构建 release 二进制，
并生成 `~/.local/bin/gterm` 启动器与 `~/.local/share/applications/gterm.desktop` 桌面入口。

如果首次启动时 `~/.config/gterm/connections.json` 尚不存在，gterm 仍会从旧版遗留的
`~/.config/xterm/connections.json` 自动导入一次连接列表。
