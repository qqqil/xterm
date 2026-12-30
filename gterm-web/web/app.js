'use strict';

(() => {
  const TOKEN_KEY = 'gterm-web.token';
  const SESSION_KEY = 'gterm-web.session';
  const FONT_KEY = 'gterm-web.fontSize';
  // 与服务端 tmux::valid_session_name 一致：不能以 - 开头
  const SESSION_RE = /^[A-Za-z0-9_][A-Za-z0-9_-]{0,31}$/;
  const FONT = 'ui-monospace, "SF Mono", Menlo, Consolas, "DejaVu Sans Mono", "Noto Sans Mono CJK SC", "Noto Sans SC", "Source Han Sans SC", monospace';
  // 与桌面 gterm 的 gterm-dark 主题一致
  const THEME = {
    background: '#1b1b1f', foreground: '#d8d8d8', cursor: '#c8c8c8', selectionBackground: '#334455',
    black: '#1b1b1f', red: '#cc4043', green: '#4caf50', yellow: '#c0a36b', blue: '#348add', magenta: '#a85fd0', cyan: '#22a5a5', white: '#c8c8c8',
    brightBlack: '#6b6b74', brightRed: '#ff6b6b', brightGreen: '#8cd87c', brightYellow: '#ffd766', brightBlue: '#74b8ff', brightMagenta: '#d49aff', brightCyan: '#5cd8d8', brightWhite: '#ffffff',
  };
  const STATUS_LABEL = { connecting: '连接中', connected: '已连接', reconnecting: '重连中', disconnected: '已断开', ended: '会话已结束' };
  const OVERLAY_TITLE = { token: '需要访问令牌', ended: '会话已结束', error: '出错了', reconnecting: '连接已断开' };
  const OVERLAY_HINT = {
    token: '令牌只保存在这台设备的浏览器里，之后打开不再询问。',
    ended: 'tmux 会话仍然留在服务器上，重新接入就能继续。',
    error: '',
    reconnecting: '',
  };
  const ARROW_LABEL = { D: '左', A: '上', B: '下', C: '右' };

  const $ = (id) => document.getElementById(id);
  const clamp = (value, low, high) => Math.min(high, Math.max(low, value));
  const store = {
    get(key) { try { return localStorage.getItem(key); } catch (_) { return null; } },
    set(key, value) { try { localStorage.setItem(key, value); } catch (_) { /* 隐私模式下可能不可用 */ } },
    del(key) { try { localStorage.removeItem(key); } catch (_) { /* 同上 */ } },
  };

  // ---------- 地址栏参数：令牌只出现一次，随后存进本机并从地址栏抹掉 ----------
  const params = new URLSearchParams(location.search);
  let token = params.get('token') || store.get(TOKEN_KEY) || '';
  if (params.has('token')) {
    if (token) store.set(TOKEN_KEY, token);
    params.delete('token');
    const rest = params.toString();
    history.replaceState(null, '', location.pathname + (rest ? '?' + rest : ''));
  }
  let session = params.get('session') || store.get(SESSION_KEY) || '';
  // 会话名先在本地按服务端的规则校验：不合法就当没给。
  // 否则握手会被拒（400），客户端分不清是网络问题还是参数问题，只能一直重连。
  if (session && !SESSION_RE.test(session)) {
    session = '';
    params.delete('session');
    const left = params.toString();
    history.replaceState(null, '', location.pathname + (left ? '?' + left : ''));
  }

  // ---------- 覆盖层 / 状态 / 提示 ----------
  let overlayKind = '';
  let toastTimer = 0;

  function showOverlay(kind, message) {
    overlayKind = kind;
    $('overlay-title').textContent = OVERLAY_TITLE[kind] || '';
    $('overlay-msg').textContent = message || OVERLAY_HINT[kind] || '';
    $('token-row').hidden = kind !== 'token';
    $('overlay-btn').hidden = false;
    $('overlay-btn').textContent = kind === 'token' ? '连接' : kind === 'reconnecting' ? '立即重连' : '重新接入';
    $('overlay').hidden = false;
    if (kind === 'token') {
      $('token-input').value = '';
      setTimeout(() => $('token-input').focus(), 50);
    }
  }

  function hideOverlay() {
    overlayKind = '';
    $('overlay').hidden = true;
  }

  function setStatus(state) {
    const dot = $('status');
    dot.className = state;
    dot.title = STATUS_LABEL[state] || state;
    dot.setAttribute('aria-label', STATUS_LABEL[state] || state);
  }

  function toast(message) {
    const el = $('toast');
    el.textContent = message;
    el.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { el.hidden = true; }, 4000);
  }

  // ---------- 终端 ----------
  const smallScreen = Math.min(screen.width, screen.height) < 600;
  let fontSize = clamp(parseInt(store.get(FONT_KEY), 10) || (smallScreen ? 12 : 14), 8, 28);

  let term;
  let fit;
  try {
    term = new Terminal({
      cursorBlink: true,
      fontSize,
      fontFamily: FONT,
      scrollback: 3000,
      theme: THEME,
      drawBoldTextInBrightColors: true,
    });
    fit = new FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open($('terminal'));
  } catch (err) {
    showOverlay('error', '终端组件加载失败：' + (err && err.message ? err.message : String(err)));
    $('overlay-btn').hidden = true;
    return;
  }

  if (term.textarea) {
    // 关掉输入法的自动首字母大写、纠错和候选词，否则会被塞进命令行
    const textarea = term.textarea;
    textarea.setAttribute('autocapitalize', 'off');
    textarea.setAttribute('autocomplete', 'off');
    textarea.setAttribute('autocorrect', 'off');
    textarea.setAttribute('spellcheck', 'false');
    textarea.setAttribute('enterkeyhint', 'enter');
  }

  // ---------- 连接 ----------
  let ws = null;
  let retry = 0;
  let retryTimer = 0;
  let ended = false;
  let fatal = false;
  let connectedOnce = false;
  let wakeLock = null;
  const encoder = new TextEncoder();

  function sendBytes(bytes) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(bytes);
  }

  function sendText(text) {
    sendBytes(encoder.encode(text));
  }

  function sendControl(message) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(message));
  }

  function wsUrl() {
    const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const query = new URLSearchParams({ token });
    if (session) query.set('session', session);
    return scheme + '//' + location.host + '/ws?' + query;
  }

  async function verify() {
    try {
      const response = await fetch('/api/sessions', { cache: 'no-store', headers: { Authorization: 'Bearer ' + token } });
      if (response.status === 401) return 'auth';
      if (response.status === 429) return 'blocked';
      return 'ok';
    } catch (_) {
      return 'offline';
    }
  }

  function connect() {
    clearTimeout(retryTimer);
    if (!token) {
      showOverlay('token');
      return;
    }
    if (ws && ws.readyState !== WebSocket.CLOSING && ws.readyState !== WebSocket.CLOSED) return;

    setStatus('connecting');
    const sock = new WebSocket(wsUrl());
    sock.binaryType = 'arraybuffer';
    ws = sock;

    sock.onopen = () => {
      if (ws !== sock) return;
      retry = 0;
      ended = false;
      fatal = false;
      setStatus('connected');
      hideOverlay();
      term.reset();
      refit(true);
      acquireWakeLock();
      // 断线重连后把焦点还给终端；首次打开不抢，免得手机上自动弹软键盘
      if (connectedOnce) term.focus();
      connectedOnce = true;
    };

    sock.onmessage = (event) => {
      if (ws !== sock) return;
      if (typeof event.data !== 'string') {
        term.write(new Uint8Array(event.data));
        return;
      }
      let message;
      try { message = JSON.parse(event.data); } catch (_) { return; }
      onControl(message);
    };

    sock.onclose = () => {
      if (ws !== sock) return;
      ws = null;
      onClosed();
    };

    sock.onerror = () => {};
  }

  function onControl(message) {
    switch (message.type) {
      case 'hello':
        if (message.session) {
          session = message.session;
          store.set(SESSION_KEY, session);
        }
        $('session-name').textContent = session || '…';
        if (!message.shared) toast('没有 tmux：当前会话不共享，连接断开就结束');
        break;
      case 'exit':
        ended = true;
        break;
      case 'error':
        fatal = true;
        showOverlay('error', message.message || '服务端出错');
        break;
      default:
        break;
    }
  }

  function onClosed() {
    releaseWakeLock();
    if (fatal) {
      setStatus('disconnected');
      return;
    }
    if (ended) {
      setStatus('ended');
      showOverlay('ended');
      return;
    }
    setStatus('reconnecting');
    verify().then((state) => {
      if (state === 'auth') {
        store.del(TOKEN_KEY);
        token = '';
        setStatus('disconnected');
        showOverlay('token', '令牌无效或已失效，请重新输入。');
      } else if (state === 'blocked') {
        setStatus('disconnected');
        showOverlay('error', '失败次数过多，请一分钟后再试。');
      } else {
        const delay = Math.min(15000, 1000 * Math.pow(2, retry++)) + Math.random() * 500;
        showOverlay('reconnecting', Math.max(1, Math.round(delay / 1000)) + ' 秒后自动重连…');
        retryTimer = setTimeout(connect, delay);
      }
    });
  }

  // ---------- 布局：软键盘弹出时按可视区域高度重排 ----------
  let lastCols = 0;
  let lastRows = 0;
  let refitFrame = 0;
  let forcePending = false;

  function refitNow() {
    const wrap = $('terminal-wrap');
    if (!wrap.clientWidth || !wrap.clientHeight) return;
    try { fit.fit(); } catch (_) { return; }
    if (forcePending || term.cols !== lastCols || term.rows !== lastRows) {
      lastCols = term.cols;
      lastRows = term.rows;
      sendControl({ type: 'resize', cols: term.cols, rows: term.rows });
    }
    forcePending = false;
  }

  function refit(force) {
    forcePending = forcePending || Boolean(force);
    cancelAnimationFrame(refitFrame);
    refitFrame = requestAnimationFrame(refitNow);
  }

  function updateViewport() {
    const height = window.visualViewport ? window.visualViewport.height : window.innerHeight;
    document.documentElement.style.setProperty('--app-height', height + 'px');
    refit();
  }

  // ---------- 输入：粘滞的 Ctrl / Alt ----------
  const mods = { ctrl: false, alt: false };

  function syncMods() {
    for (const button of $('keys').querySelectorAll('button[data-mod]')) {
      button.classList.toggle('armed', mods[button.dataset.mod]);
    }
  }

  function clearMods() {
    mods.ctrl = false;
    mods.alt = false;
    syncMods();
  }

  function ctrlCode(ch) {
    const code = ch.toUpperCase().charCodeAt(0);
    if (code >= 65 && code <= 90) return String.fromCharCode(code - 64);
    switch (ch) {
      case ' ': case '@': return '\x00';
      case '[': return '\x1b';
      case '\\': return '\x1c';
      case ']': return '\x1d';
      case '^': return '\x1e';
      case '_': case '/': return '\x1f';
      case '?': return '\x7f';
      case '2': return '\x00';
      case '3': return '\x1b';
      case '4': return '\x1c';
      case '5': return '\x1d';
      case '6': return '\x1e';
      case '7': return '\x1f';
      case '8': return '\x7f';
      default: return null;
    }
  }

  // 把粘滞的修饰键套到下一次输入上；粘贴、输入法上屏等多字符输入不受影响
  function applyMods(data) {
    if (!mods.ctrl && !mods.alt) return data;
    if (data.length !== 1) {
      clearMods();
      return data;
    }
    let out = data;
    if (mods.ctrl) {
      const code = ctrlCode(data);
      if (code === null) {
        clearMods();
        return data;
      }
      out = code;
    }
    if (mods.alt) out = '\x1b' + out;
    clearMods();
    return out;
  }

  function appCursorKeys() {
    try { return Boolean(term.modes && term.modes.applicationCursorKeysMode); } catch (_) { return false; }
  }

  function arrowSeq(letter) {
    const param = (mods.ctrl ? 5 : 0) | (mods.alt ? 3 : 0);
    const seq = param ? '\x1b[1;' + param + letter : (appCursorKeys() ? '\x1bO' : '\x1b[') + letter;
    clearMods();
    return seq;
  }

  term.onData((data) => sendText(applyMods(data)));
  term.onBinary((data) => {
    const bytes = new Uint8Array(data.length);
    for (let i = 0; i < data.length; i++) bytes[i] = data.charCodeAt(i) & 0xff;
    sendBytes(bytes);
  });

  // ---------- 触摸滑动 → 滚轮 ----------
  // xterm.js 自己不处理触摸滑动。这里在手指位置合成滚轮事件，交给 xterm.js：
  // 没开鼠标上报时它滚自己的回滚缓冲；开了就按当前编码发给程序
  // （tmux 里 mouse on 时就是滚历史）。
  const SWIPE_STEP = 24;
  let swipe = null;

  function wheelTarget(x, y) {
    const hit = document.elementFromPoint(x, y);
    if (hit && term.element && term.element.contains(hit)) return hit;
    return (term.element && term.element.querySelector('.xterm-screen')) || term.element;
  }

  function onTouchStart(event) {
    swipe = event.touches.length === 1
      ? { id: event.touches[0].identifier, y: event.touches[0].clientY, moved: 0 }
      : null;
  }

  function onTouchMove(event) {
    if (!swipe) return;
    let touch = null;
    for (const candidate of event.touches) {
      if (candidate.identifier === swipe.id) {
        touch = candidate;
        break;
      }
    }
    if (!touch) return;
    const dy = touch.clientY - swipe.y;
    swipe.y = touch.clientY;
    swipe.moved += Math.abs(dy);
    if (swipe.moved < SWIPE_STEP) return;
    swipe.moved = 0;
    event.preventDefault();
    // 手指往上滑 = 内容跟着往上走 = 往下滚（与网页的触摸滚动方向一致）
    wheelTarget(touch.clientX, touch.clientY).dispatchEvent(new WheelEvent('wheel', {
      deltaY: dy < 0 ? 100 : -100,
      clientX: touch.clientX,
      clientY: touch.clientY,
      bubbles: true,
      cancelable: true,
    }));
  }

  function onTouchEnd() {
    swipe = null;
  }

  $('terminal-wrap').addEventListener('touchstart', onTouchStart, { passive: true });
  $('terminal-wrap').addEventListener('touchmove', onTouchMove, { passive: false });
  $('terminal-wrap').addEventListener('touchend', onTouchEnd, { passive: true });
  $('terminal-wrap').addEventListener('touchcancel', onTouchEnd, { passive: true });

  // ---------- 按键栏 ----------
  const KEYS = [
    { label: 'Esc', seq: '\x1b' },
    { label: 'Tab', seq: '\t' },
    { label: 'Ctrl', mod: 'ctrl' },
    { label: 'Alt', mod: 'alt' },
    { label: '←', arrow: 'D' },
    { label: '↑', arrow: 'A' },
    { label: '↓', arrow: 'B' },
    { label: '→', arrow: 'C' },
    { label: 'Home', seq: '\x1b[H' },
    { label: 'End', seq: '\x1b[F' },
    { label: 'PgUp', seq: '\x1b[5~' },
    { label: 'PgDn', seq: '\x1b[6~' },
    { label: '-', seq: '-' },
    { label: '|', seq: '|' },
    { label: '~', seq: '~' },
    { label: '/', seq: '/' },
    { label: '^C', seq: '\x03', title: 'Ctrl+C：中断' },
    { label: '^D', seq: '\x04', title: 'Ctrl+D：结束输入' },
    { label: '^Z', seq: '\x1a', title: 'Ctrl+Z：挂起' },
    { label: '^L', seq: '\x0c', title: 'Ctrl+L：清屏' },
    { label: 'C-b', seq: '\x02', title: 'tmux 前缀键（Ctrl+B）' },
    { label: '粘贴', paste: true },
  ];

  async function paste() {
    term.focus();
    try {
      if (!navigator.clipboard || !navigator.clipboard.readText) throw new Error('clipboard unavailable');
      const text = await navigator.clipboard.readText();
      if (text) term.paste(text);
    } catch (_) {
      toast('浏览器不允许直接读剪贴板：长按终端，在菜单里选"粘贴"');
    }
  }

  function press(key) {
    if (key.mod) {
      mods[key.mod] = !mods[key.mod];
      syncMods();
    } else if (key.arrow) {
      sendText(arrowSeq(key.arrow));
    } else if (key.paste) {
      paste();
    } else {
      sendText(applyMods(key.seq));
    }
    if (navigator.vibrate) {
      try { navigator.vibrate(8); } catch (_) { /* 震动只是手感反馈 */ }
    }
  }

  for (const key of KEYS) {
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = key.label;
    if (key.title) button.title = key.title;
    if (key.mod) button.dataset.mod = key.mod;
    if (key.arrow) button.setAttribute('aria-label', ARROW_LABEL[key.arrow]);
    // 不让按钮抢走终端的焦点，否则软键盘会收起来
    button.addEventListener('pointerdown', (event) => event.preventDefault());
    button.addEventListener('click', () => {
      press(key);
      if (!key.paste) term.focus();
    });
    $('keys').appendChild(button);
  }

  // ---------- 会话切换 ----------
  async function refreshSessions() {
    const list = $('session-list');
    list.textContent = '';
    let items = [];
    try {
      const response = await fetch('/api/sessions', { cache: 'no-store', headers: { Authorization: 'Bearer ' + token } });
      if (response.ok) items = await response.json();
    } catch (_) { /* 列表拿不到就当是空的 */ }

    if (!items.length) {
      const empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = '还没有会话。直接连接会创建默认会话，也可以在这里新建。';
      list.appendChild(empty);
      return;
    }

    for (const item of items) {
      const li = document.createElement('li');
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'session-item' + (item.name === session ? ' current' : '');
      const name = document.createElement('span');
      name.className = 'name';
      name.textContent = item.name;
      const meta = document.createElement('span');
      meta.className = 'meta';
      meta.textContent = item.windows + ' 窗口 · ' + item.attached + ' 端在线';
      button.append(name, meta);
      button.addEventListener('click', () => {
        $('sessions').close();
        switchSession(item.name);
      });
      li.appendChild(button);
      list.appendChild(li);
    }
  }

  function switchSession(name) {
    session = name;
    // 不在这里落盘：等服务端确认（hello）后再存，免得存下一个被拒绝的名字
    $('session-name').textContent = name;
    const query = new URLSearchParams(location.search);
    query.set('session', name);
    history.replaceState(null, '', location.pathname + '?' + query.toString());
    if (ws) {
      const old = ws;
      ws = null;
      old.close();
    }
    retry = 0;
    ended = false;
    fatal = false;
    connect();
    // 焦点回到终端：弹窗关闭后浏览器会把焦点还给会话按钮，
    // 不接管的话在电脑上敲回车会再次弹出会话菜单
    term.focus();
  }

  function createSession() {
    const input = $('new-session');
    const name = input.value.trim();
    if (!SESSION_RE.test(name)) {
      toast('会话名只能用字母、数字、下划线、连字符，最长 32 个字符');
      return;
    }
    input.value = '';
    $('sessions').close();
    switchSession(name);
  }

  $('session-btn').addEventListener('click', () => {
    const dialog = $('sessions');
    if (!dialog.open) dialog.showModal();
    refreshSessions();
  });
  $('sessions-close').addEventListener('click', () => $('sessions').close());
  $('create-session').addEventListener('click', createSession);
  $('new-session').addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      event.preventDefault();
      createSession();
    }
  });

  // ---------- 字号 ----------
  function setFontSize(size) {
    fontSize = clamp(size, 8, 28);
    term.options.fontSize = fontSize;
    store.set(FONT_KEY, String(fontSize));
    refit(true);
  }

  $('font-dec').addEventListener('click', () => setFontSize(fontSize - 1));
  $('font-inc').addEventListener('click', () => setFontSize(fontSize + 1));

  // ---------- 覆盖层按钮 ----------
  function submitOverlay() {
    if (overlayKind === 'token') {
      const value = $('token-input').value.trim();
      if (value.length < 16) {
        toast('令牌至少 16 个字符');
        return;
      }
      token = value;
      store.set(TOKEN_KEY, token);
    }
    hideOverlay();
    retry = 0;
    ended = false;
    fatal = false;
    connect();
    term.focus();
  }

  $('overlay-btn').addEventListener('click', submitOverlay);
  $('token-input').addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      event.preventDefault();
      submitOverlay();
    }
  });

  // 点一下终端就把焦点交回去（弹出软键盘）
  $('terminal-wrap').addEventListener('pointerup', () => {
    if (document.activeElement !== term.textarea) term.focus();
  });

  // ---------- 保持屏幕常亮 ----------
  async function acquireWakeLock() {
    try {
      if (navigator.wakeLock && document.visibilityState === 'visible' && !wakeLock) {
        wakeLock = await navigator.wakeLock.request('screen');
        wakeLock.addEventListener('release', () => { wakeLock = null; });
      }
    } catch (_) { /* 非安全上下文或被系统拒绝，不影响使用 */ }
  }

  function releaseWakeLock() {
    if (wakeLock) {
      wakeLock.release().catch(() => {});
      wakeLock = null;
    }
  }

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState !== 'visible') return;
    acquireWakeLock();
    // 手机切回前台时如果连接已经断了（系统把页面挂起过），马上重连
    if (!ws && !fatal && overlayKind !== 'token' && overlayKind !== 'ended' && overlayKind !== 'error') connect();
  });

  window.addEventListener('online', () => {
    if (!ws && !fatal && overlayKind !== 'token' && overlayKind !== 'ended') {
      retry = 0;
      connect();
    }
  });

  // ---------- 启动 ----------
  $('session-name').textContent = session || '…';
  updateViewport();
  window.addEventListener('resize', updateViewport);
  if (window.visualViewport) {
    window.visualViewport.addEventListener('resize', updateViewport);
    window.visualViewport.addEventListener('scroll', updateViewport);
  }
  if (window.ResizeObserver) new ResizeObserver(() => refit()).observe($('terminal-wrap'));
  if (document.fonts && document.fonts.ready) document.fonts.ready.then(() => refit(true));

  if (token) connect();
  else showOverlay('token');

  if ('serviceWorker' in navigator && window.isSecureContext) {
    navigator.serviceWorker.register('/sw.js').catch(() => {});
  }
})();
