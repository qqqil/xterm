const { app, BrowserWindow, ipcMain, screen, clipboard } = require('electron');
const path = require('path');
const fs = require('fs');
const os = require('os');
const { execFile } = require('child_process');
const pty = require('node-pty');

let mainWindow;
let screenshotOverlayWindow = null;
const terminalProcesses = new Map();
let nextTerminalId = 1;

// 连接配置文件路径
const CONFIG_PATH = path.join(app.getPath('userData'), 'connections.json');

function createWindow() {
  mainWindow = new BrowserWindow({
    width: 1400,
    height: 800,
    icon: path.join(__dirname, 'assets', 'icon.png'),
    webPreferences: {
      nodeIntegration: false,
      contextIsolation: true,
      preload: path.join(__dirname, 'preload.js')
    },
    title: 'xterm'
  });

  mainWindow.loadFile('index.html');

  if (process.argv.includes('--dev')) {
    mainWindow.webContents.openDevTools();
  }

  mainWindow.on('closed', () => {
    closeAllTerminals();
    mainWindow = null;
  });
}

app.whenReady().then(createWindow);

app.on('window-all-closed', () => {
  closeAllTerminals();
  if (process.platform !== 'darwin') {
    app.quit();
  }
});

app.on('activate', () => {
  if (BrowserWindow.getAllWindows().length === 0) {
    createWindow();
  }
});

function closeAllTerminals() {
  for (const terminalProcess of terminalProcesses.values()) {
    terminalProcess.removeAllListeners();
    terminalProcess.kill();
  }
  terminalProcesses.clear();
}

function sendToRenderer(channel, payload) {
  if (!mainWindow || mainWindow.isDestroyed() || mainWindow.webContents.isDestroyed()) {
    return;
  }
  mainWindow.webContents.send(channel, payload);
}

function makeScreenshotPath() {
  const dir = path.join(os.homedir(), '.xterm');
  const now = new Date();
  const timestamp = [
    now.getFullYear(),
    String(now.getMonth() + 1).padStart(2, '0'),
    String(now.getDate()).padStart(2, '0'),
    '-',
    String(now.getHours()).padStart(2, '0'),
    String(now.getMinutes()).padStart(2, '0'),
    String(now.getSeconds()).padStart(2, '0'),
    '-',
    String(now.getMilliseconds()).padStart(3, '0')
  ].join('');

  return path.join(dir, `screenshot-${timestamp}.png`);
}

function getScreenshotOverlayHtml() {
  return `
<!DOCTYPE html>
<html>
<head>
  <meta charset="UTF-8">
  <style>
    html, body {
      width: 100%;
      height: 100%;
      margin: 0;
      overflow: hidden;
      cursor: crosshair;
      user-select: none;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      background: rgba(0, 0, 0, 0.28);
    }
    #selection {
      position: absolute;
      display: none;
      border: 1px solid #0a84ff;
      background: rgba(10, 132, 255, 0.16);
      box-shadow: 0 0 0 9999px rgba(0, 0, 0, 0.42);
      border-radius: 6px;
      pointer-events: none;
    }
    #actions {
      position: absolute;
      left: 18px;
      top: 56px;
      display: flex;
      gap: 8px;
      padding: 8px;
      border: 1px solid rgba(255, 255, 255, 0.16);
      border-radius: 12px;
      background: rgba(44, 44, 46, 0.94);
      box-shadow: 0 16px 40px rgba(0, 0, 0, 0.36);
    }
    button {
      border: 0;
      border-radius: 8px;
      padding: 7px 14px;
      background: rgba(255, 255, 255, 0.12);
      color: #f5f5f7;
      font-size: 13px;
      font-weight: 600;
      cursor: pointer;
    }
    button.primary {
      background: #0a84ff;
      color: #fff;
    }
    #hint {
      position: fixed;
      top: 16px;
      left: 50%;
      transform: translateX(-50%);
      padding: 8px 12px;
      border-radius: 999px;
      background: rgba(44, 44, 46, 0.92);
      color: #f5f5f7;
      font-size: 13px;
      pointer-events: none;
    }
  </style>
</head>
<body>
  <div id="hint">拖拽选择截图区域，按 Esc 取消</div>
  <div id="selection"></div>
  <div id="actions">
    <button id="cancel">取消</button>
    <button class="primary" id="confirm">确定</button>
  </div>
  <script>
    const { ipcRenderer } = require('electron');
    const selection = document.getElementById('selection');
    let start = null;
    let rect = null;
    let selecting = false;

    function setRect(nextRect) {
      rect = nextRect;
      selection.style.display = 'block';
      selection.style.left = nextRect.x + 'px';
      selection.style.top = nextRect.y + 'px';
      selection.style.width = nextRect.width + 'px';
      selection.style.height = nextRect.height + 'px';
      positionActions(nextRect);
    }

    function positionActions(nextRect) {
      const actions = document.getElementById('actions');
      const margin = 10;
      const width = actions.offsetWidth || 150;
      const height = actions.offsetHeight || 42;
      let left = nextRect.x;
      let top = nextRect.y + nextRect.height + margin;

      if (top + height > window.innerHeight - margin) {
        top = nextRect.y - height - margin;
      }

      left = Math.max(margin, Math.min(left, window.innerWidth - width - margin));
      top = Math.max(margin, Math.min(top, window.innerHeight - height - margin));

      actions.style.left = left + 'px';
      actions.style.top = top + 'px';
    }

    document.addEventListener('mousedown', (event) => {
      if (event.target.closest('#actions')) return;
      selecting = true;
      start = { x: event.clientX, y: event.clientY };
      setRect({ x: event.clientX, y: event.clientY, width: 1, height: 1 });
    });

    document.addEventListener('mousemove', (event) => {
      if (!selecting || !start) return;
      setRect({
        x: Math.min(start.x, event.clientX),
        y: Math.min(start.y, event.clientY),
        width: Math.abs(event.clientX - start.x),
        height: Math.abs(event.clientY - start.y)
      });
    });

    document.addEventListener('mouseup', () => {
      selecting = false;
    });

    document.getElementById('cancel').addEventListener('click', () => {
      ipcRenderer.send('screenshot-region-cancel');
    });

    document.getElementById('confirm').addEventListener('click', () => {
      if (!rect || rect.width < 8 || rect.height < 8) return;
      ipcRenderer.send('screenshot-region-selected', rect);
    });

    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') {
        ipcRenderer.send('screenshot-region-cancel');
      }
    });
  </script>
</body>
</html>`;
}

function closeScreenshotOverlay() {
  if (screenshotOverlayWindow && !screenshotOverlayWindow.isDestroyed()) {
    screenshotOverlayWindow.close();
  }
  screenshotOverlayWindow = null;
}

function selectScreenRegion() {
  return new Promise((resolve) => {
    closeScreenshotOverlay();

    const display = screen.getPrimaryDisplay();
    screenshotOverlayWindow = new BrowserWindow({
      x: display.bounds.x,
      y: display.bounds.y,
      width: display.bounds.width,
      height: display.bounds.height,
      frame: false,
      transparent: true,
      resizable: false,
      movable: false,
      fullscreenable: false,
      skipTaskbar: true,
      alwaysOnTop: true,
      webPreferences: {
        nodeIntegration: true,
        contextIsolation: false
      }
    });

    screenshotOverlayWindow.setAlwaysOnTop(true, 'screen-saver');
    screenshotOverlayWindow.loadURL(`data:text/html;charset=utf-8,${encodeURIComponent(getScreenshotOverlayHtml())}`);

    const cleanup = () => {
      ipcMain.removeListener('screenshot-region-selected', onSelected);
      ipcMain.removeListener('screenshot-region-cancel', onCancel);
      closeScreenshotOverlay();
    };

    const onSelected = (event, rect) => {
      cleanup();
      resolve({ rect, display });
    };

    const onCancel = () => {
      cleanup();
      resolve(null);
    };

    screenshotOverlayWindow.on('closed', () => {
      screenshotOverlayWindow = null;
    });

    ipcMain.once('screenshot-region-selected', onSelected);
    ipcMain.once('screenshot-region-cancel', onCancel);
  });
}

async function capturePrimaryScreen(rect = null) {
  throw new Error('当前环境使用系统截图工具，不支持 Electron 屏幕捕获');
}

function saveScreenshotImage(image) {
  const filePath = makeScreenshotPath();
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, image.toPNG());
  return filePath;
}

function runSpectacle(args, filePath) {
  return new Promise((resolve) => {
    execFile('spectacle', args, (error, stdout, stderr) => {
      if (error) {
        resolve({
          success: false,
          cancelled: !fs.existsSync(filePath),
          error: stderr || stdout || error.message
        });
        return;
      }

      if (!fs.existsSync(filePath)) {
        resolve({ success: false, cancelled: true, error: '截图已取消' });
        return;
      }

      resolve({ success: true, path: filePath });
    });
  });
}

function captureWithSpectacle(mode) {
  const filePath = makeScreenshotPath();
  fs.mkdirSync(path.dirname(filePath), { recursive: true });

  const modeArgs = mode === 'region' ? ['--region'] : ['--fullscreen'];
  return runSpectacle([
    '--background',
    '--nonotify',
    ...modeArgs,
    '--output',
    filePath
  ], filePath);
}

// 读取连接列表
ipcMain.handle('connections:load', () => {
  try {
    if (fs.existsSync(CONFIG_PATH)) {
      const data = fs.readFileSync(CONFIG_PATH, 'utf-8');
      return JSON.parse(data);
    }
  } catch (error) {
    console.error('读取连接配置失败:', error);
  }
  return [];
});

// 保存连接列表
ipcMain.handle('connections:save', (event, connections) => {
  try {
    const dir = path.dirname(CONFIG_PATH);
    if (!fs.existsSync(dir)) {
      fs.mkdirSync(dir, { recursive: true });
    }
    fs.writeFileSync(CONFIG_PATH, JSON.stringify(connections, null, 2), 'utf-8');
    return { success: true };
  } catch (error) {
    console.error('保存连接配置失败:', error);
    return { success: false, error: error.message };
  }
});

// 删除连接
ipcMain.handle('connections:delete', (event, connectionId) => {
  try {
    if (fs.existsSync(CONFIG_PATH)) {
      const data = fs.readFileSync(CONFIG_PATH, 'utf-8');
      const connections = JSON.parse(data);
      const filtered = connections.filter(c => c.id !== connectionId);
      fs.writeFileSync(CONFIG_PATH, JSON.stringify(filtered, null, 2), 'utf-8');
      return { success: true };
    }
  } catch (error) {
    console.error('删除连接失败:', error);
    return { success: false, error: error.message };
  }
});

ipcMain.handle('screenshot:capture', async (event, rect = null) => {
  try {
    if (!mainWindow || mainWindow.isDestroyed()) {
      return { success: false, error: '窗口不可用' };
    }

    const image = rect
      ? await mainWindow.capturePage({
          x: Math.max(0, Math.round(rect.x)),
          y: Math.max(0, Math.round(rect.y)),
          width: Math.max(1, Math.round(rect.width)),
          height: Math.max(1, Math.round(rect.height))
        })
      : await mainWindow.capturePage();
    const filePath = makeScreenshotPath();
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.writeFileSync(filePath, image.toPNG());

    return { success: true, path: filePath };
  } catch (error) {
    console.error('截图失败:', error);
    return { success: false, error: error.message };
  }
});

ipcMain.handle('screenshot:capture-fullscreen', async () => {
  try {
    return await captureWithSpectacle('fullscreen');
  } catch (error) {
    console.error('全屏截图失败:', error);
    return { success: false, error: error.message };
  }
});

ipcMain.handle('screenshot:capture-screen-region', async () => {
  try {
    return await captureWithSpectacle('region');
  } catch (error) {
    console.error('屏幕区域截图失败:', error);
    return { success: false, error: error.message };
  }
});

ipcMain.handle('clipboard:write-text', (event, text) => {
  clipboard.writeText(String(text ?? ''));
  return { success: true };
});

ipcMain.handle('clipboard:read-text', () => {
  return clipboard.readText();
});

// 启动本地终端
ipcMain.handle('terminal:launch', (event, options = {}) => {
  return new Promise((resolve) => {
    const terminalId = options.id || String(nextTerminalId++);

    if (terminalProcesses.has(terminalId)) {
      terminalProcesses.get(terminalId).kill();
      terminalProcesses.delete(terminalId);
    }

    let shell;
    let args = [];

    if (options.type === 'ssh' && options.host && options.user) {
      // SSH 连接 - 使用 ssh 命令
      shell = 'ssh';
      args = [
        '-o', 'StrictHostKeyChecking=no',
        '-o', 'UserKnownHostsFile=/dev/null',
        '-t'  // 强制分配 tty
      ];

      if (options.port && options.port !== 22) {
        args.push('-p', options.port);
      }

      if (options.keyPath) {
        const expandedPath = options.keyPath.replace(/^~/, os.homedir());
        args.push('-i', expandedPath);
      }

      args.push(`${options.user}@${options.host}`);
    } else {
      // 本地终端
      shell = process.env.SHELL || (os.platform() === 'win32' ? 'cmd.exe' : 'bash');
      args = os.platform() === 'win32' ? [] : ['--login', '-i'];
    }

    try {
      // 使用 node-pty 创建伪终端
      const terminalProcess = pty.spawn(shell, args, {
        name: 'xterm-256color',
        cols: Number(options.cols) || 120,
        rows: Number(options.rows) || 40,
        cwd: os.homedir(),
        env: process.env
      });

      terminalProcesses.set(terminalId, terminalProcess);

      // 接收终端输出
      terminalProcess.on('data', (data) => {
        sendToRenderer('terminal:data', { id: terminalId, data });
      });

      terminalProcess.on('exit', (code) => {
        sendToRenderer('terminal:exit', { id: terminalId, code });
        terminalProcesses.delete(terminalId);
      });

      terminalProcess.on('error', (error) => {
        sendToRenderer('terminal:error', { id: terminalId, error: error.message });
        terminalProcesses.delete(terminalId);
        resolve({ success: false, id: terminalId, error: error.message });
      });

      resolve({ success: true, id: terminalId });
    } catch (error) {
      console.error('启动终端失败:', error);
      terminalProcesses.delete(terminalId);
      resolve({ success: false, id: terminalId, error: error.message });
    }
  });
});

// 向终端发送数据。终端输入是高频路径，使用单向 IPC 避免每个按键等待 invoke 响应。
ipcMain.on('terminal:write', (event, terminalId, data) => {
  const terminalProcess = terminalProcesses.get(terminalId);
  if (terminalProcess) {
    try {
      terminalProcess.write(data);
    } catch (error) {
      console.error('写入终端失败:', error);
      sendToRenderer('terminal:error', { id: terminalId, error: error.message });
    }
  }
});

// 调整终端大小
ipcMain.handle('terminal:resize', (event, terminalId, cols, rows) => {
  const terminalProcess = terminalProcesses.get(terminalId);
  if (terminalProcess) {
    try {
      terminalProcess.resize(cols, rows);
      return { success: true };
    } catch (error) {
      return { success: false, error: error.message };
    }
  }
  return { success: false };
});

// 关闭终端
ipcMain.handle('terminal:close', (event, terminalId) => {
  const terminalProcess = terminalProcesses.get(terminalId);
  if (terminalProcess) {
    terminalProcess.removeAllListeners();
    terminalProcess.kill();
    terminalProcesses.delete(terminalId);
  }
  return { success: true };
});
