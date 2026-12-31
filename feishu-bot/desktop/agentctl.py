#!/usr/bin/python3
"""桌面侧代理控制：在 tmux 面板里启动/输入/抓取各种 agent CLI。

本地可直接运行，也可以经 SSH 受限强制命令调用：
  ssh ... "list" / "new qwen /path" / "send fs-qwen-1" (文本走 stdin) / "capture fs-qwen-1" / "kill fs-qwen-1"
所有命令输出一行 JSON；capture 的屏幕内容放在 text 字段。
"""
import json
import os
import re
import shlex
import subprocess
import sys

PREFIX = "fs-"
CONFIG = os.environ.get("AGENTCTL_CONFIG") or os.path.expanduser("~/.config/agentctl/agents.json")
TMUX = "/usr/bin/tmux" if os.path.exists("/usr/bin/tmux") else "tmux"
ALLOWED_SSH = {"list", "new", "send", "capture", "kill", "exists", "key"}
KEY_RE = re.compile(r"^(Enter|Escape|Tab|BTab|Up|Down|Left|Right|PageUp|PageDown|Space|C-[a-z]|[A-Za-z0-9])$")
SESSION_OPTS = ("@agent", "@dir")


def fail(message):
    print(json.dumps({"ok": False, "error": message}, ensure_ascii=False))
    sys.exit(1)


def run_tmux(args, input_bytes=None):
    return subprocess.run(
        [TMUX] + args,
        input=input_bytes,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def load_config():
    try:
        with open(CONFIG, "r", encoding="utf-8") as f:
            cfg = json.load(f)
    except FileNotFoundError:
        fail(f"缺少配置文件 {CONFIG}")
    except json.JSONDecodeError as e:
        fail(f"配置文件 {CONFIG} 解析失败: {e}")
    if not isinstance(cfg.get("agents"), dict) or not cfg["agents"]:
        fail(f"{CONFIG} 里没有配置 agents")
    return cfg


def session_names():
    proc = run_tmux(["list-sessions", "-F", "#{session_name}"])
    if proc.returncode != 0:
        return []
    return [n for n in proc.stdout.decode("utf-8", "replace").splitlines() if n.startswith(PREFIX)]


def require_session(name):
    if not name.startswith(PREFIX) or name not in session_names():
        fail(f"会话不存在: {name}")
    return name


def show_option(name, option):
    proc = run_tmux(["show-options", "-t", name, "-qv", option])
    return proc.stdout.decode("utf-8", "replace").strip() if proc.returncode == 0 else ""


def pane_dead(name):
    proc = run_tmux(["display-message", "-p", "-t", name, "#{pane_dead}"])
    return proc.returncode != 0 or proc.stdout.decode().strip() == "1"


def pane_env(cfg):
    """sshd 起的 tmux server 环境很干净，补齐 agent CLI 需要的 PATH 等变量。"""
    env = {
        "PATH": cfg.get("path")
        or ":".join([
            "/home/andy/.local/bin",
            "/home/andy/.nvm/versions/node/v24.24.0/bin",
            "/home/andy/.kimi-code/bin",
            "/home/andy/.mimocode/bin",
            "/home/andy/.minimax-code/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
        ]),
        "HOME": os.path.expanduser("~"),
        "LANG": cfg.get("lang", "C.UTF-8"),
        "TERM": "xterm-256color",
    }
    for key in ("XDG_RUNTIME_DIR", "XDG_SESSION_TYPE", "COLORTERM", "WAYLAND_DISPLAY"):
        if key in os.environ:
            env[key] = os.environ[key]
    env.update(cfg.get("env") or {})
    return env


def cmd_list(cfg, argv):
    sessions = []
    for name in session_names():
        sessions.append({
            "name": name,
            "agent": show_option(name, "@agent"),
            "dir": show_option(name, "@dir"),
            "dead": pane_dead(name),
        })
    print(json.dumps({
        "ok": True,
        "agents": sorted(cfg["agents"]),
        "default_dir": cfg.get("default_dir", "~"),
        "sessions": sessions,
    }, ensure_ascii=False))


def next_session_name(agent):
    used = set(session_names())
    n = 1
    while f"{PREFIX}{agent}-{n}" in used:
        n += 1
    return f"{PREFIX}{agent}-{n}"


def cmd_new(cfg, argv):
    if not argv:
        fail("用法: new <agent> [dir]")
    agent = argv[0]
    spec = cfg["agents"].get(agent)
    if spec is None:
        fail(f"未知 agent: {agent}（可用: {', '.join(sorted(cfg['agents']))}）")
    directory = os.path.expanduser(argv[1] if len(argv) > 1 else (spec.get("dir") or cfg.get("default_dir", "~")))
    if not os.path.isdir(directory):
        fail(f"目录不存在: {directory}")
    cmd = spec["cmd"] if isinstance(spec["cmd"], list) else [spec["cmd"]]
    if not cmd:
        fail(f"agent {agent} 的 cmd 为空")
    name = next_session_name(agent)
    # tmux 3.8 的 new-session -e 对 PATH 不生效（其它变量可以），统一用 env 前缀传环境
    env_args = [f"{key}={value}" for key, value in pane_env(cfg).items()]
    launch = shlex.join(["env"] + env_args + cmd)
    args = ["new-session", "-d", "-s", name, "-c", directory, "-x", "160", "-y", "48", launch]
    proc = run_tmux(args)
    if proc.returncode != 0:
        fail(f"创建 tmux 会话失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    run_tmux(["set-option", "-t", name, "remain-on-exit", "on"])
    run_tmux(["set-option", "-t", name, "@agent", agent])
    run_tmux(["set-option", "-t", name, "@dir", directory])
    print(json.dumps({"ok": True, "name": name, "agent": agent, "dir": directory}, ensure_ascii=False))


def cmd_send(cfg, argv):
    if not argv:
        fail("用法: send <session>（文本从 stdin 读入）")
    name = require_session(argv[0])
    if pane_dead(name):
        fail(f"会话已结束: {name}")
    text = sys.stdin.buffer.read().decode("utf-8", "replace").rstrip("\n")
    if not text.strip():
        fail("发送内容为空")
    buffer_name = f"agentctl-{os.getpid()}"
    proc = run_tmux(["load-buffer", "-b", buffer_name, "-"], input_bytes=text.encode("utf-8"))
    if proc.returncode != 0:
        fail(f"load-buffer 失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    proc = run_tmux(["paste-buffer", "-p", "-d", "-b", buffer_name, "-t", name])
    if proc.returncode != 0:
        fail(f"paste-buffer 失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    proc = run_tmux(["send-keys", "-t", name, "Enter"])
    if proc.returncode != 0:
        fail(f"send-keys 失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    print(json.dumps({"ok": True, "session": name, "sent": len(text)}, ensure_ascii=False))


def cmd_capture(cfg, argv):
    if not argv:
        fail("用法: capture <session> [history_lines]")
    name = require_session(argv[0])
    args = ["capture-pane", "-p", "-J", "-t", name]
    if len(argv) > 1:
        try:
            history = int(argv[1])
        except ValueError:
            fail("history_lines 必须是整数")
        args += ["-S", f"-{max(history, 0)}"]
    proc = run_tmux(args)
    if proc.returncode != 0:
        fail(f"capture-pane 失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    print(json.dumps({
        "ok": True,
        "session": name,
        "dead": pane_dead(name),
        "text": proc.stdout.decode("utf-8", "replace"),
    }, ensure_ascii=False))


def cmd_key(cfg, argv):
    if len(argv) < 2:
        fail("用法: key <session> <键名>...")
    name = require_session(argv[0])
    keys = argv[1:]
    for key in keys:
        if not KEY_RE.match(key):
            fail(f"不支持的键: {key}")
    proc = run_tmux(["send-keys", "-t", name] + keys)
    if proc.returncode != 0:
        fail(f"send-keys 失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    print(json.dumps({"ok": True, "session": name, "keys": keys}, ensure_ascii=False))


def cmd_kill(cfg, argv):
    if not argv:
        fail("用法: kill <session>")
    name = require_session(argv[0])
    proc = run_tmux(["kill-session", "-t", name])
    if proc.returncode != 0:
        fail(f"kill-session 失败: {proc.stderr.decode('utf-8', 'replace').strip()}")
    print(json.dumps({"ok": True, "name": name}, ensure_ascii=False))


def cmd_exists(cfg, argv):
    if not argv:
        fail("用法: exists <session>")
    name = argv[0]
    ok = name.startswith(PREFIX) and name in session_names() and not pane_dead(name)
    print(json.dumps({"ok": ok, "name": name}, ensure_ascii=False))


COMMANDS = {
    "list": cmd_list,
    "new": cmd_new,
    "send": cmd_send,
    "capture": cmd_capture,
    "key": cmd_key,
    "kill": cmd_kill,
    "exists": cmd_exists,
}


def dispatch(argv):
    if not argv:
        fail("缺少子命令")
    command = argv[0]
    handler = COMMANDS.get(command)
    if handler is None:
        fail(f"未知子命令: {command}")
    handler(load_config(), argv[1:])


def main():
    if len(sys.argv) < 2:
        fail("用法: agentctl.py <list|new|send|capture|kill|exists> ... 或 agentctl.py ssh（SSH 强制命令）")
    if sys.argv[1] == "ssh":
        raw = os.environ.get("SSH_ORIGINAL_COMMAND", "").strip()
        if not raw:
            fail("SSH_ORIGINAL_COMMAND 为空")
        try:
            tokens = shlex.split(raw)
        except ValueError as e:
            fail(f"参数解析失败: {e}")
        if not tokens or tokens[0] not in ALLOWED_SSH:
            fail(f"不允许的 SSH 命令: {raw}")
        dispatch(tokens)
        return
    dispatch(sys.argv[1:])


if __name__ == "__main__":
    main()
