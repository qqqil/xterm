'use strict';

(() => {
  const TOKEN_KEY = 'gterm-web.token';
  const SESSION_KEY = 'gterm-web.agentSession';
  const SESSION_RE = /^[A-Za-z0-9_][A-Za-z0-9_-]{0,31}$/;
  const AGENT_PREFIX = 'agent-';
  // 三个反引号：Markdown 的代码围栏
  const FENCE = String.fromCharCode(96, 96, 96);
  const STATUS_LABEL = { connecting: '连接中', connected: '已连接', reconnecting: '重连中', disconnected: '已断开' };
  const OVERLAY_TITLE = { token: '需要访问令牌', error: '出错了', reconnecting: '连接已断开' };

  const $ = (id) => document.getElementById(id);
  const store = {
    get(key) { try { return localStorage.getItem(key); } catch (_) { return null; } },
    set(key, value) { try { localStorage.setItem(key, value); } catch (_) { /* 隐私模式下可能不可用 */ } },
    del(key) { try { localStorage.removeItem(key); } catch (_) { /* 同上 */ } },
  };
  const coarsePointer = () => Boolean(window.matchMedia && window.matchMedia('(pointer: coarse)').matches);

  function validSessionName(name) {
    return name.startsWith(AGENT_PREFIX) && SESSION_RE.test(name.slice(AGENT_PREFIX.length));
  }
  const titleOf = (name) => (name.startsWith(AGENT_PREFIX) ? name.slice(AGENT_PREFIX.length) : name);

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
  if (session && !validSessionName(session)) {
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
    $('overlay-msg').textContent = message || (kind === 'token' ? '令牌只保存在这台设备的浏览器里，之后打开不再询问。' : '');
    $('token-row').hidden = kind !== 'token';
    $('overlay-btn').textContent = kind === 'token' ? '连接' : kind === 'reconnecting' ? '立即重连' : '重试';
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

  // ---------- 对话区 ----------
  const log = $('log');
  const bubbles = new Map();    // message_id → { el, text }
  const toolCards = new Map();  // tool_use_id → { summary, result, label }
  const permCards = new Map();  // request_id → 卡片
  let thinkingEl = null;
  let running = false;
  let online = false;

  function nearBottom() {
    return log.scrollHeight - log.scrollTop - log.clientHeight < 120;
  }

  function append(el) {
    const stick = nearBottom();
    log.appendChild(el);
    if (stick) log.scrollTop = log.scrollHeight;
  }

  // 纯文本加代码围栏；全部用 textContent 写入，不拼 HTML
  function renderText(container, text) {
    container.textContent = '';
    text.split(FENCE).forEach((part, index) => {
      if (!part) return;
      if (index % 2 === 1) {
        const pre = document.createElement('pre');
        pre.textContent = part.replace(/^[A-Za-z0-9_+-]*\n/, '').replace(/\n+$/, '');
        container.appendChild(pre);
      } else {
        container.appendChild(document.createTextNode(part.replace(/\n+$/, '')));
      }
    });
  }

  function bubble(kind, text) {
    const el = document.createElement('div');
    el.className = 'msg ' + kind;
    if (text !== undefined) renderText(el, text);
    append(el);
    return el;
  }

  function note(text) {
    const el = document.createElement('div');
    el.className = 'note';
    el.textContent = text;
    append(el);
  }

  function setRunning(value) {
    running = value;
    $('stop-btn').hidden = !value;
    if (!value) hideThinking();
  }

  function showThinking() {
    if (thinkingEl) return;
    thinkingEl = document.createElement('div');
    thinkingEl.className = 'thinking';
    thinkingEl.textContent = '代理正在处理…';
    append(thinkingEl);
  }

  function hideThinking() {
    if (thinkingEl) {
      thinkingEl.remove();
      thinkingEl = null;
    }
  }

  function summarize(name, input) {
    const field = { Bash: 'command', Read: 'file_path', Write: 'file_path', Edit: 'file_path', NotebookEdit: 'file_path', Grep: 'pattern', Glob: 'pattern', WebFetch: 'url' }[name];
    let text = field && input && typeof input[field] === 'string' ? input[field] : JSON.stringify(input);
    text = String(text).replace(/\s+/g, ' ');
    return text.length > 120 ? text.slice(0, 120) + '…' : text;
  }

  function agentBubble(messageId) {
    let entry = bubbles.get(messageId);
    if (!entry) {
      entry = { el: bubble('agent'), text: '' };
      bubbles.set(messageId, entry);
      hideThinking();
    }
    return entry;
  }

  function toolCard(container, block) {
    const details = document.createElement('details');
    details.className = 'tool';
    const summary = document.createElement('summary');
    summary.textContent = '🔧 ' + block.name + ' · ' + summarize(block.name, block.input);
    const body = document.createElement('div');
    body.className = 'body';
    const input = document.createElement('pre');
    input.textContent = JSON.stringify(block.input, null, 2);
    const result = document.createElement('pre');
    result.className = 'result';
    result.hidden = true;
    body.append(input, result);
    details.append(summary, body);
    container.appendChild(details);
    toolCards.set(block.id, { summary, result, label: summary.textContent });
  }

  function permissionCard(ev) {
    if (permCards.has(ev.request_id)) return;
    const card = document.createElement('div');
    card.className = 'perm';
    const title = document.createElement('div');
    title.className = 'title';
    title.textContent = '需要确认：' + ev.tool;
    const summary = document.createElement('div');
    summary.className = 'summary';
    summary.textContent = summarize(ev.tool, ev.input);
    const details = document.createElement('details');
    const detailsSummary = document.createElement('summary');
    detailsSummary.textContent = '查看完整参数';
    const params = document.createElement('pre');
    params.textContent = JSON.stringify(ev.input, null, 2);
    details.append(detailsSummary, params);

    const actions = document.createElement('div');
    actions.className = 'actions';
    const allow = document.createElement('button');
    allow.type = 'button';
    allow.className = 'allow';
    allow.textContent = '允许';
    const deny = document.createElement('button');
    deny.type = 'button';
    deny.className = 'deny';
    deny.textContent = '拒绝';
    const decide = (ok) => {
      allow.disabled = true;
      deny.disabled = true;
      send({ type: 'permission', request_id: ev.request_id, allow: ok });
    };
    allow.addEventListener('click', () => decide(true));
    deny.addEventListener('click', () => decide(false));
    actions.append(allow, deny);

    card.append(title, summary, details, actions);
    append(card);
    permCards.set(ev.request_id, card);
  }

  function resolvePermission(ev) {
    const card = permCards.get(ev.request_id);
    if (!card || card.classList.contains('resolved')) return;
    card.classList.add('resolved');
    const label = document.createElement('div');
    label.className = 'note';
    label.textContent = ev.allow ? '已允许' : '已拒绝';
    card.appendChild(label);
  }

  function clearLog() {
    log.textContent = '';
    bubbles.clear();
    toolCards.clear();
    permCards.clear();
    thinkingEl = null;
  }

  function showEmpty(message) {
    clearLog();
    setRunning(false);
    const box = document.createElement('div');
    box.className = 'empty';
    const text = document.createElement('div');
    text.textContent = message || '还没有代理会话。';
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = '新建会话';
    button.addEventListener('click', openSessions);
    box.append(text, button);
    log.appendChild(box);
  }

  function onEvent(ev) {
    switch (ev.type) {
      case 'snapshot': {
        clearLog();
        $('session-name').textContent = ev.title || titleOf(session);
        online = ev.online;
        (ev.events || []).forEach(onEvent);
        (ev.pending || []).forEach(permissionCard);
        setRunning(Boolean(ev.running));
        if (ev.running) showThinking();
        log.scrollTop = log.scrollHeight;
        break;
      }
      case 'status':
        online = ev.online;
        setRunning(Boolean(ev.running));
        if (ev.running) showThinking();
        break;
      case 'init':
        setRunning(true);
        showThinking();
        break;
      case 'user':
        bubble('user', ev.text);
        setRunning(true);
        showThinking();
        break;
      case 'delta': {
        const entry = agentBubble(ev.message_id);
        entry.text += ev.text;
        const stick = nearBottom();
        renderText(entry.el, entry.text);
        if (stick) log.scrollTop = log.scrollHeight;
        break;
      }
      case 'assistant': {
        const entry = agentBubble(ev.message_id);
        entry.el.textContent = '';
        entry.text = '';
        for (const block of ev.blocks) {
          if (block.type === 'text') {
            entry.text += (entry.text ? '\n\n' : '') + block.text;
          } else if (block.type === 'tool_use') {
            toolCard(entry.el, block);
          }
        }
        renderText(entry.el, entry.text);
        break;
      }
      case 'tool_result': {
        const card = toolCards.get(ev.tool_use_id);
        if (card) {
          card.result.hidden = false;
          card.result.classList.toggle('is-error', Boolean(ev.is_error));
          card.result.textContent = ev.content.length > 4000 ? ev.content.slice(0, 4000) + '\n…（已截断）' : ev.content;
          card.summary.textContent = card.label + (ev.is_error ? '  ✗' : '  ✓');
        }
        break;
      }
      case 'permission':
        permissionCard(ev);
        break;
      case 'permission_resolved':
        resolvePermission(ev);
        break;
      case 'turn_end': {
        setRunning(false);
        if (ev.is_error) {
          bubble('error', ev.result || '这一轮出错了');
        } else {
          const parts = ['完成'];
          if (ev.num_turns) parts.push(ev.num_turns + ' 轮');
          if (ev.cost_usd !== null && ev.cost_usd !== undefined) parts.push('$' + Number(ev.cost_usd).toFixed(4));
          if (ev.duration_ms) parts.push((ev.duration_ms / 1000).toFixed(1) + ' 秒');
          note(parts.join(' · '));
        }
        break;
      }
      case 'error':
        bubble('error', ev.message || '出错了');
        break;
      case 'exit':
        setRunning(false);
        note('代理进程退出；下一条消息会带着会话记录重新拉起');
        break;
      case 'notice':
        toast(ev.message || '');
        break;
      default:
        break;
    }
  }

  // ---------- 连接 ----------
  let ws = null;
  let retry = 0;
  let retryTimer = 0;

  function send(message) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(message));
  }

  function api(path, options) {
    const init = Object.assign({ headers: { Authorization: 'Bearer ' + token } }, options || {});
    return fetch(path, init);
  }

  // 查一下是令牌问题、被限流，还是会话没了
  async function verify() {
    try {
      const response = await api('/api/agent/sessions', { cache: 'no-store' });
      if (response.status === 401) return 'auth';
      if (response.status === 429) return 'blocked';
      const items = await response.json();
      return items.some((item) => item.name === session) ? 'ok' : 'gone';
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
    if (!session) {
      showEmpty();
      return;
    }
    if (ws && ws.readyState !== WebSocket.CLOSING && ws.readyState !== WebSocket.CLOSED) return;

    setStatus('connecting');
    const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const sock = new WebSocket(scheme + '//' + location.host + '/ws/agent?' + new URLSearchParams({ token, session }));
    ws = sock;

    sock.onopen = () => {
      if (ws !== sock) return;
      retry = 0;
      setStatus('connected');
      hideOverlay();
    };
    sock.onmessage = (event) => {
      if (ws !== sock) return;
      let message;
      try { message = JSON.parse(event.data); } catch (_) { return; }
      onEvent(message);
    };
    sock.onclose = () => {
      if (ws !== sock) return;
      ws = null;
      onClosed();
    };
    sock.onerror = () => {};
  }

  function onClosed() {
    setRunning(false);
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
      } else if (state === 'gone') {
        store.del(SESSION_KEY);
        session = '';
        setStatus('disconnected');
        showEmpty('这个会话已经结束了。');
        openSessions();
      } else {
        const delay = Math.min(15000, 1000 * Math.pow(2, retry++)) + Math.random() * 500;
        showOverlay('reconnecting', Math.max(1, Math.round(delay / 1000)) + ' 秒后自动重连…');
        retryTimer = setTimeout(connect, delay);
      }
    });
  }

  function switchSession(name) {
    session = name;
    store.set(SESSION_KEY, name);
    const query = new URLSearchParams(location.search);
    query.set('session', name);
    history.replaceState(null, '', location.pathname + '?' + query.toString());
    $('session-name').textContent = titleOf(name);
    $('term-link').href = '/terminal?session=' + encodeURIComponent(name);
    if (ws) {
      const old = ws;
      ws = null;
      old.close();
    }
    retry = 0;
    connect();
  }

  // ---------- 会话列表 / 新建 / 结束 ----------
  async function refreshSessions() {
    const list = $('session-list');
    list.textContent = '';
    let items = [];
    try {
      const response = await api('/api/agent/sessions', { cache: 'no-store' });
      if (response.ok) items = await response.json();
    } catch (_) { /* 拿不到就当是空的 */ }

    if (!items.length) {
      const empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = '还没有代理会话，在下面新建一个。';
      list.appendChild(empty);
      return items;
    }

    for (const item of items) {
      const li = document.createElement('li');
      li.className = 'session-row';
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'session-item' + (item.name === session ? ' current' : '');
      const name = document.createElement('span');
      name.className = 'name';
      name.textContent = item.title;
      const meta = document.createElement('span');
      meta.className = 'meta';
      const state = !item.online ? '离线' : item.pending ? item.pending + ' 项待确认' : item.running ? '处理中' : '空闲';
      meta.textContent = (item.cwd || '?') + ' · ' + state;
      button.append(name, meta);
      button.addEventListener('click', () => {
        $('sessions').close();
        switchSession(item.name);
      });

      const kill = document.createElement('button');
      kill.type = 'button';
      kill.className = 'kill';
      kill.textContent = '结束';
      kill.addEventListener('click', async () => {
        if (!window.confirm('结束会话「' + item.title + '」？代理和它起的工具都会停掉。')) return;
        kill.disabled = true;
        try {
          const response = await api('/api/agent/sessions/' + encodeURIComponent(item.name), { method: 'DELETE' });
          if (!response.ok) {
            const body = await response.json().catch(() => ({}));
            toast(body.message || '结束失败');
          }
        } catch (_) {
          toast('结束失败');
        }
        await refreshSessions();
        if (item.name === session) {
          store.del(SESSION_KEY);
          session = '';
          if (ws) { const old = ws; ws = null; old.close(); }
          showEmpty('这个会话已经结束了。');
        }
      });

      li.append(button, kill);
      list.appendChild(li);
    }
    return items;
  }

  function openSessions() {
    const dialog = $('sessions');
    if (!dialog.open) dialog.showModal();
    refreshSessions();
  }

  async function createSession() {
    const name = $('new-name').value.trim();
    const cwd = $('new-cwd').value.trim();
    const auto = $('new-auto').checked;
    if (!SESSION_RE.test(name)) {
      toast('名称只能用字母、数字、下划线、连字符，最长 32 个字符，不能以 - 开头');
      return;
    }
    if (!cwd.startsWith('/')) {
      toast('工作目录要填服务器上的绝对路径');
      return;
    }
    const button = $('create-session');
    button.disabled = true;
    try {
      const response = await api('/api/agent/sessions', {
        method: 'POST',
        headers: { Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' },
        body: JSON.stringify({ name, cwd, auto_approve: auto }),
      });
      const body = await response.json().catch(() => ({}));
      if (!response.ok) {
        toast(body.message || '创建失败');
        return;
      }
      $('new-name').value = '';
      // 桥在 tmux 里启动后要一两秒才连上来：等它出现在列表里
      let ready = false;
      for (let i = 0; i < 30 && !ready; i++) {
        await new Promise((resolve) => setTimeout(resolve, 200));
        ready = (await refreshSessions()).some((item) => item.name === body.session);
      }
      if (!ready) {
        toast('会话已创建，但桥还没连上；稍后刷新列表看看');
        return;
      }
      $('sessions').close();
      switchSession(body.session);
    } catch (_) {
      toast('创建失败');
    } finally {
      button.disabled = false;
    }
  }

  $('session-btn').addEventListener('click', openSessions);
  $('sessions-close').addEventListener('click', () => $('sessions').close());
  $('create-session').addEventListener('click', createSession);

  // ---------- 输入 ----------
  const input = $('input');

  function autoGrow() {
    input.style.height = 'auto';
    input.style.height = Math.min(input.scrollHeight, 132) + 'px';
  }

  function submit() {
    const text = input.value.trim();
    if (!text) return;
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      toast('还没连上，稍等一下');
      return;
    }
    send({ type: 'user', text });
    input.value = '';
    autoGrow();
  }

  input.addEventListener('input', autoGrow);
  input.addEventListener('keydown', (event) => {
    // 触屏上回车是换行（发消息用发送键）；桌面上回车发送、Shift+回车换行
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing && !coarsePointer()) {
      event.preventDefault();
      submit();
    }
  });
  $('composer').addEventListener('submit', (event) => {
    event.preventDefault();
    submit();
  });
  $('stop-btn').addEventListener('click', () => send({ type: 'interrupt' }));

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
    if (session) connect();
    else openSessions();
  }

  $('overlay-btn').addEventListener('click', submitOverlay);
  $('token-input').addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      event.preventDefault();
      submitOverlay();
    }
  });

  // ---------- 软键盘弹出时按可视区域高度重排 ----------
  function updateViewport() {
    const height = window.visualViewport ? window.visualViewport.height : window.innerHeight;
    document.documentElement.style.setProperty('--app-height', height + 'px');
    if (nearBottom()) log.scrollTop = log.scrollHeight;
  }

  window.addEventListener('resize', updateViewport);
  if (window.visualViewport) {
    window.visualViewport.addEventListener('resize', updateViewport);
    window.visualViewport.addEventListener('scroll', updateViewport);
  }

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState !== 'visible') return;
    // 手机切回前台时如果连接已经断了（系统把页面挂起过），马上重连
    if (!ws && token && session && overlayKind !== 'token' && overlayKind !== 'error') connect();
  });
  window.addEventListener('online', () => {
    if (!ws && token && session && overlayKind !== 'token') {
      retry = 0;
      connect();
    }
  });

  // ---------- 启动 ----------
  updateViewport();
  if (session) {
    $('session-name').textContent = titleOf(session);
    $('term-link').href = '/terminal?session=' + encodeURIComponent(session);
  }
  if (!token) showOverlay('token');
  else if (session) connect();
  else {
    showEmpty();
    openSessions();
  }

  if ('serviceWorker' in navigator && window.isSecureContext) {
    navigator.serviceWorker.register('/sw.js').catch(() => {});
  }
})();
