const { contextBridge, ipcRenderer } = require('electron');

contextBridge.exposeInMainWorld('electronAPI', {
  // 连接管理
  loadConnections: () => ipcRenderer.invoke('connections:load'),
  saveConnections: (connections) => ipcRenderer.invoke('connections:save', connections),
  deleteConnection: (connectionId) => ipcRenderer.invoke('connections:delete', connectionId),

  // 文件对话框
  selectKeyFile: () => ipcRenderer.invoke('dialog:select-key-file'),

  // 截图
  captureScreenshot: (rect) => ipcRenderer.invoke('screenshot:capture', rect),
  captureScreenRegion: () => ipcRenderer.invoke('screenshot:capture-screen-region'),
  captureFullscreen: () => ipcRenderer.invoke('screenshot:capture-fullscreen'),
  
  // 终端操作
  getLocalTerminalInfo: () => ipcRenderer.invoke('terminal:local-info'),
  launchTerminal: (options) => ipcRenderer.invoke('terminal:launch', options),
  writeToTerminal: (terminalId, data) => ipcRenderer.send('terminal:write', terminalId, data),
  resizeTerminal: (terminalId, cols, rows) => ipcRenderer.invoke('terminal:resize', terminalId, cols, rows),
  closeTerminal: (terminalId) => ipcRenderer.invoke('terminal:close', terminalId),
  
  // 终端事件监听
  onTerminalData: (callback) => {
    ipcRenderer.on('terminal:data', (event, payload) => callback(payload));
  },
  onTerminalError: (callback) => {
    ipcRenderer.on('terminal:error', (event, payload) => callback(payload));
  },
  onTerminalExit: (callback) => {
    ipcRenderer.on('terminal:exit', (event, payload) => callback(payload));
  },
  onTerminalCwd: (callback) => {
    ipcRenderer.on('terminal:cwd', (event, payload) => callback(payload));
  },

  // 窗口关闭确认
  onConfirmClose: (callback) => {
    ipcRenderer.on('window:confirm-close', (event, payload) => callback(payload));
  },
  respondClose: (confirmed) => ipcRenderer.send('window:close-response', confirmed),

  // 剪贴板操作
  copyToClipboard: (text) => ipcRenderer.invoke('clipboard:write-text', text),
  getClipboardText: () => ipcRenderer.invoke('clipboard:read-text')
});
