/* ==========================================================================
   xterm — 渲染进程逻辑
   ========================================================================== */

'use strict';

/* --------------------------------------------------------------------------
   常量与全局状态
   -------------------------------------------------------------------------- */

const DEFAULT_LOCAL_CONNECTION = {
  id: '__local__',
  type: 'local',
  name: '本地终端',
  host: 'localhost',
  port: '',
  user: ''
};
const LAYOUT_STORAGE_KEY = 'xterm-layout';

const FONT_DEFAULT = 14;
const FONT_MIN = 10;
const FONT_MAX = 24;

let connections = [];
let editingConnectionId = null;
let activeTerminalId = null;
let nextClientTerminalId = 1;
let renamingTabId = null;
let isRebuildingTabs = false;
const terminals = new Map();

let terminalFontSize = FONT_DEFAULT;
let screenshotStart = null;
let screenshotRect = null;
let isSelectingScreenshot = false;
let isCapturingScreenRegion = false;
let lastCopiedSelection = '';
let contextMenuTab = null;

/* --------------------------------------------------------------------------
   图标系统（统一 SVG，替代 emoji / unicode 符号）
   -------------------------------------------------------------------------- */

const ICON_PATHS = {
  plus: '<path d="M5 12h14"/><path d="M12 5v14"/>',
  x: '<path d="M18 6 6 18"/><path d="m6 6 12 12"/>',
  terminal: '<polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/>',
  search: '<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>',
  'panel-left-close': '<rect width="18" height="18" x="3" y="3" rx="2"/><path d="M9 3v18"/><path d="m16 15-3-3 3-3"/>',
  'panel-left-open': '<rect width="18" height="18" x="3" y="3" rx="2"/><path d="M9 3v18"/><path d="m14 9 3 3-3 3"/>',
  camera: '<path d="M14.5 4h-5L7 7H4a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-3l-2.5-3z"/><circle cx="12" cy="13" r="3"/>',
  monitor: '<rect width="20" height="14" x="2" y="3" rx="2"/><line x1="8" x2="16" y1="21" y2="21"/><line x1="12" x2="12" y1="17" y2="21"/>',
  play: '<polygon points="6 3 20 12 6 21 6 3"/>',
  pencil: '<path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/><path d="m15 5 4 4"/>',
  trash: '<path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/>',
  copy: '<rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>',
  clipboard: '<rect width="8" height="4" x="8" y="2" rx="1" ry="1"/><path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"/>',
  eraser: '<path d="m7 21-4.3-4.3c-1-1-1-2.5 0-3.4l9.6-9.6c1-1 2.5-1 3.4 0l5.6 5.6c1 1 1 2.5 0 3.4L13 21"/><path d="M22 21H7"/><path d="m5 11 9 9"/>',
  rotate: '<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/>',
  server: '<rect width="20" height="8" x="2" y="2" rx="2" ry="2"/><rect width="20" height="8" x="2" y="14" rx="2" ry="2"/><line x1="6" x2="6.01" y1="6" y2="6"/><line x1="6" x2="6.01" y1="18" y2="18"/>',
  home: '<path d="m3 9 9-7 9 7v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><polyline points="9 22 9 12 15 12 15 22"/>',
  key: '<circle cx="7.5" cy="15.5" r="5.5"/><path d="m21 2-9.6 9.6"/><path d="m15.5 7.5 3 3L22 7l-3-3"/>',
  folder: '<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>'
};

function icon(name, size = 16) {
  const paths = ICON_PATHS[name] || '';
  return `<svg class="icon" width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${paths}</svg>`;
}

/* --------------------------------------------------------------------------
   DOM 引用
   -------------------------------------------------------------------------- */

const appContainer = document.querySelector('.app-container');
const sidebar = document.querySelector('.sidebar');
const sidebarResizer = document.getElementById('sidebarResizer');
const connectionList = document.getElementById('connectionList');
const emptyState = document.getElementById('emptyState');
const searchInput = document.getElementById('searchInput');
const modalOverlay = document.getElementById('modalOverlay');
const modalTitle = document.getElementById('modalTitle');
const terminalElement = document.getElementById('terminal');
const terminalTabList = document.getElementById('terminalTabList');
const btnLocal = document.getElementById('btnLocal');
const btnScreenshot = document.getElementById('btnScreenshot');
const btnFullscreenScreenshot = document.getElementById('btnFullscreenScreenshot');
const btnHideSidebar = document.getElementById('btnHideSidebar');
const btnShowSidebar = document.getElementById('btnShowSidebar');
const btnAdd = document.getElementById('btnAdd');
const copyToast = document.getElementById('copyToast');
const formError = document.getElementById('formError');
const authHelp = document.getElementById('authHelp');
const screenshotOverlay = document.getElementById('screenshotOverlay');
const screenshotSelection = document.getElementById('screenshotSelection');
const btnCancelScreenshot = document.getElementById('btnCancelScreenshot');
const btnConfirmScreenshot = document.getElementById('btnConfirmScreenshot');
const contextMenu = document.getElementById('contextMenu');
const confirmOverlay = document.getElementById('confirmOverlay');
const confirmTitle = document.getElementById('confirmTitle');
const confirmMessage = document.getElementById('confirmMessage');
const confirmCancelBtn = document.getElementById('confirmCancel');
const confirmOkBtn = document.getElementById('confirmOk');
const statusConn = document.getElementById('statusConn');
const statusSize = document.getElementById('statusSize');
const statusZoom = document.getElementById('statusZoom');
const statusBadge = document.getElementById('statusBadge');

/* --------------------------------------------------------------------------
   通用工具
   -------------------------------------------------------------------------- */

function escapeHtml(text) {
  const div = document.createElement('div');
  div.textContent = text == null ? '' : String(text);
  return div.innerHTML;
}

function showToast(message) {
  copyToast.textContent = message;
  copyToast.classList.add('show');
  clearTimeout(copyToast.hideTimer);
  copyToast.hideTimer = setTimeout(() => copyToast.classList.remove('show'), 1400);
}

function cleanTerminalText(text) {
  return String(text ?? '').replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, '');
}

function quoteShellPath(filePath) {
  return "'" + String(filePath).replace(/'/g, "'\\''") + "'";
}

function makeTerminalId() {
  return `terminal-${Date.now()}-${nextClientTerminalId++}`;
}

function getActiveTab() {
  return activeTerminalId ? terminals.get(activeTerminalId) : null;
}

function getTerminalViewport(tab) {
  return tab?.terminal?.element?.querySelector('.xterm-viewport') || null;
}

function isTerminalAtBottom(tab, threshold = 4) {
  const viewport = getTerminalViewport(tab);
  if (!viewport) return true;
  return viewport.scrollHeight - viewport.scrollTop - viewport.clientHeight <= threshold;
}

function syncTerminalScroll(tab = getActiveTab(), { keepBottom = false } = {}) {
  if (!tab || !tab.terminal) return;

  const viewport = tab.terminal._core?.viewport;
  if (viewport && typeof viewport.syncScrollArea === 'function') {
    viewport.syncScrollArea(true);
  }

  if (keepBottom) {
    tab.terminal.scrollToBottom();
  }
}

function getPathName(filePath) {
  const rawValue = String(filePath || '').trim();
  if (!rawValue) return '';
  if (/^[\\/]+$/.test(rawValue)) return rawValue[0];

  const value = rawValue.replace(/[\\/]+$/, '');
  return value.split(/[\\/]/).filter(Boolean).pop() || value;
}

function getTabTitleInfo(connection) {
  if (connection.type === 'local') {
    const cwd = connection.cwd || '';
    const baseTitle = getPathName(cwd) || 'terminal';
    return { baseTitle, detail: cwd || baseTitle };
  }

  const baseTitle = connection.name || connection.host || 'SSH';
  const detail = `${connection.user}@${connection.host}:${connection.port || 22}`;
  return { baseTitle, detail };
}

function makeTabTitle(baseTitle) {
  const sameTitleCount = Array.from(terminals.values())
    .filter(tab => !tab.customTitle && tab.baseTitle === baseTitle)
    .length;

  return sameTitleCount === 0 ? baseTitle : `${baseTitle} ${sameTitleCount + 1}`;
}

function refreshLocalTabTitles() {
  const counts = new Map();

  for (const tab of terminals.values()) {
    if (tab.connection.type !== 'local') continue;

    const titleInfo = getTabTitleInfo(tab.connection);
    tab.baseTitle = titleInfo.baseTitle;
    tab.titleDetail = titleInfo.detail;

    if (tab.customTitle) continue;

    const index = counts.get(titleInfo.baseTitle) || 0;
    counts.set(titleInfo.baseTitle, index + 1);
    tab.title = index === 0 ? titleInfo.baseTitle : `${titleInfo.baseTitle} ${index + 1}`;
  }
}

function updateLocalTerminalCwd(id, cwd) {
  const tab = terminals.get(id);
  if (!tab || tab.connection.type !== 'local') return;

  tab.connection = { ...tab.connection, cwd };
  refreshLocalTabTitles();
  renderTabs();
}

/* --------------------------------------------------------------------------
   确认对话框（Promise 化，替代原生 confirm）
   -------------------------------------------------------------------------- */

let confirmResolver = null;

function showConfirm({ title = '确认操作', message = '', okLabel = '确定', cancelLabel = '取消', danger = false }) {
  return new Promise((resolve) => {
    confirmResolver = resolve;
    confirmTitle.textContent = title;
    confirmMessage.textContent = message;
    confirmOkBtn.textContent = okLabel;
    confirmCancelBtn.textContent = cancelLabel;
    confirmOkBtn.classList.toggle('btn-danger', danger);
    confirmOkBtn.classList.toggle('btn-save', !danger);
    confirmOverlay.classList.add('show');
    confirmOkBtn.focus();
  });
}

function settleConfirm(answer) {
  if (!confirmResolver) return;
  const resolve = confirmResolver;
  confirmResolver = null;
  confirmOverlay.classList.remove('show');
  resolve(answer);
}

confirmOkBtn.addEventListener('click', () => settleConfirm(true));
confirmCancelBtn.addEventListener('click', () => settleConfirm(false));
confirmOverlay.addEventListener('click', (e) => {
  if (e.target === confirmOverlay) settleConfirm(false);
});

/* --------------------------------------------------------------------------
   表单错误
   -------------------------------------------------------------------------- */

function setFormError(message = '') {
  formError.textContent = message;
  formError.classList.toggle('show', Boolean(message));
}

function setFieldError(inputId, message = '') {
  const input = document.getElementById(inputId);
  const error = document.getElementById(inputId + 'Error');
  if (!input || !error) return;
  input.closest('.form-group').classList.toggle('invalid', Boolean(message));
  error.textContent = message;
}

function clearFormErrors() {
  setFormError('');
  ['connName', 'connHost', 'connPort', 'connUser', 'connKeyPath'].forEach((id) => setFieldError(id, ''));
}

/* --------------------------------------------------------------------------
   连接状态
   -------------------------------------------------------------------------- */

function getConnectionStatus(connectionId) {
  const tabs = Array.from(terminals.values()).filter((t) => t.connection && t.connection.id === connectionId);
  if (tabs.some((t) => t.status === 'connecting')) return 'connecting';
  if (tabs.some((t) => t.status === 'running')) return 'running';
  if (tabs.some((t) => t.status === 'error')) return 'error';
  if (tabs.some((t) => t.status === 'exited')) return 'exited';
  return 'idle';
}

function setTabStatus(tab, status) {
  tab.status = status;
  tab.isRunning = status === 'running';
  renderTabs();
  renderConnections();
  updateStatusBar();
}

/* --------------------------------------------------------------------------
   终端实例
   -------------------------------------------------------------------------- */

function createTerminalInstance(tab) {
  const terminal = new Terminal({
    cursorBlink: true,
    cursorStyle: 'block',
    fontSize: terminalFontSize,
    fontFamily: '"JetBrains Mono", "Fira Code", "Cascadia Code", "Courier New", monospace',
    theme: {
      background: '#050608',
      foreground: '#e9eaee',
      cursor: '#0a84ff',
      selectionBackground: '#264f78',
      black: '#1d1d1f',
      red: '#ff453a',
      green: '#30d158',
      yellow: '#ffd60a',
      blue: '#0a84ff',
      magenta: '#bf5af2',
      cyan: '#64d2ff',
      white: '#d1d1d6',
      brightBlack: '#6e6e73',
      brightRed: '#ff6961',
      brightGreen: '#32d74b',
      brightYellow: '#ffdd57',
      brightBlue: '#2997ff',
      brightMagenta: '#da8fff',
      brightCyan: '#7ee7ff',
      brightWhite: '#ffffff'
    },
    allowProposedApi: true
  });

  const fitAddon = new FitAddon.FitAddon();
  terminal.loadAddon(fitAddon);
  terminal.open(tab.paneElement);

  terminal.onData((data) => {
    if (tab.isRunning) {
      window.electronAPI.writeToTerminal(tab.id, data);
    }
  });

  terminal.onSelectionChange(() => {
    clearTimeout(tab.selectionCopyTimer);
    tab.selectionCopyTimer = setTimeout(() => copyTerminalSelection(tab), 80);
  });

  terminal.onScroll(() => {
    clearTimeout(tab.scrollSyncTimer);
    tab.scrollSyncTimer = setTimeout(() => {
      const core = terminal._core;
      if (core && core.viewport) {
        core.viewport.syncScrollArea(true);
      }
    }, 100);
  });

  terminal.attachCustomKeyEventHandler((arg) => {
    // 终端专属的复制 / 粘贴快捷键；全局快捷键由 document 捕获层处理。
    if (arg.type === 'keydown' && (arg.ctrlKey || arg.metaKey) && arg.shiftKey && arg.key.toLowerCase() === 'c') {
      copyTerminalSelection(tab, true);
      return false;
    }
    if (arg.type === 'keydown' && (arg.ctrlKey || arg.metaKey) && arg.shiftKey && arg.key.toLowerCase() === 'v') {
      pasteClipboardToActiveTerminal(arg);
      return false;
    }
    if (arg.type === 'keydown' && arg.ctrlKey && arg.key === 'Insert') {
      copyTerminalSelection(tab, true);
      return false;
    }
    if (arg.type === 'keydown' && arg.shiftKey && arg.key === 'Insert') {
      pasteClipboardToActiveTerminal(arg);
      return false;
    }
    return true;
  });

  // 右键打开上下文菜单（替代原先的直接粘贴）
  tab.paneElement.addEventListener('contextmenu', (event) => {
    event.preventDefault();
    showContextMenu(event, tab);
  });

  tab.paneElement.addEventListener('mouseup', (event) => {
    if (event.button === 0) {
      clearTimeout(tab.selectionCopyTimer);
      tab.selectionCopyTimer = setTimeout(() => copyTerminalSelection(tab), 60);
    }
  }, true);

  tab.terminal = terminal;
  tab.fitAddon = fitAddon;
  requestAnimationFrame(() => {
    fitTerminal(tab);
    syncTerminalScroll(tab, { keepBottom: true });
  });
}

function fitTerminal(tab = getActiveTab()) {
  if (!tab || !tab.fitAddon || !tab.terminal) return;
  const wasAtBottom = isTerminalAtBottom(tab);
  tab.fitAddon.fit();
  syncTerminalScroll(tab, { keepBottom: wasAtBottom });

  if (tab.isRunning && tab.terminal.cols && tab.terminal.rows) {
    window.electronAPI.resizeTerminal(tab.id, tab.terminal.cols, tab.terminal.rows);
  }
  updateStatusBar();
}

/* --------------------------------------------------------------------------
   字体缩放
   -------------------------------------------------------------------------- */

function setFontSize(size) {
  terminalFontSize = Math.min(FONT_MAX, Math.max(FONT_MIN, size));
  for (const tab of terminals.values()) {
    if (tab.terminal) {
      tab.terminal.options.fontSize = terminalFontSize;
    }
  }
  fitTerminal();
  saveLayout();
  updateStatusBar();
}

function zoomFont(delta) {
  setFontSize(terminalFontSize + delta);
}

/* --------------------------------------------------------------------------
   标签渲染
   -------------------------------------------------------------------------- */

function updateTerminalChrome() {
  terminalElement.classList.toggle('has-tabs', terminals.size > 0);
}

function renderTabs() {
  isRebuildingTabs = true;
  terminalTabList.innerHTML = '';

  for (const tab of terminals.values()) {
    const tabElement = document.createElement('div');
    tabElement.className = 'terminal-tab';
    tabElement.classList.toggle('active', tab.id === activeTerminalId);
    tabElement.classList.toggle('connecting', tab.status === 'connecting');
    tabElement.classList.toggle('error', tab.status === 'error');
    tabElement.classList.toggle('exited', tab.status === 'exited');
    tabElement.dataset.id = tab.id;
    tabElement.title = tab.titleDetail || tab.title;
    tabElement.innerHTML = `
      <span class="terminal-tab-status ${tab.status}"></span>
      <span class="terminal-tab-title">${escapeHtml(tab.title)}</span>
      <button class="terminal-tab-close" title="关闭 (Ctrl+W)">${icon('x', 13)}</button>
    `;

    tabElement.addEventListener('click', () => activateTerminal(tab.id));
    tabElement.addEventListener('dblclick', (event) => {
      if (event.target.closest('.terminal-tab-close')) return;
      startTabRename(tab.id);
    });
    tabElement.addEventListener('contextmenu', (event) => {
      event.preventDefault();
      showContextMenu(event, tab);
    });
    tabElement.querySelector('.terminal-tab-close').addEventListener('click', (event) => {
      event.stopPropagation();
      closeTerminalTab(tab.id);
    });

    terminalTabList.appendChild(tabElement);
    tab.tabElement = tabElement;

    if (tab.id === renamingTabId) {
      enterTabRenameMode(tab, tabElement);
    }
  }

  isRebuildingTabs = false;
  updateTerminalChrome();
}

/* --------------------------------------------------------------------------
   标签重命名（双击触发）
   -------------------------------------------------------------------------- */

function startTabRename(id) {
  const tab = terminals.get(id);
  if (!tab || !tab.tabElement) return;

  renamingTabId = id;
  tab.renameDraft = tab.title;
  enterTabRenameMode(tab, tab.tabElement);
}

function enterTabRenameMode(tab, tabElement) {
  const titleElement = tabElement.querySelector('.terminal-tab-title');
  if (!titleElement) return;

  const input = document.createElement('input');
  input.type = 'text';
  input.className = 'terminal-tab-title-input';
  input.maxLength = 64;
  input.spellcheck = false;
  input.value = tab.renameDraft ?? tab.title;
  titleElement.replaceWith(input);
  input.focus();
  input.select();

  let finished = false;

  input.addEventListener('keydown', (event) => {
    event.stopPropagation();
    if (event.key === 'Enter') {
      event.preventDefault();
      finished = true;
      commitTabRename(tab, input.value);
    } else if (event.key === 'Escape') {
      event.preventDefault();
      finished = true;
      endTabRename(tab);
    }
  });

  input.addEventListener('input', () => {
    tab.renameDraft = input.value;
  });

  input.addEventListener('blur', () => {
    if (finished || isRebuildingTabs) return;
    finished = true;
    commitTabRename(tab, input.value);
  });
}

function commitTabRename(tab, rawValue) {
  const newTitle = String(rawValue ?? '').trim();
  if (newTitle && newTitle !== tab.title) {
    tab.customTitle = true;
    tab.title = newTitle;
  }
  endTabRename(tab);
}

function endTabRename(tab) {
  if (renamingTabId === tab.id) {
    renamingTabId = null;
  }
  tab.renameDraft = null;
  renderTabs();
}

/* --------------------------------------------------------------------------
   打开 / 激活 / 关闭 / 重连 终端
   -------------------------------------------------------------------------- */

function buildLaunchOptions(tab) {
  const connection = tab.connection;
  const isLocal = connection.type === 'local';
  return {
    id: tab.id,
    type: isLocal ? 'local' : 'ssh',
    host: connection.host,
    port: connection.port,
    user: connection.user,
    keyPath: connection.keyPath,
    cols: tab.terminal ? tab.terminal.cols : 120,
    rows: tab.terminal ? tab.terminal.rows : 40
  };
}

async function openTerminalTab(connection) {
  const id = makeTerminalId();
  const isLocal = connection.type === 'local';
  if (isLocal && !connection.cwd) {
    const localInfo = await window.electronAPI.getLocalTerminalInfo();
    connection = { ...connection, cwd: localInfo.cwd };
  }
  const titleInfo = getTabTitleInfo(connection);
  const title = makeTabTitle(titleInfo.baseTitle);

  const paneElement = document.createElement('div');
  paneElement.className = 'terminal-pane';
  paneElement.dataset.id = id;
  terminalElement.insertBefore(paneElement, terminalElement.querySelector('.terminal-placeholder'));

  const tab = {
    id,
    baseTitle: titleInfo.baseTitle,
    title,
    titleDetail: titleInfo.detail,
    customTitle: false,
    renameDraft: null,
    connection,
    paneElement,
    tabElement: null,
    terminal: null,
    fitAddon: null,
    selectionCopyTimer: null,
    scrollSyncTimer: null,
    isRunning: false,
    status: 'connecting',
    exitOverlay: null
  };

  terminals.set(id, tab);
  createTerminalInstance(tab);
  activateTerminal(id);
  renderTabs();

  if (!isLocal) {
    tab.terminal.write('\x1b[32m正在连接到 ' + cleanTerminalText(connection.host) + ':' + cleanTerminalText(connection.port) + '...\x1b[0m\r\n');
  }

  fitTerminal(tab);
  const result = await window.electronAPI.launchTerminal(buildLaunchOptions(tab));

  if (result.success) {
    setTabStatus(tab, 'running');
    fitTerminal(tab);
    activateTerminal(id);
  } else {
    setTabStatus(tab, 'error');
    tab.terminal.write('\x1b[31m启动失败: ' + cleanTerminalText(result.error) + '\x1b[0m\r\n');
    showToast('终端启动失败');
  }
}

function activateTerminal(id) {
  if (!terminals.has(id)) return;
  activeTerminalId = id;

  for (const tab of terminals.values()) {
    tab.paneElement.classList.toggle('active', tab.id === id);
    if (tab.tabElement) {
      tab.tabElement.classList.toggle('active', tab.id === id);
    }
  }

  updateTerminalChrome();
  renderConnections();
  updateStatusBar();

  const activeTab = getActiveTab();
  if (activeTab) {
    requestAnimationFrame(() => {
      fitTerminal(activeTab);
      syncTerminalScroll(activeTab, { keepBottom: true });
      if (renamingTabId !== activeTab.id) {
        activeTab.terminal.focus();
      }
    });
  }
}

async function closeTerminalTab(id = activeTerminalId, force = false) {
  const tab = terminals.get(id);
  if (!tab) return;

  if (renamingTabId === id) {
    renamingTabId = null;
  }

  // 运行中的终端需要确认，避免误关丢失会话
  if (tab.isRunning && !force) {
    const isLocal = tab.connection.type === 'local';
    const target = isLocal ? '本地终端' : `${tab.connection.user}@${tab.connection.host}`;
    const ok = await showConfirm({
      title: '关闭终端',
      message: `「${target}」仍在运行，关闭后将终止该会话。确定要关闭吗？`,
      okLabel: '关闭终端',
      danger: true
    });
    if (!ok) return;
  }

  await window.electronAPI.closeTerminal(id);
  clearTimeout(tab.selectionCopyTimer);
  clearTimeout(tab.scrollSyncTimer);
  tab.terminal.dispose();
  tab.paneElement.remove();
  terminals.delete(id);

  if (activeTerminalId === id) {
    const nextTab = Array.from(terminals.values()).at(-1);
    activeTerminalId = nextTab ? nextTab.id : null;
  }

  renderTabs();
  if (activeTerminalId) {
    activateTerminal(activeTerminalId);
  } else {
    updateTerminalChrome();
    renderConnections();
    updateStatusBar();
  }
}

/* ---- 退出后的重连浮层 ---- */

function showExitOverlay(tab, code) {
  removeExitOverlay(tab);

  const isLocal = tab.connection.type === 'local';
  const codeText = code == null ? '—' : code;
  const overlay = document.createElement('div');
  overlay.className = 'exit-overlay';
  overlay.innerHTML = `
    <span class="exit-message">进程已退出 · 代码 ${escapeHtml(codeText)}</span>
    <span class="exit-actions">
      <button class="btn-reconnect">${icon('rotate', 14)}<span>${isLocal ? '重新启动' : '重新连接'}</span></button>
      <button class="btn-dismiss">${icon('x', 14)}<span>关闭标签</span></button>
    </span>
  `;
  overlay.querySelector('.btn-reconnect').addEventListener('click', () => reconnectTab(tab));
  overlay.querySelector('.btn-dismiss').addEventListener('click', () => closeTerminalTab(tab.id, true));

  tab.paneElement.appendChild(overlay);
  tab.exitOverlay = overlay;
  requestAnimationFrame(() => overlay.classList.add('show'));
}

function removeExitOverlay(tab) {
  if (tab.exitOverlay) {
    tab.exitOverlay.remove();
    tab.exitOverlay = null;
  }
}

async function reconnectTab(tab) {
  if (tab.isRunning || tab.status === 'connecting') return;

  removeExitOverlay(tab);
  setTabStatus(tab, 'connecting');

  const isLocal = tab.connection.type === 'local';
  if (!isLocal) {
    tab.terminal.write('\x1b[32m重新连接到 ' + cleanTerminalText(tab.connection.host) + ':' + cleanTerminalText(tab.connection.port) + '...\x1b[0m\r\n');
  }

  fitTerminal(tab);
  const result = await window.electronAPI.launchTerminal(buildLaunchOptions(tab));

  if (result.success) {
    setTabStatus(tab, 'running');
    fitTerminal(tab);
    tab.terminal.focus();
  } else {
    setTabStatus(tab, 'error');
    tab.terminal.write('\x1b[31m启动失败: ' + cleanTerminalText(result.error) + '\x1b[0m\r\n');
    showToast('重连失败');
  }
}

/* --------------------------------------------------------------------------
   连接列表渲染 + 搜索
   -------------------------------------------------------------------------- */

async function loadConnections() {
  const savedConnections = await window.electronAPI.loadConnections();
  connections = Array.isArray(savedConnections)
    ? savedConnections.map(({ password, ...connection }) => connection)
    : [];
  renderConnections();
}

function connectionMatchesQuery(conn, query) {
  if (!query) return true;
  const q = query.toLowerCase();
  const haystack = [conn.name, conn.host, conn.user, conn.type].join(' ').toLowerCase();
  return haystack.includes(q);
}

function renderConnections() {
  emptyState.style.display = 'none';
  connectionList.querySelectorAll('.connection-item').forEach((item) => item.remove());

  const query = (searchInput.value || '').trim();
  const allConnections = [DEFAULT_LOCAL_CONNECTION, ...connections];
  const activeTab = getActiveTab();
  let visibleCount = 0;

  allConnections.forEach((conn) => {
    if (!connectionMatchesQuery(conn, query)) return;
    visibleCount++;

    const item = document.createElement('div');
    const status = getConnectionStatus(conn.id);
    item.className = 'connection-item';
    item.classList.toggle('connecting', status === 'connecting');
    item.classList.toggle('error', status === 'error');
    if (activeTab && activeTab.connection && activeTab.connection.id === conn.id) {
      item.classList.add('active');
    }
    item.dataset.id = conn.id;

    const isLocal = conn.type === 'local';
    const typeIcon = isLocal ? icon('home', 15) : icon('server', 15);

    if (isLocal) {
      item.innerHTML = `
        <div class="connection-name">
          <span class="status-dot ${status}"></span>
          <span class="conn-type-icon">${typeIcon}</span>
          <span>${escapeHtml(conn.name)}</span>
        </div>
        <div class="connection-host">本机 shell</div>
      `;
    } else {
      item.innerHTML = `
        <div class="connection-name">
          <span class="status-dot ${status}"></span>
          <span class="conn-type-icon">${typeIcon}</span>
          <span>${escapeHtml(conn.name)}</span>
        </div>
        <div class="connection-host">${escapeHtml(conn.user)}@${escapeHtml(conn.host)}:${conn.port}</div>
        <div class="connection-actions">
          <button class="btn-icon connect" title="连接">${icon('play', 13)}</button>
          <button class="btn-icon edit" title="编辑">${icon('pencil', 13)}</button>
          <button class="btn-icon delete" title="删除">${icon('trash', 13)}</button>
        </div>
      `;

      item.querySelector('.connect').addEventListener('click', (e) => {
        e.stopPropagation();
        openTerminalTab(conn);
      });
      item.querySelector('.edit').addEventListener('click', (e) => {
        e.stopPropagation();
        editConnection(conn);
      });
      item.querySelector('.delete').addEventListener('click', async (e) => {
        e.stopPropagation();
        await deleteConnection(conn.id);
      });
    }

    item.addEventListener('click', () => {
      const existingTab = Array.from(terminals.values()).find((t) => t.connection && t.connection.id === conn.id);
      if (existingTab) {
        activateTerminal(existingTab.id);
      } else {
        openTerminalTab(conn);
      }
    });
    item.addEventListener('dblclick', () => openTerminalTab(conn));

    connectionList.insertBefore(item, emptyState);
  });

  if (visibleCount === 0) {
    emptyState.style.display = 'block';
    emptyState.querySelector('p').textContent = query ? '没有匹配的连接' : '暂无连接';
    emptyState.querySelector('.hint').textContent = query ? '尝试其他关键词' : '点击 + 添加新连接';
  }
}

async function launchLocalTerminal() {
  await openTerminalTab(DEFAULT_LOCAL_CONNECTION);
}

async function deleteConnection(id) {
  const conn = connections.find((c) => c.id === id);
  const label = conn ? conn.name : '这个连接';
  const ok = await showConfirm({
    title: '删除连接',
    message: `确定要删除「${label}」吗？此操作无法撤销。`,
    okLabel: '删除',
    danger: true
  });
  if (!ok) return;

  const result = await window.electronAPI.deleteConnection(id);
  if (result.success) {
    for (const tab of Array.from(terminals.values())) {
      if (tab.connection && tab.connection.id === id) {
        await closeTerminalTab(tab.id, true);
      }
    }
    await loadConnections();
  }
}

/* --------------------------------------------------------------------------
   复制 / 粘贴
   -------------------------------------------------------------------------- */

async function copyTerminalSelection(tab = getActiveTab(), forceToast = false) {
  if (!tab || !tab.terminal) return false;

  const selectedText = tab.terminal.getSelection();
  if (!selectedText) return false;
  // 选中自动复制保持静默；显式复制才提示
  if (!forceToast && selectedText === lastCopiedSelection) return true;

  lastCopiedSelection = selectedText;
  await window.electronAPI.copyToClipboard(selectedText);
  if (forceToast) showToast('已复制到剪贴板');
  return true;
}

async function pasteToTab(tab, event) {
  if (event && typeof event.preventDefault === 'function') event.preventDefault();
  if (event && typeof event.stopPropagation === 'function') event.stopPropagation();

  if (!tab || !tab.isRunning) return;

  const clipboardText = await window.electronAPI.getClipboardText();
  if (!clipboardText) return;

  if (tab.terminal && typeof tab.terminal.paste === 'function') {
    tab.terminal.paste(clipboardText);
  } else {
    window.electronAPI.writeToTerminal(tab.id, clipboardText);
  }
  tab.terminal.focus();
}

async function pasteClipboardToActiveTerminal(event) {
  return pasteToTab(getActiveTab(), event);
}

/* --------------------------------------------------------------------------
   上下文菜单
   -------------------------------------------------------------------------- */

function buildContextMenu(tab) {
  const hasSelection = Boolean(tab && tab.terminal && tab.terminal.getSelection());
  const isRunning = Boolean(tab && tab.isRunning);
  const isExited = Boolean(tab && tab.status === 'exited');

  const items = [];
  items.push({
    icon: 'copy', label: '复制', shortcut: 'Ctrl+Shift+C',
    disabled: !hasSelection,
    action: () => copyTerminalSelection(tab, true)
  });
  items.push({
    icon: 'clipboard', label: '粘贴', shortcut: 'Ctrl+Shift+V',
    disabled: !isRunning,
    action: () => pasteToTab(tab)
  });
  items.push({ sep: true });
  items.push({
    icon: 'eraser', label: '清屏', shortcut: 'Ctrl+L',
    disabled: !tab || !tab.terminal,
    action: () => { tab.terminal.clear(); tab.terminal.focus(); }
  });

  if (isExited) {
    items.push({ sep: true });
    items.push({
      icon: 'rotate', label: tab.connection.type === 'local' ? '重新启动' : '重新连接',
      action: () => reconnectTab(tab)
    });
  }

  items.push({ sep: true });
  items.push({
    icon: 'x', label: '关闭标签', shortcut: 'Ctrl+W', danger: true,
    action: () => closeTerminalTab(tab.id)
  });

  contextMenu.innerHTML = items.map((item, index) => {
    if (item.sep) return `<div class="context-menu-sep"></div>`;
    const disabledAttr = item.disabled ? ' style="opacity:0.4;pointer-events:none;"' : '';
    return `<button class="context-menu-item${item.danger ? ' danger' : ''}" data-index="${index}"${disabledAttr}>
      ${icon(item.icon, 15)}<span>${escapeHtml(item.label)}</span>
      ${item.shortcut ? `<span class="shortcut">${escapeHtml(item.shortcut)}</span>` : ''}
    </button>`;
  }).join('');

  contextMenu.querySelectorAll('.context-menu-item').forEach((el) => {
    el.addEventListener('click', () => {
      const item = items[Number(el.dataset.index)];
      hideContextMenu();
      if (item && item.action) item.action();
    });
  });
}

function showContextMenu(event, tab) {
  contextMenuTab = tab;
  buildContextMenu(tab);

  // 先定位再显示；opacity:0 时元素仍有布局，可测量尺寸
  contextMenu.classList.remove('show');
  const rect = contextMenu.getBoundingClientRect();
  let x = event.clientX;
  let y = event.clientY;
  if (x + rect.width > window.innerWidth - 8) x = window.innerWidth - rect.width - 8;
  if (y + rect.height > window.innerHeight - 8) y = window.innerHeight - rect.height - 8;
  contextMenu.style.left = x + 'px';
  contextMenu.style.top = y + 'px';
  contextMenu.classList.add('show');
}

function hideContextMenu() {
  contextMenu.classList.remove('show');
  contextMenuTab = null;
}

document.addEventListener('click', (e) => {
  if (contextMenu.classList.contains('show') && !contextMenu.contains(e.target)) {
    hideContextMenu();
  }
});
window.addEventListener('blur', hideContextMenu);
window.addEventListener('resize', hideContextMenu);

/* --------------------------------------------------------------------------
   截图
   -------------------------------------------------------------------------- */

function beginScreenshotSelection() {
  const tab = getActiveTab();
  if (!tab || !tab.isRunning) {
    showToast('没有可输入的终端');
    return;
  }
  captureScreenRegionAndInsertPath();
}

async function captureScreenRegionAndInsertPath() {
  const tab = getActiveTab();
  if (!tab || !tab.isRunning) {
    showToast('没有可输入的终端');
    return;
  }

  if (isCapturingScreenRegion) return;

  isCapturingScreenRegion = true;
  btnScreenshot.disabled = true;

  try {
    const result = await window.electronAPI.captureScreenRegion();
    if (result.cancelled) return;

    if (!result.success) {
      showToast(result.error || '截图失败');
      if (tab.terminal) {
        tab.terminal.write('\r\n\x1b[31m截图失败: ' + cleanTerminalText(result.error) + '\x1b[0m\r\n');
      }
      return;
    }

    window.electronAPI.writeToTerminal(tab.id, quoteShellPath(result.path));
    showToast('截图路径已插入');
    tab.terminal.focus();
  } finally {
    isCapturingScreenRegion = false;
    btnScreenshot.disabled = false;
  }
}

async function captureFullscreenAndInsertPath() {
  const tab = getActiveTab();
  if (!tab || !tab.isRunning) {
    showToast('没有可输入的终端');
    return;
  }

  const result = await window.electronAPI.captureFullscreen();
  if (!result.success) {
    showToast(result.error || '全屏截图失败');
    if (tab.terminal) {
      tab.terminal.write('\r\n\x1b[31m全屏截图失败: ' + cleanTerminalText(result.error) + '\x1b[0m\r\n');
    }
    return;
  }

  window.electronAPI.writeToTerminal(tab.id, quoteShellPath(result.path));
  showToast('全屏截图路径已插入');
  tab.terminal.focus();
}

/* --------------------------------------------------------------------------
   连接表单模态框
   -------------------------------------------------------------------------- */

function showModal(isEdit = false) {
  modalTitle.textContent = isEdit ? '编辑连接' : '新建连接';
  modalOverlay.classList.add('show');
  // 自动聚焦第一个输入框
  requestAnimationFrame(() => {
    document.getElementById('connName').focus();
  });
}

function hideModal() {
  modalOverlay.classList.remove('show');
  clearForm();
  clearFormErrors();
  editingConnectionId = null;
}

function clearForm() {
  document.getElementById('connName').value = '';
  document.getElementById('connHost').value = '';
  document.getElementById('connPort').value = '22';
  document.getElementById('connUser').value = '';
  document.getElementById('connKeyPath').value = '';
  clearFormErrors();
}

function editConnection(conn) {
  editingConnectionId = conn.id;
  document.getElementById('connName').value = conn.name;
  document.getElementById('connHost').value = conn.host;
  document.getElementById('connPort').value = conn.port;
  document.getElementById('connUser').value = conn.user;
  document.getElementById('connAuthType').value = conn.authType || 'password';
  document.getElementById('connKeyPath').value = conn.keyPath || '';
  updateAuthFields();
  showModal(true);
}

async function saveConnection() {
  clearFormErrors();
  const name = document.getElementById('connName').value.trim();
  const host = document.getElementById('connHost').value.trim();
  const port = parseInt(document.getElementById('connPort').value);
  const user = document.getElementById('connUser').value.trim();
  const authType = document.getElementById('connAuthType').value;
  const keyPath = document.getElementById('connKeyPath').value.trim();
  let hasError = false;

  if (!name) { setFieldError('connName', '请输入连接名称'); hasError = true; }
  if (!host) {
    setFieldError('connHost', '请输入主机地址'); hasError = true;
  } else if (/\s/.test(host)) {
    setFieldError('connHost', '主机地址不能包含空格'); hasError = true;
  }
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    setFieldError('connPort', '端口必须是 1 到 65535'); hasError = true;
  }
  if (!user) {
    setFieldError('connUser', '请输入用户名'); hasError = true;
  } else if (/\s/.test(user)) {
    setFieldError('connUser', '用户名不能包含空格'); hasError = true;
  }
  if (authType === 'key' && !keyPath) {
    setFieldError('connKeyPath', '请输入密钥文件路径'); hasError = true;
  }

  if (hasError) {
    setFormError('请修正标红字段后再保存。');
    return;
  }

  const connection = {
    id: editingConnectionId || Date.now().toString(),
    name,
    host,
    port,
    user,
    authType,
    keyPath: authType === 'key' ? keyPath : undefined
  };

  if (editingConnectionId) {
    const index = connections.findIndex((c) => c.id === editingConnectionId);
    if (index !== -1) connections[index] = connection;
  } else {
    connections.push(connection);
  }

  const result = await window.electronAPI.saveConnections(connections);
  if (result.success) {
    hideModal();
    await loadConnections();
  } else {
    setFormError('保存失败: ' + result.error);
  }
}

function updateAuthFields() {
  const authType = document.getElementById('connAuthType').value;
  document.getElementById('keyGroup').style.display = authType === 'key' ? 'block' : 'none';
  authHelp.textContent = authType === 'key'
    ? '连接时会使用指定密钥文件，不会保存密码。'
    : '密码不会保存，连接后在终端里按 SSH 提示输入。';
  setFieldError('connKeyPath', '');
}

async function browseKeyFile() {
  const result = await window.electronAPI.selectKeyFile();
  if (result && result.success && result.path) {
    document.getElementById('connKeyPath').value = result.path;
    document.getElementById('connAuthType').value = 'key';
    updateAuthFields();
    setFieldError('connKeyPath', '');
  }
}

/* 模态框焦点圈（Tab 循环在模态框内） */
modalOverlay.addEventListener('keydown', (e) => {
  if (e.key !== 'Tab') return;
  const focusables = Array.from(
    modalOverlay.querySelectorAll('input, select, button, [tabindex]')
  ).filter((el) => el.offsetParent !== null && !el.disabled);
  if (focusables.length === 0) return;
  const first = focusables[0];
  const last = focusables[focusables.length - 1];
  if (e.shiftKey && document.activeElement === first) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && document.activeElement === last) {
    e.preventDefault();
    first.focus();
  }
});

/* --------------------------------------------------------------------------
   状态栏
   -------------------------------------------------------------------------- */

const STATUS_LABEL = {
  running: '运行中',
  connecting: '连接中',
  error: '出错',
  exited: '已退出',
  idle: '就绪'
};

function updateStatusBar() {
  const tab = getActiveTab();

  if (!tab) {
    statusConn.innerHTML = `<span class="status-dot"></span><span class="conn-label">无活动终端</span>`;
    statusSize.textContent = '';
    statusBadge.className = 'status-badge';
    statusBadge.textContent = STATUS_LABEL.idle;
    statusZoom.textContent = `${terminalFontSize}px`;
    return;
  }

  const conn = tab.connection;
  const isLocal = conn.type === 'local';
  const label = isLocal ? '本地终端' : `${conn.user}@${conn.host}:${conn.port}`;
  statusConn.innerHTML = `<span class="status-dot ${tab.status}"></span><span class="conn-label">${escapeHtml(label)}</span>`;

  statusSize.textContent = tab.terminal ? `${tab.terminal.cols}×${tab.terminal.rows}` : '';
  statusZoom.textContent = `${terminalFontSize}px`;

  statusBadge.className = 'status-badge ' + tab.status;
  statusBadge.textContent = STATUS_LABEL[tab.status] || tab.status;
}

/* --------------------------------------------------------------------------
   侧栏控制（折叠 / 拖拽宽度 / 布局持久化）
   -------------------------------------------------------------------------- */

function loadLayout() {
  try {
    return JSON.parse(localStorage.getItem(LAYOUT_STORAGE_KEY) || '{}');
  } catch (error) {
    return {};
  }
}

function saveLayout() {
  localStorage.setItem(LAYOUT_STORAGE_KEY, JSON.stringify({
    sidebarWidth: sidebar.getBoundingClientRect().width,
    sidebarCollapsed: appContainer.classList.contains('sidebar-collapsed'),
    fontSize: terminalFontSize
  }));
}

function initSidebarControls() {
  const savedLayout = loadLayout();

  if (Number.isFinite(savedLayout.sidebarWidth)) {
    sidebar.style.width = Math.min(520, Math.max(190, savedLayout.sidebarWidth)) + 'px';
  }
  if (savedLayout.sidebarCollapsed) {
    appContainer.classList.add('sidebar-collapsed');
  }
  if (Number.isFinite(savedLayout.fontSize)) {
    terminalFontSize = Math.min(FONT_MAX, Math.max(FONT_MIN, savedLayout.fontSize));
  }

  btnHideSidebar.addEventListener('click', () => {
    appContainer.classList.add('sidebar-collapsed');
    saveLayout();
    requestAnimationFrame(() => {
      fitTerminal();
      syncTerminalScroll();
    });
  });

  btnShowSidebar.addEventListener('click', () => {
    appContainer.classList.remove('sidebar-collapsed');
    saveLayout();
    requestAnimationFrame(() => {
      fitTerminal();
      syncTerminalScroll();
    });
  });

  let resizing = false;
  sidebarResizer.addEventListener('mousedown', (event) => {
    event.preventDefault();
    resizing = true;
    sidebarResizer.classList.add('resizing');
  });
  document.addEventListener('mousemove', (event) => {
    if (!resizing) return;
    const width = Math.min(520, Math.max(190, event.clientX));
    sidebar.style.width = width + 'px';
    fitTerminal();
  });
  document.addEventListener('mouseup', () => {
    if (!resizing) return;
    resizing = false;
    sidebarResizer.classList.remove('resizing');
    saveLayout();
    fitTerminal();
  });
}

/* --------------------------------------------------------------------------
   全局键盘快捷键
   -------------------------------------------------------------------------- */

function switchTabBy(offset) {
  const ids = Array.from(terminals.keys());
  if (ids.length === 0) return;
  const currentIndex = ids.indexOf(activeTerminalId);
  const nextIndex = (currentIndex + offset + ids.length) % ids.length;
  activateTerminal(ids[nextIndex]);
}

function jumpToTab(index) {
  const ids = Array.from(terminals.keys());
  if (index < ids.length) {
    activateTerminal(ids[index]);
  }
}

document.addEventListener('keydown', (e) => {
  const modalOpen = modalOverlay.classList.contains('show');
  const confirmOpen = confirmOverlay.classList.contains('show');

  // Escape：依次关闭 上下文菜单 → 确认框 → 模态框 → 截图
  if (e.key === 'Escape') {
    if (contextMenu.classList.contains('show')) { hideContextMenu(); return; }
    if (confirmOpen) { settleConfirm(false); return; }
    if (modalOpen) { hideModal(); return; }
    if (screenshotOverlay.classList.contains('show')) { endScreenshotSelection(); return; }
    return;
  }

  // 确认框打开时，Enter 确认
  if (confirmOpen) {
    if (e.key === 'Enter') { e.preventDefault(); settleConfirm(true); }
    return;
  }

  // 模态框内：Enter 提交，其余快捷键不生效
  if (modalOpen) {
    if (e.key === 'Enter') {
      e.preventDefault();
      saveConnection();
    }
    return;
  }

  // 在普通表单输入框中不触发全局快捷键（xterm 的辅助 textarea 除外）
  const isXtermHelper = e.target.classList && e.target.classList.contains('xterm-helper-textarea');
  const inFormField = !isXtermHelper && /^(INPUT|SELECT|TEXTAREA)$/.test(e.target.tagName);
  if (inFormField) return;

  if (e.key === 'F1') {
    e.preventDefault();
    beginScreenshotSelection();
    return;
  }

  const mod = e.ctrlKey || e.metaKey;
  if (!mod) return;

  const key = e.key.toLowerCase();

  if (key === 't') { e.preventDefault(); launchLocalTerminal(); return; }
  if (key === 'w') { e.preventDefault(); closeTerminalTab(activeTerminalId); return; }
  if (key === 'tab') { e.preventDefault(); switchTabBy(e.shiftKey ? -1 : 1); return; }
  if (key === '=' || key === '+') { e.preventDefault(); zoomFont(1); return; }
  if (key === '-') { e.preventDefault(); zoomFont(-1); return; }
  if (key === '0') { e.preventDefault(); setFontSize(FONT_DEFAULT); return; }
  if (!e.shiftKey && !e.altKey && /^[1-9]$/.test(e.key)) {
    e.preventDefault();
    jumpToTab(parseInt(e.key, 10) - 1);
    return;
  }
}, true); // 捕获阶段，先于 xterm 处理

/* --------------------------------------------------------------------------
   终端事件（来自主进程）
   -------------------------------------------------------------------------- */

window.electronAPI.onTerminalData(({ id, data }) => {
  const tab = terminals.get(id);
  if (tab && tab.terminal) {
    const wasAtBottom = isTerminalAtBottom(tab);
    tab.terminal.write(data, () => {
      syncTerminalScroll(tab, { keepBottom: wasAtBottom });
    });
  }
});

window.electronAPI.onTerminalError(({ id, error }) => {
  const tab = terminals.get(id);
  if (tab && tab.terminal) {
    tab.terminal.writeln('');
    tab.terminal.write('\x1b[31m错误: ' + cleanTerminalText(error) + '\x1b[0m\r\n', () => {
      syncTerminalScroll(tab, { keepBottom: true });
    });
  }
});

window.electronAPI.onTerminalExit(({ id, code }) => {
  const tab = terminals.get(id);
  if (tab && tab.terminal) {
    setTabStatus(tab, 'exited');
    tab.terminal.writeln('');
    tab.terminal.write('\x1b[33m进程已退出，代码: ' + cleanTerminalText(code) + '\x1b[0m\r\n', () => {
      syncTerminalScroll(tab, { keepBottom: true });
    });
    showExitOverlay(tab, code);
  }
});

window.electronAPI.onTerminalCwd(({ id, cwd }) => {
  updateLocalTerminalCwd(id, cwd);
});

/* 主进程请求确认关闭窗口（有运行中的终端时） */
if (window.electronAPI.onConfirmClose) {
  window.electronAPI.onConfirmClose(async ({ count }) => {
    const ok = await showConfirm({
      title: '退出应用',
      message: `还有 ${count} 个终端正在运行，退出将终止这些会话。确定要退出吗？`,
      okLabel: '退出',
      danger: true
    });
    window.electronAPI.respondClose(ok);
  });
}

/* --------------------------------------------------------------------------
   截图选区（窗口内区域，保留原实现）
   -------------------------------------------------------------------------- */

function endScreenshotSelection() {
  screenshotOverlay.classList.remove('show');
  screenshotSelection.classList.remove('show');
  screenshotStart = null;
  screenshotRect = null;
  isSelectingScreenshot = false;
}

function updateScreenshotSelection(rect) {
  screenshotRect = rect;
  screenshotSelection.style.left = rect.x + 'px';
  screenshotSelection.style.top = rect.y + 'px';
  screenshotSelection.style.width = rect.width + 'px';
  screenshotSelection.style.height = rect.height + 'px';
  screenshotSelection.classList.add('show');
}

async function confirmScreenshotSelection() {
  const tab = getActiveTab();
  if (!tab || !tab.isRunning) {
    endScreenshotSelection();
    showToast('没有可输入的终端');
    return;
  }

  if (!screenshotRect || screenshotRect.width < 8 || screenshotRect.height < 8) {
    showToast('请先选择截图区域');
    return;
  }

  const rect = { ...screenshotRect };
  endScreenshotSelection();

  const result = await window.electronAPI.captureScreenshot(rect);
  if (!result.success) {
    showToast(result.error || '截图失败');
    if (tab.terminal) {
      tab.terminal.write('\r\n\x1b[31m截图失败: ' + cleanTerminalText(result.error) + '\x1b[0m\r\n');
    }
    return;
  }

  window.electronAPI.writeToTerminal(tab.id, quoteShellPath(result.path));
  showToast('截图路径已插入');
  tab.terminal.focus();
}

function initScreenshotSelection() {
  screenshotOverlay.addEventListener('mousedown', (event) => {
    if (event.target.closest('.screenshot-actions')) return;
    event.preventDefault();
    isSelectingScreenshot = true;
    screenshotStart = { x: event.clientX, y: event.clientY };
    updateScreenshotSelection({ x: event.clientX, y: event.clientY, width: 1, height: 1 });
  });

  screenshotOverlay.addEventListener('mousemove', (event) => {
    if (!isSelectingScreenshot || !screenshotStart) return;
    const x = Math.min(screenshotStart.x, event.clientX);
    const y = Math.min(screenshotStart.y, event.clientY);
    const width = Math.abs(event.clientX - screenshotStart.x);
    const height = Math.abs(event.clientY - screenshotStart.y);
    updateScreenshotSelection({ x, y, width, height });
  });

  screenshotOverlay.addEventListener('mouseup', () => {
    isSelectingScreenshot = false;
  });

  btnCancelScreenshot.addEventListener('click', endScreenshotSelection);
  btnConfirmScreenshot.addEventListener('click', confirmScreenshotSelection);
}

/* --------------------------------------------------------------------------
   初始化
   -------------------------------------------------------------------------- */

function initTerminalEvents() {
  window.addEventListener('resize', () => {
    fitTerminal();
    syncTerminalScroll();
  });
}

btnAdd.addEventListener('click', () => {
  editingConnectionId = null;
  clearForm();
  updateAuthFields();
  showModal();
});
document.getElementById('btnCancel').addEventListener('click', hideModal);
document.getElementById('btnSave').addEventListener('click', saveConnection);
document.getElementById('connAuthType').addEventListener('change', updateAuthFields);
document.getElementById('btnBrowseKey').addEventListener('click', browseKeyFile);

btnLocal.addEventListener('click', launchLocalTerminal);
btnScreenshot.addEventListener('click', beginScreenshotSelection);
btnFullscreenScreenshot.addEventListener('click', captureFullscreenAndInsertPath);

modalOverlay.addEventListener('click', (e) => {
  if (e.target === modalOverlay) hideModal();
});

searchInput.addEventListener('input', () => renderConnections());

// 空状态快捷操作
document.getElementById('placeholderLocal').addEventListener('click', launchLocalTerminal);
document.getElementById('placeholderNewConn').addEventListener('click', () => {
  editingConnectionId = null;
  clearForm();
  updateAuthFields();
  showModal();
});

initSidebarControls();
initTerminalEvents();
initScreenshotSelection();
updateStatusBar();
loadConnections();
