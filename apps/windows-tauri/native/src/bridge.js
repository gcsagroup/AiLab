(() => {
  if (window !== window.top || !['http://tauri.localhost', 'https://tauri.localhost'].includes(location.origin)) return;
  const invoke = (cmd, params) => window.__TAURI_INTERNALS__.invoke(cmd, params);
  const files = new Map();
  let nextFileId = 0;
  window.chrome.webview.addEventListener('message', event => {
    const data = event.data;
    if (data?.type !== 'ailab-file') return;
    const resolve = files.get(data.id);
    if (resolve) { files.delete(data.id); resolve(data.path); }
  });
  Object.defineProperty(window, 'ailabHF', {value: Object.freeze({
    remoteNodes: true,
    filePath(file) {
      const id = ++nextFileId;
      return new Promise((resolve, reject) => {
        files.set(id, resolve);
        try { window.chrome.webview.postMessageWithAdditionalObjects(JSON.stringify({ailabFile:id}), [file]); }
        catch (error) { files.delete(id); reject(error); }
      });
    },
    pickAssetPath: kind => invoke('pick_asset', { kind }),
    runtime: (action, component) => invoke('runtime', { action, component:component ?? null }),
    request: (action, payload) => invoke('workbench', { action, payload })
  })});
})();
