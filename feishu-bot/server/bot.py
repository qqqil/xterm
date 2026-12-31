#!/usr/bin/env python3
"""飞书机器人：经反向隧道 SSH 到桌面 tmux，驱动不同的 agent CLI。

用法：
  bot.py                启动飞书长连接（读配置文件）
  bot.py replay <文本>…  本地回放，不连飞书，输出直接打印到终端（用于自测）

配置文件路径取 FEISHU_BOT_CONFIG，默认 /etc/feishu-bot/config.json。
"""
import difflib
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import threading
import time
from collections import deque
from concurrent.futures import ThreadPoolExecutor

CONFIG_PATH = os.environ.get("FEISHU_BOT_CONFIG", "/etc/feishu-bot/config.json")
STATE_PATH = os.environ.get("FEISHU_BOT_STATE", "/var/lib/feishu-bot/state.json")
CHROME_PATTERNS = [
    r"Type your message",
    r"shift \+ tab",
    r"Auto mode",
    r"Ask Mcode",
    r"Prompt · Enter send",
    r"tab 切换模式",
    r"click a group summary",
    r"context:\s*\d+%",
    r"^➜",
    r"context files",
    r"^\s*❯?\s*\|?.*\bctrl\+p\b",
    r"^↑.*↓",
    r"Session:\s+session_",
    r"^┃\s*Build ·",
]
CHROME_RE = re.compile("|".join(CHROME_PATTERNS))


def log(message):
    print(time.strftime("%F %T"), message, flush=True)


def load_config():
    with open(CONFIG_PATH, "r", encoding="utf-8") as f:
        return json.load(f)


def load_state():
    try:
        with open(STATE_PATH, "r", encoding="utf-8") as f:
            return json.load(f)
    except (FileNotFoundError, json.JSONDecodeError):
        return {}


def save_state(state):
    os.makedirs(os.path.dirname(STATE_PATH), exist_ok=True)
    tmp = STATE_PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(state, f, ensure_ascii=False, indent=2)
    os.replace(tmp, STATE_PATH)


class DesktopError(Exception):
    pass


class Desktop:
    """通过受限 SSH 调桌面上的 agentctl.py（SSH_ORIGINAL_COMMAND + stdin 传文本）。"""

    def __init__(self, cfg):
        self.cfg = cfg
        self.timeout = cfg.get("timeout", 20)

    def call(self, args, stdin_text=None):
        ssh = [
            "ssh", "-i", self.cfg["key"], "-p", str(self.cfg["port"]),
            "-o", "BatchMode=yes", "-o", "ConnectTimeout=8",
            "-o", "StrictHostKeyChecking=accept-new",
            "-o", "LogLevel=ERROR",
            f"{self.cfg['user']}@{self.cfg['host']}",
            shlex.join(args),
        ]
        try:
            proc = subprocess.run(
                ssh, input=stdin_text, text=True,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=self.timeout,
            )
        except subprocess.TimeoutExpired:
            raise DesktopError(f"桌面命令超时: {args[0]}")
        out = proc.stdout.strip()
        if not out:
            err = proc.stderr.strip() or f"退出码 {proc.returncode}"
            raise DesktopError(f"桌面命令失败 ({args[0]}): {err}")
        try:
            data = json.loads(out.splitlines()[-1])
        except json.JSONDecodeError:
            raise DesktopError(f"桌面返回无法解析: {out[:200]}")
        if not data.get("ok"):
            raise DesktopError(data.get("error", "未知错误"))
        return data

    def list(self):
        return self.call(["list"])

    def new(self, agent, directory=None):
        return self.call(["new", agent] + ([directory] if directory else []))

    def send(self, session, text):
        return self.call(["send", session], stdin_text=text)

    def capture(self, session, history=None):
        return self.call(["capture", session] + ([str(history)] if history else []))

    def key(self, session, keys):
        return self.call(["key", session] + list(keys))

    def kill(self, session):
        return self.call(["kill", session])

    def exists(self, session):
        return self.call(["exists", session]).get("ok", False)


def norm_hash(text):
    """去掉装饰符号与空白后取哈希：忽略 TUI 动画/边框的抖动。"""
    compact = "".join(re.findall(r"[0-9A-Za-z\u4e00-\u9fff]+", text))
    return hashlib.md5(compact.encode("utf-8")).hexdigest()


def has_content(line):
    return bool(re.search(r"[0-9A-Za-z\u4e00-\u9fff]", line))


def extract_new(before, after, echoes=()):
    """取出 after 相对 before 新增/变化的行，并滤掉 TUI 固定装饰与状态栏。"""
    bl = [l.rstrip() for l in before.splitlines()]
    al = [l.rstrip() for l in after.splitlines()]
    matcher = difflib.SequenceMatcher(None, bl, al, autojunk=False)
    new_lines = []
    for tag, _i1, _i2, j1, j2 in matcher.get_opcodes():
        if tag in ("replace", "insert"):
            new_lines.extend(al[j1:j2])
    out = []
    for line in new_lines:
        stripped = line.strip()
        if not stripped or not has_content(stripped) or CHROME_RE.search(stripped):
            continue
        if any(stripped.lstrip("❯›> ").strip() == e.strip() for e in echoes if e.strip()):
            continue
        out.append(stripped)
    return "\n".join(out)


def chunk_text(text, limit):
    text = text.strip()
    if len(text) <= limit:
        return [text]
    chunks = []
    while text and len(chunks) < 20:
        chunks.append(text[:limit])
        text = text[limit:]
    if text:
        chunks[-1] += "\n…（内容过长已截断，可发 /capture 查看完整屏幕）"
    return chunks


class Watcher(threading.Thread):
    """盯住一个 tmux 会话：屏幕有新内容且静默后，把新输出推给飞书。"""

    def __init__(self, bot, open_id, chat_id, session):
        super().__init__(daemon=True)
        self.bot = bot
        self.open_id = open_id
        self.chat_id = chat_id
        self.session = session
        self.base_text = None
        self.last_hash = None
        self.last_change = time.time()
        self.pending = False
        self.pending_since = None
        self.notified_slow = False
        self.echoes = deque(maxlen=8)
        self.stop_event = threading.Event()

    def prime(self, captured_text):
        self.base_text = captured_text
        self.last_hash = norm_hash(captured_text)

    def register_pending(self, text):
        self.pending = True
        self.pending_since = time.time()
        self.notified_slow = False
        self.last_change = time.time()
        self.echoes.append(text)

    def run(self):
        cfg = self.bot.cfg
        interval = cfg.get("poll_interval", 0.5)
        idle = cfg.get("idle_seconds", 3.0)
        slow_notice = cfg.get("slow_notice_seconds", 15)
        hard_timeout = cfg.get("hard_timeout_seconds", 1800)
        max_chars = cfg.get("max_reply_chars", 3000)
        while not self.stop_event.is_set():
            time.sleep(interval)
            try:
                data = self.bot.desktop.capture(self.session)
            except DesktopError as e:
                if "不存在" in str(e):
                    self.bot.drop_watcher(self.session, self)
                    return
                continue
            text = data["text"].rstrip()
            dead = data.get("dead", False)
            h = norm_hash(text)
            now = time.time()
            if h != self.last_hash:
                self.last_hash = h
                self.last_change = now
                if self.base_text is not None and not self.pending:
                    self.pending = True
                    self.pending_since = now
                    self.notified_slow = False
                continue
            if not self.pending:
                if dead:
                    self.bot.drop_watcher(self.session, self)
                    return
                continue
            if self.pending_since and now - self.pending_since > hard_timeout:
                self.bot.reply(self.open_id, self.chat_id, "⏱ 等待回复超时，之后有新输出仍会推送（/capture 可看当前屏幕）")
                self.base_text = text
                self.pending = False
                self.stop_event.set()
                self.bot.drop_watcher(self.session, self)
                return
            if now - self.last_change >= idle and now - self.pending_since >= 1.0:
                fresh = extract_new(self.base_text or "", text, self.echoes)
                if fresh:
                    self.bot.deliver(self.open_id, self.chat_id, self.session, fresh, max_chars)
                elif dead:
                    self.bot.reply(self.open_id, self.chat_id, f"（会话 {self.session} 已结束）")
                self.base_text = text
                self.pending = False
                self.notified_slow = False
                if dead:
                    self.stop_event.set()
                    self.bot.drop_watcher(self.session, self)
                    return
            elif not self.notified_slow and now - self.pending_since >= slow_notice:
                self.notified_slow = True
                self.bot.reply(self.open_id, self.chat_id, "⏳ 还在运行，完成后会把新输出发过来")

    def stop(self):
        self.stop_event.set()


class Bot:
    def __init__(self, cfg, sender, desktop=None):
        self.cfg = cfg
        self.sender = sender
        self.desktop = desktop or Desktop(cfg["desktop"])
        self.state = load_state()
        self.watchers = {}
        self.watchers_lock = threading.Lock()
        self.pool = ThreadPoolExecutor(max_workers=4)
        self.seen_events = deque(maxlen=512)
        self.seen_lock = threading.Lock()
        # 启动时校验桌面可达，仅记录日志
        try:
            info = self.desktop.list()
            log(f"桌面可达，agents={info.get('agents')}")
        except Exception as e:
            log(f"桌面暂时不可达：{e}")

    # ---------- 回复通道 ----------
    def reply(self, open_id, chat_id, text):
        for chunk in chunk_text(text, self.cfg.get("max_reply_chars", 3000)):
            self.sender.send(chat_id, chunk)

    def deliver(self, open_id, chat_id, session, fresh, max_chars):
        text = fresh
        if len(text) > max_chars * 4:
            text = text[-(max_chars * 4):]
            text = "…（前部截断）\n" + text
        self.reply(open_id, chat_id, f"【{session}】\n{text}")

    # ---------- 会话状态 ----------
    def active_session(self, open_id):
        return self.state.get(open_id, {}).get("active")

    def set_active(self, open_id, session):
        entry = self.state.setdefault(open_id, {})
        entry["active"] = session
        save_state(self.state)

    def drop_watcher(self, session, watcher):
        with self.watchers_lock:
            if self.watchers.get(session) is watcher:
                del self.watchers[session]

    def get_or_create_watcher(self, open_id, chat_id, session, before_text):
        with self.watchers_lock:
            watcher = self.watchers.get(session)
            if watcher is None or not watcher.is_alive():
                watcher = Watcher(self, open_id, chat_id, session)
                watcher.prime(before_text)
                self.watchers[session] = watcher
                watcher.start()
            elif watcher.open_id != open_id or watcher.chat_id != chat_id:
                # 换了聊天入口，后续输出改发到新入口
                watcher.open_id, watcher.chat_id = open_id, chat_id
            return watcher

    def session_info(self, session):
        info = self.desktop.list()
        for s in info.get("sessions", []):
            if s["name"] == session:
                return s
        return None

    def live_sessions(self, agent=None):
        info = self.desktop.list()
        sessions = [s for s in info.get("sessions", []) if not s.get("dead")]
        if agent:
            sessions = [s for s in sessions if s.get("agent") == agent]
        return info, sessions

    def new_session(self, agent, directory=None):
        data = self.desktop.new(agent, directory)
        time.sleep(self.cfg.get("new_session_wait", 2.5))
        return data

    # ---------- 消息入口 ----------
    def on_feishu_message(self, data):
        try:
            event = data.event
            event_id = getattr(getattr(data, "header", None), "event_id", "") or str(time.time())
            with self.seen_lock:
                if event_id in self.seen_events:
                    return
                self.seen_events.append(event_id)
            message = event.message
            sender = event.sender
            open_id = sender.sender_id.open_id
            sender_type = getattr(sender, "sender_type", "user")
            if sender_type != "user":
                return
            allowed = self.cfg.get("allowed_open_ids") or []
            if open_id not in allowed:
                if not allowed:
                    log(f"未配置白名单，收到 open_id={open_id}")
                    self.sender.send(message.chat_id, f"未授权。你的 open_id 是 {open_id}，请把它加入配置的 allowed_open_ids 后重启服务。")
                else:
                    log(f"忽略未授权用户 open_id={open_id}")
                return
            if message.message_type != "text":
                self.sender.send(message.chat_id, "目前只支持文本消息")
                return
            content = json.loads(message.content or "{}")
            text = (content.get("text") or "").strip()
            # 群聊里 @机器人 的消息文本前面带 @_user_1 占位
            text = re.sub(r"@_user_\d+\s*", "", text).strip()
            if not text:
                return
            self.pool.submit(self.handle_text, open_id, message.chat_id, text)
        except Exception as e:
            log(f"处理事件出错: {e!r}")

    def handle_text(self, open_id, chat_id, text):
        try:
            if text.startswith("/") or text.startswith("／"):
                self.handle_command(open_id, chat_id, text[1:].replace("／", "/"))
                return
            self.handle_plain(open_id, chat_id, text)
        except DesktopError as e:
            self.reply(open_id, chat_id, f"桌面错误：{e}")
        except Exception as e:
            log(f"handle_text 异常: {e!r}")
            self.reply(open_id, chat_id, f"内部错误：{e}")

    # ---------- 普通消息 ----------
    def handle_plain(self, open_id, chat_id, text):
        session = self.active_session(open_id)
        if not session:
            self.reply(open_id, chat_id, "还没选 agent。发 /agents 看列表，/use <名字> 选一个，或 /new <名字> 开新会话。")
            return
        info = self.session_info(session)
        if info is None or info.get("dead"):
            self.reply(open_id, chat_id, f"会话 {session} 不存在或已结束。发 /use <agent> 重新开一个，或 /sessions 查看。")
            return
        before = self.desktop.capture(session)["text"].rstrip()
        watcher = self.get_or_create_watcher(open_id, chat_id, session, before)
        watcher.register_pending(text)
        self.desktop.send(session, text)

    # ---------- 命令 ----------
    def handle_command(self, open_id, chat_id, raw):
        parts = raw.split()
        if not parts:
            self.reply(open_id, chat_id, HELP)
            return
        cmd = parts[0].lower()
        args = parts[1:]
        if cmd in ("help", "h", "?"):
            self.reply(open_id, chat_id, HELP)
        elif cmd == "agents":
            info = self.desktop.list()
            active = self.active_session(open_id)
            current_agent = None
            if active:
                for s in info.get("sessions", []):
                    if s["name"] == active:
                        current_agent = s.get("agent")
            lines = [f"可用 agent：{', '.join(info.get('agents', []))}",
                     f"默认目录：{info.get('default_dir')}",
                     f"当前 agent：{current_agent or '未选择'}"]
            self.reply(open_id, chat_id, "\n".join(lines))
        elif cmd == "sessions":
            info, sessions = self.live_sessions()
            active = self.active_session(open_id)
            if not sessions:
                self.reply(open_id, chat_id, "没有运行中的会话。发 /new <agent> 开一个。")
                return
            lines = []
            for s in sessions:
                mark = "★ " if s["name"] == active else "  "
                lines.append(f"{mark}{s['name']}  ({s.get('agent')}, {s.get('dir')})")
            self.reply(open_id, chat_id, "会话（★ 为当前）：\n" + "\n".join(lines))
        elif cmd == "use":
            self.cmd_use(open_id, chat_id, args)
        elif cmd == "new":
            self.cmd_new(open_id, chat_id, args)
        elif cmd == "kill":
            self.cmd_kill(open_id, chat_id, args)
        elif cmd == "capture":
            self.cmd_capture(open_id, chat_id, args)
        elif cmd == "key":
            self.cmd_key(open_id, chat_id, args)
        else:
            self.reply(open_id, chat_id, f"未知命令 /{cmd}\n\n{HELP}")

    def cmd_use(self, open_id, chat_id, args):
        if not args:
            session = self.active_session(open_id)
            self.reply(open_id, chat_id, f"当前会话：{session or '未选择'}")
            return
        target = args[0]
        info, sessions = self.live_sessions()
        if target.startswith("fs-"):
            match = [s for s in sessions if s["name"] == target]
            if not match:
                self.reply(open_id, chat_id, f"会话不存在或已结束：{target}")
                return
            chosen = match[0]
        elif target in info.get("agents", []):
            match = sorted(
                [s for s in sessions if s.get("agent") == target],
                key=lambda s: int(s["name"].rsplit("-", 1)[-1]) if s["name"].rsplit("-", 1)[-1].isdigit() else 0,
            )
            if match:
                chosen = match[-1]
            else:
                chosen = self.new_session(target)
                self.reply(open_id, chat_id, f"已新建会话 {chosen['name']}（{target}，{chosen['dir']}）")
        else:
            self.reply(open_id, chat_id, f"未知 agent/会话：{target}\n可用 agent：{', '.join(info.get('agents', []))}")
            return
        self.set_active(open_id, chosen["name"])
        self.reply(open_id, chat_id, f"当前 agent：{chosen['agent']}\n当前会话：{chosen['name']}（目录 {chosen['dir']}）\n直接发消息即可对话。")

    def cmd_new(self, open_id, chat_id, args):
        if not args:
            self.reply(open_id, chat_id, "用法：/new <agent> [目录]")
            return
        agent = args[0]
        directory = args[1] if len(args) > 1 else None
        info = self.desktop.list()
        if agent not in info.get("agents", []):
            self.reply(open_id, chat_id, f"未知 agent：{agent}\n可用：{', '.join(info.get('agents', []))}")
            return
        data = self.new_session(agent, directory)
        self.set_active(open_id, data["name"])
        self.reply(open_id, chat_id, f"已新建并切换到 {data['name']}（{agent}，{data['dir']}）。直接发消息即可对话。")

    def cmd_kill(self, open_id, chat_id, args):
        session = args[0] if args else self.active_session(open_id)
        if not session:
            self.reply(open_id, chat_id, "没有可关闭的会话")
            return
        self.desktop.kill(session)
        with self.watchers_lock:
            watcher = self.watchers.pop(session, None)
        if watcher:
            watcher.stop()
        if self.active_session(open_id) == session:
            self.set_active(open_id, None)
        self.reply(open_id, chat_id, f"已关闭会话 {session}")

    def cmd_capture(self, open_id, chat_id, args):
        session = args[0] if args else self.active_session(open_id)
        if not session:
            self.reply(open_id, chat_id, "没有当前会话，用法：/capture [会话名]")
            return
        data = self.desktop.capture(session)
        text = data["text"].rstrip()
        lines = [l.rstrip() for l in text.splitlines() if l.strip()]
        body = "\n".join(lines[-80:])
        if len(body) > 4000:
            body = "…（只保留末尾）\n" + body[-4000:]
        suffix = "\n（会话已结束）" if data.get("dead") else ""
        self.reply(open_id, chat_id, f"屏幕 {session}：\n{body}{suffix}")

    def cmd_key(self, open_id, chat_id, args):
        if not args:
            self.reply(open_id, chat_id, "用法：/key Enter 或 /key Down Enter（发给当前会话）")
            return
        session = self.active_session(open_id)
        if not session:
            self.reply(open_id, chat_id, "没有当前会话")
            return
        try:
            before = self.desktop.capture(session)["text"].rstrip()
            watcher = self.get_or_create_watcher(open_id, chat_id, session, before)
            watcher.register_pending("")
            data = self.desktop.key(session, args)
        except DesktopError as e:
            self.reply(open_id, chat_id, f"按键失败：{e}")
            return
        self.reply(open_id, chat_id, f"已发送按键：{' '.join(data.get('keys', args))} → {session}")

    # ---------- 回放自测 ----------
    def replay(self, texts, wait_seconds=60):
        open_id = (self.cfg.get("allowed_open_ids") or ["replay"])[0]
        chat_id = "replay"
        for text in texts:
            print(f"\n>>> {text}", flush=True)
            if text.startswith("/") or text.startswith("／"):
                self.handle_text(open_id, chat_id, text)
                time.sleep(0.5)
                continue
            self.handle_plain(open_id, chat_id, text)
            deadline = time.time() + wait_seconds
            while time.time() < deadline:
                time.sleep(0.5)
                watcher = self.watchers.get(self.active_session(open_id) or "")
                if watcher is None or not watcher.pending:
                    break


HELP = """命令：
/agents — 看可用 agent
/use <agent|会话名> — 选 agent（没有存活会话时自动新建）或切到已有会话
/new <agent> [目录] — 新建并切到新会话
/sessions — 列出运行中的会话
/capture [会话名] — 拉取当前屏幕末尾
/key <键…> — 给当前会话发按键（Enter/Escape/Tab/Up/Down/…）
/kill [会话名] — 关闭会话
直接发文字 — 发给当前 agent，完成后把新输出推回来"""


class FeishuSender:
    def __init__(self, cfg):
        import lark_oapi as lark
        self.lark = lark
        feishu = cfg["feishu"]
        self.client = (
            lark.Client.builder()
            .app_id(feishu["app_id"])
            .app_secret(feishu["app_secret"])
            .log_level(lark.LogLevel.WARNING)
            .build()
        )
        self.open_ids = cfg.get("allowed_open_ids") or []
        self.last_chat = {}

    def send(self, chat_id, text):
        from lark_oapi.api.im.v1 import CreateMessageRequest, CreateMessageRequestBody
        body = (
            CreateMessageRequestBody.builder()
            .receive_id(chat_id)
            .msg_type("text")
            .content(json.dumps({"text": text}, ensure_ascii=False))
            .build()
        )
        request = (
            CreateMessageRequest.builder()
            .receive_id_type("chat_id")
            .request_body(body)
            .build()
        )
        response = self.client.im.v1.message.create(request)
        if not response.success():
            log(f"发送失败 code={response.code} msg={response.msg}")

    def close(self):
        pass


class ReplaySender:
    def send(self, chat_id, text):
        print(f"<<< [回复] {text}", flush=True)

    def close(self):
        pass


def main():
    cfg = load_config()
    args = sys.argv[1:]
    if args and args[0] == "replay":
        bot = Bot(cfg, ReplaySender())
        bot.replay(args[1:] or ["/agents"])
        return
    import lark_oapi as lark
    sender = FeishuSender(cfg)
    bot = Bot(cfg, sender)

    def on_message(data):
        bot.on_feishu_message(data)

    handler = (
        lark.EventDispatcherHandler.builder("", "")
        .register_p2_im_message_receive_v1(on_message)
        .build()
    )
    ws_client = lark.ws.Client(
        cfg["feishu"]["app_id"],
        cfg["feishu"]["app_secret"],
        log_level=lark.LogLevel.INFO,
        event_handler=handler,
    )
    log("飞书长连接启动中…")
    ws_client.start()


if __name__ == "__main__":
    main()
