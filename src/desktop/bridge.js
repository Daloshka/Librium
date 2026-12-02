function libriumBridge(platform, smoke, language) {
  const calls = new Map();
  const prefix = Array.from(crypto.getRandomValues(new Uint32Array(4))).join('-');
  const slow = new Set(['saveCertificate', 'installCertificate', 'exportRules', 'importRules',
    'exportHar', 'importHar', 'harFinish', 'saveMedia', 'setSystemProxy', 'openUpdate']);
  let next = 0;
  const invoke = (command, ...args) => new Promise((resolve, reject) => {
    const id = prefix + ':' + next++;
    const timeout = setTimeout(() => {
      calls.delete(id);
      reject(Error('Librium operation timed out'));
    }, slow.has(command) ? 600_000 : 60_000);
    calls.set(id, {resolve, reject, timeout});
    try {
      window.ipc.postMessage(JSON.stringify({id, command, args}));
    } catch (error) {
      calls.delete(id);
      clearTimeout(timeout);
      reject(error);
    }
  });
  let writing = Promise.resolve();
  let preferences;
  const rendererPreferences = () => preferences ??= new Map(Object.entries(JSON.parse(
    document.getElementById('librium-preferences')?.textContent ?? '{}'
  )));
  Object.defineProperty(window, 'libriumStorage', {
    value: Object.freeze({
      getItem: key => rendererPreferences().get(key) ?? null,
      setItem(key, value) {
        const text = String(value);
        const values = rendererPreferences();
        if (values.get(key) === text) return;
        values.set(key, text);
        writing = writing.catch(() => {}).then(() => invoke('saveRendererSetting', key, text));
        writing.catch(error => console.error(error));
      },
      flush: () => writing,
    }),
  });
  const bridge = {
    platform,
    language: language || '',
    async reload() {
      await window.libriumStorage.flush();
      location.reload();
    },
    request: (path, method = 'GET', body = null) => invoke('request', path, method, body),
    saveSettings: value => invoke('saveSettings', value),
    loadFilterSessions: () => invoke('loadFilterSessions'),
    saveFilterSessions: value => invoke('saveFilterSessions', value),
    saveCertificate: () => invoke('saveCertificate'),
    installCertificate: () => invoke('installCertificate', document.documentElement.lang),
    exportRules: () => invoke('exportRules'),
    exportHar: (query, options) => invoke('exportHar', query, options),
    async importHar(file) {
      if (!file) return invoke('importHar', null);
      const id = await invoke('harBegin', file.size);
      try {
        const chunkSize = 1024 * 1024;
        for (let offset = 0; offset < file.size; offset += chunkSize) {
          const bytes = new Uint8Array(await file.slice(offset, offset + chunkSize).arrayBuffer());
          let text = '';
          for (let index = 0; index < bytes.length; index += 32768) {
            text += String.fromCharCode(...bytes.subarray(index, index + 32768));
          }
          await invoke('harAppend', id, btoa(text));
        }
        return await invoke('harFinish', id);
      } catch (error) {
        await invoke('harAbort', id).catch(() => {});
        throw error;
      }
    },
    async importRules(file) {
      if (file?.size > 16 * 1024 * 1024) throw Error('The rule file is too large');
      return invoke('importRules', file ? await file.text() : null);
    },
    decodeBody: (id, side) => invoke('decodeBody', id, side),
    saveMedia: (id, side) => invoke('saveMedia', id, side),
    copy: text => invoke('copy', text),
    openUrl: url => invoke('openUrl', url),
    ...(!smoke ? {
      checkUpdate: () => invoke('checkUpdate'),
      openUpdate: version => invoke('openUpdate', version),
    } : {}),
    openBrowser: () => invoke('openBrowser'),
    replay: (id, edit = null) => invoke('replay', id, edit),
    mobileStatus: () => invoke('mobileStatus'),
    mobileEnable: address => invoke('mobileEnable', address, document.documentElement.lang),
    mobileDisable: () => invoke('mobileDisable'),
    deviceName: address => invoke('deviceName', address),
    geoIp: host => invoke('geoIp', host),
    heldCount: count => invoke('heldCount', count),
    ...(platform === 'darwin' ? {
      systemProxyStatus: () => invoke('systemProxyStatus'),
      setSystemProxy: enabled => invoke('setSystemProxy', enabled, document.documentElement.lang),
      setProxyRoutes: routes => invoke('setProxyRoutes', routes),
      openNetworkSettings: () => invoke('openNetworkSettings'),
      onSystemProxyIssue: listener => window.addEventListener('librium-system-proxy', event => listener(event.detail)),
    } : {}),
    reportError: message => invoke('reportError', message),
    receive(id, value, error) {
      const call = calls.get(id);
      if (!call) return;
      calls.delete(id);
      clearTimeout(call.timeout);
      if (error === null) call.resolve(value);
      else call.reject(Error(window.LibriumI18n?.t(error) || error));
    },
  };
  Object.defineProperty(window, 'librium', {value: Object.freeze(bridge)});
  if (smoke) {
    window.addEventListener('load', async () => {
      try {
        const savedLanguage = window.libriumStorage.getItem('librium-lang');
        if (document.documentElement.lang !== (savedLanguage ?? 'en')) {
          throw Error('The desktop did not apply its saved language after reload');
        }
        if (savedLanguage !== 'en') {
          document.getElementById('lang').click();
          return;
        }
        const info = await bridge.request('info');
        if (!info.version || typeof clientCurrent !== 'function' || !clientCurrent()?.id) {
          throw Error('Desktop interface or core failed to load');
        }
        for (let attempt = 0; attempt < 40 && !document.querySelector('#dot.live'); attempt++) {
          await new Promise(resolve => setTimeout(resolve, 100));
        }
        if (!document.querySelector('#dot.live')) {
          throw Error(document.querySelector('#error')?.textContent || 'Desktop history failed to connect');
        }
        const replay = await bridge.replay(0, {url: smoke, method: 'POST', body: 'hello from Librium'});
        if (replay.status !== 201) throw Error(`Native replay returned HTTP ${replay.status}`);
        const history = await bridge.request('traffic');
        const row = history.find(row => row.url === smoke);
        if (!row) throw Error('Replayed request was not captured');
        const decoded = await bridge.decodeBody(row.id, 'response');
        if (!decoded.decoded || atob(decoded.base64) !== 'hello from Librium') {
          throw Error('Captured body could not be decoded');
        }
        const har = new File([JSON.stringify({log: {entries: [{
          request: {method: 'GET', url: smoke + '?har=1'},
          response: {status: 200, content: {text: 'HAR fixture'}},
        }]}})], 'native-smoke.har');
        if (await bridge.importHar(har) !== 1) throw Error('Native HAR import failed');
        if ((await bridge.geoIp('127.0.0.1')).private !== true) throw Error('Local IP handling failed');
        if ((await bridge.mobileStatus()).enabled) throw Error('Phone capture was enabled by default');
        const sessions = {version: 1, activeId: 'native', sessions: [{
          id: 'native', name: 'Native', query: '', method: '', status: '',
          type: '', client_ip: '', rules: [],
        }]};
        await bridge.saveFilterSessions(sessions);
        if ((await bridge.loadFilterSessions()).activeId !== 'native') throw Error('Filter session persistence failed');
        window.libriumStorage.setItem('librium-recent-searches', '["native smoke"]');
        await window.libriumStorage.flush();
        invoke('smoke', null);
      } catch (error) {
        invoke('smoke', String(error));
      }
    }, {once: true});
  }
}
