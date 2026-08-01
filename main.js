const { app, BrowserWindow, ipcMain, clipboard, dialog, Menu } = require('electron');
const path = require('path');
const fs = require('fs');
const os = require('os');
const { execFile } = require('child_process');
const pty = require('node-pty');

let mainWindow;
const terminalProcesses = new Map();
const terminalCwdWatchers = new Map();
let nextTerminalId = 1;
let forceCloseWindow = false;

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

  // 有运行中的终端时，关闭前先向渲染进程请求确认
  mainWindow.on('close', (event) => {
    const canAsk = mainWindow && !mainWindow.isDestroyed() && !mainWindow.webContents.isDestroyed();
    if (!forceCloseWindow && terminalProcesses.size > 0 && canAsk) {
      event.preventDefault();
      sendToRenderer('window:confirm-close', { count: terminalProcesses.size });
    }
  });

  mainWindow.on('closed', () => {
    closeAllTerminals();
    mainWindow = null;
  });
}

// 渲染进程对关闭确认的回应
ipcMain.on('window:close-response', (event, confirmed) => {
  if (confirmed && mainWindow && !mainWindow.isDestroyed()) {
    forceCloseWindow = true;
    mainWindow.close();
  }
});

app.whenReady().then(() => {
  // 移除默认菜单栏及其内置快捷键（如 Ctrl+W 关窗口），快捷键由渲染进程统一管理
  Menu.setApplicationMenu(null);
  createWindow();
});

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
  for (const watcher of terminalCwdWatchers.values()) {
    clearInterval(watcher.interval);
  }
  terminalCwdWatchers.clear();
}

function sendToRenderer(channel, payload) {
  if (!mainWindow || mainWindow.isDestroyed() || mainWindow.webContents.isDestroyed()) {
    return;
  }
  mainWindow.webContents.send(channel, payload);
}

function closeTerminalProcess(terminalId) {
  const terminalProcess = terminalProcesses.get(terminalId);
  if (terminalProcess) {
    terminalProcess.removeAllListeners();
    terminalProcess.kill();
    terminalProcesses.delete(terminalId);
  }

  stopTerminalCwdWatcher(terminalId);
}

function getProcessCwd(pid) {
  if (!pid || os.platform() !== 'linux') {
    return null;
  }

  try {
    return fs.realpathSync(`/proc/${pid}/cwd`);
  } catch {
    return null;
  }
}

function stopTerminalCwdWatcher(terminalId) {
  const watcher = terminalCwdWatchers.get(terminalId);
  if (!watcher) return;

  clearInterval(watcher.interval);
  terminalCwdWatchers.delete(terminalId);
}

function startTerminalCwdWatcher(terminalId, terminalProcess) {
  if (os.platform() !== 'linux') {
    return;
  }

  stopTerminalCwdWatcher(terminalId);

  const watcher = {
    cwd: null,
    interval: null
  };

  function emitCwdIfChanged() {
    const cwd = getProcessCwd(terminalProcess.pid);
    if (!cwd || cwd === watcher.cwd) return;

    watcher.cwd = cwd;
    sendToRenderer('terminal:cwd', { id: terminalId, cwd });
  }

  emitCwdIfChanged();
  watcher.interval = setInterval(emitCwdIfChanged, 800);
  terminalCwdWatchers.set(terminalId, watcher);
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

function runSpectacle(args, filePath) {
  return new Promise((resolve) => {
    execFile('spectacle', args, (error, stdout, stderr) => {
      if (error) {
        if (error.code === 'ENOENT') {
          resolve({
            success: false,
            cancelled: false,
            error: '未检测到 spectacle 截图工具，请安装后重试'
          });
          return;
        }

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

// 选择密钥文件（原生文件对话框）
ipcMain.handle('dialog:select-key-file', async () => {
  try {
    const result = await dialog.showOpenDialog(mainWindow, {
      title: '选择密钥文件',
      defaultPath: path.join(os.homedir(), '.ssh'),
      properties: ['openFile', 'showHiddenFiles']
    });
    if (result.canceled || result.filePaths.length === 0) {
      return { success: false };
    }
    return { success: true, path: result.filePaths[0] };
  } catch (error) {
    console.error('选择密钥文件失败:', error);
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

ipcMain.handle('terminal:local-info', () => {
  return {
    cwd: os.homedir()
  };
});

// 启动本地终端
ipcMain.handle('terminal:launch', (event, options = {}) => {
  return new Promise((resolve) => {
    const terminalId = options.id || String(nextTerminalId++);

    if (terminalProcesses.has(terminalId)) {
      closeTerminalProcess(terminalId);
    }

    let shell;
    let args = [];

    if (options.type === 'ssh' && options.host && options.user) {
      // SSH 连接 - 使用 ssh 命令
      shell = 'ssh';
      args = [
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
      if (options.type !== 'ssh') {
        startTerminalCwdWatcher(terminalId, terminalProcess);
      }

      // 接收终端输出
      terminalProcess.on('data', (data) => {
        sendToRenderer('terminal:data', { id: terminalId, data });
      });

      terminalProcess.on('exit', (code) => {
        sendToRenderer('terminal:exit', { id: terminalId, code });
        terminalProcesses.delete(terminalId);
        stopTerminalCwdWatcher(terminalId);
      });

      terminalProcess.on('error', (error) => {
        sendToRenderer('terminal:error', { id: terminalId, error: error.message });
        terminalProcesses.delete(terminalId);
        stopTerminalCwdWatcher(terminalId);
        resolve({ success: false, id: terminalId, error: error.message });
      });

      resolve({ success: true, id: terminalId });
    } catch (error) {
      console.error('启动终端失败:', error);
      terminalProcesses.delete(terminalId);
      stopTerminalCwdWatcher(terminalId);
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
  closeTerminalProcess(terminalId);
  return { success: true };
});
