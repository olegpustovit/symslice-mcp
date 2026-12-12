(() => {
  const host = globalThis.__host;
  delete globalThis.__host;
  const stringify = JSON.stringify;
  class SymsliceError extends Error {
    constructor({code, message, fix}) {
      super(message);
      this.name = 'SymsliceError';
      this.code = code;
      this.fix = fix;
    }
  }
  const invoke = (name, args = {}) => {
    try {
      return host(name, stringify(args));
    } catch (e) {
      throw e && typeof e === 'object' && typeof e.code === 'string'
        ? new SymsliceError(e) : e;
    }
  };
  const names = new Set(__TOOLS__);
  const call = (name, args) => invoke(names.has(name) ? name : undefined, args);
  const api = {call};
  for (const name of names) api[name] = (args) => invoke(name, args);
  api.refs = api.references;
  const graph = (reply, items) => ({
    items,
    truncated: reply.data?.truncated === true || (reply.warnings ?? []).includes('TRUNCATED'),
    warnings: reply.warnings ?? [],
    confidence: reply._meta?.confidence,
  });
  const callSites = (files, ambiguous) => Object.entries(files ?? {}).flatMap(([file, rows]) =>
      rows.filter(row => row[2] === 'call' && row[3]).map(([line, column, , enclosing]) =>
        ({file, line, column, ref: file + '::' + enclosing, ambiguous})));
  api.callers = (ref, {limit, scope} = {}) => {
    const reply = invoke('callers', {ref, limit, scope});
    return graph(reply, [
      ...callSites(reply.data?.files, false),
      ...callSites(reply.data?.ambiguous, true),
    ]);
  };
  for (const kind of ['imports', 'importers']) {
    api[kind] = (path) => {
      const reply = api.references({kind, path});
      const paths = Object.entries(reply.data?.[kind] ?? {}).flatMap(([dir, names]) =>
        names.map(name => dir ? dir + '/' + name : name));
      return graph(reply, paths);
    };
  }
  api.symbols = (path) => {
    const reply = api.outline({path});
    return graph(reply, (reply.data?.symbols ?? []).map(([start, end, name, signature]) =>
      ({ref: reply.data.path + '::' + name, start, end, signature})));
  };
  api.callees = (ref) => invoke('callees', {ref});
  Object.defineProperty(globalThis, 'symslice', {value: Object.freeze(api)});
})();
