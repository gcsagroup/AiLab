const { contextBridge, ipcRenderer, webUtils } = require('electron');
contextBridge.exposeInMainWorld('ailabHF', {
  filePath: file => webUtils.getPathForFile(file),
  pickAssetPath: kind => ipcRenderer.invoke('ailab:asset-path', kind),
  runtime: (action, component) => ipcRenderer.invoke('ailab:runtime', action, component),
  request: (action, payload) => ipcRenderer.invoke('ailab:official-models', action, payload)
});
