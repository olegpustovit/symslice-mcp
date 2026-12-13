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
  const isPlain = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
  const argError = (name, shape) => {
    throw new SymsliceError({
      code: 'INVALID_ARGUMENT',
      message: `symslice.${name} expects ${shape}.`,
      fix: 'Pass an options object or (mainArg, options).',
    });
  };
  const merge = (name, shape, mainKey, mainOf, a, b) => {
    if (a === undefined) return argError(name, shape);
    if (isPlain(a)) {
      if (b !== undefined) argError(name, shape);
      return a;
    }
    if (typeof a === 'string') {
      if (b !== undefined && !isPlain(b)) argError(name, shape);
      return {...(b ?? {}), [mainKey]: mainOf(a)};
    }
    argError(name, shape);
  };
  const toolArgs = {
    search: (a, b) => merge('search', '{query: string, ...}', 'query', (s) => s, a, b),
    outline: (a, b) => {
      if (a === undefined) return {};
      if (isPlain(a)) {
        if (b !== undefined) argError('outline', '{path?: string, ...} or (path, options)');
        return a;
      }
      if (typeof a === 'string') {
        if (b !== undefined && !isPlain(b)) argError('outline', '{path?: string, ...} or (path, options)');
        return {...(b ?? {}), path: a};
      }
      argError('outline', '{path?: string, ...} or (path, options)');
    },
    read: (a, b) => Array.isArray(a) && (b === undefined || isPlain(b))
      ? {...b, refs: a}
      : merge('read', '{refs: string[], ...} or (ref, options)', 'refs', (s) => [s], a, b),
    references: (a, b) => merge('references', '{ref?: string, path?: string, ...}', 'ref', (s) => s, a, b),
    impact: (a, b) => merge('impact', '{ref: string, ...}', 'ref', (s) => s, a, b),
    health: (a, b) => merge('health', '{analysis: string, ...}', 'analysis', (s) => s, a, b),
  };
  const names = new Set(__TOOLS__);
  const call = (name, a, b) => {
    const tool = names.has(name) ? name : undefined;
    const normalize = tool && toolArgs[tool];
    const args = normalize ? normalize(a, b) : (b === undefined ? a : argError(name ?? 'call', 'an options object'));
    return invoke(tool, args);
  };
  const api = {
    call,
    grep: (pattern, options) => invoke('grep', merge('grep', '(pattern, options?)', 'pattern', s => s, pattern, options)),
    show: (targets, options) => invoke('show', isPlain(targets) ? targets : {...options, targets}),
    files: (glob, options) => invoke('files', isPlain(glob) ? glob : {...options, glob}),
  };
  for (const name of names) {
    const normalize = toolArgs[name];
    api[name] = (a, b) => invoke(name, normalize ? normalize(a, b) : (isPlain(a) && b === undefined ? a : argError(name, 'an options object')));
  }
  const list = (reply, rows, extra = {}) => {
    for (const [key, value] of Object.entries({...reply, ...extra, items: rows})) {
      Object.defineProperty(rows, key, {value});
    }
    return rows;
  };
  const {search, read, references} = api;
  api.search = (a, b) => {
    const reply = search(a, b);
    const {files, rows, items} = reply.data ?? {};
    return list(reply, rows?.map(([file, line, kind, name, signature, ref, body]) =>
      ({path: files[file], line, kind, name, signature, ref: ref ?? files[file] + ':' + line, body}))
      ?? items?.map(({ref, line, snippet, body}) => ({path: ref?.path, line, kind: ref?.id?.split('#').at(-1) ?? 'line',
        name: ref?.title, signature: snippet, ref: ref?.id ?? ref?.path + ':' + line, body})) ?? []);
  };
  api.read = (a, b) => {
    const reply = read(a, b);
    return list(reply, (reply.data?.items ?? []).map(item => ({
      ...item, ref: item.id ?? (item.lines ? item.path + ':' + item.lines.join('-') : undefined),
      path: item.path ?? item.id?.replace(/^section:/, '').split('::')[0], line: item.lines?.[0],
      name: item.id?.split('::').at(-1).split('#')[0], kind: item.id?.split('#')[1] ?? 'line',
      signature: item.signature ?? item.text?.split('\n', 1)[0], body: item.text,
    })));
  };
  const refRows = (files, ambiguous) => Object.entries(files ?? {}).flatMap(([path, rows]) =>
    rows.map(([line, column, kind, name, evidence]) => ({path, line, column, kind, name, ambiguous, evidence})));
  api.refs = (a, b) => {
    const reply = references(a, b);
    const data = reply.data;
    return list(reply, [...refRows(data?.files, false), ...refRows(data?.ambiguous, true),
      ...refRows(data?.weak, true)]);
  };
  api.checkSites = ({roots = [], candidates, terms = [], wiring, scope, limit = 8}) => {
    const normalize = ref => ref.replace(/^\.\//, '').replace(/#[^#]+$/, '');
    const wanted = new Set(candidates.map(normalize));
    const evidence = new Map();
    const candidatesAtLine = new Map();
    const capped = [];
    const unresolved = [];
    const add = (path, line, name, label, why, rank) => {
      const location = path + ':' + line;
      const site = normalize(name ? path + '::' + name : location);
      if ((evidence.get(site)?.rank ?? 0) < rank) evidence.set(site, {row: [site, label, why], rank});
      if (wanted.has(location)) candidatesAtLine.set(location, site);
    };
    for (const root of new Set(roots)) {
      let refs;
      try {
        refs = api.callers(root, {scope, limit: 64});
      } catch (error) {
        if (!(error instanceof SymsliceError) || error.code !== 'NOT_FOUND') throw error;
        unresolved.push(root);
        continue;
      }
      if (refs.truncated) capped.push(root);
      const {files, ambiguous, overrides} = refs.data ?? {};
      for (const r of [...refRows(files, false), ...refRows(ambiguous, true)]) {
        if (r.kind === 'def') continue;
        const receiver = /^(receiver: |self in |via super)/.test(r.evidence ?? '');
        const label = r.ambiguous ? (receiver ? 'receiver match' : r.evidence === 'name only' ? 'name-only' : 'ambiguous')
          : r.kind === 'call' ? 'call'
          : r.kind === 'use' ? 'bound use' : r.kind;
        add(r.path, r.line, r.name, label, root, r.ambiguous ? (receiver ? 3 : 1)
          : r.kind === 'call' ? (receiver ? 6 : 5) : receiver ? 4 : 2);
      }
      for (const r of refRows(overrides, false)) {
        add(r.path, r.line, r.name, 'implements', root, 7);
      }
      const site = normalize(root);
      evidence.set(site, {row: [site, 'declaration', root], rank: 8});
    }
    const scan = (pattern, paths, label, reason, word) => {
      const max = 48;
      const counts = new Map();
      for (const r of api.grep(pattern, {paths, max, w: word})) {
        counts.set(r.path, (counts.get(r.path) ?? 0) + 1);
        const why = reason(r);
        if (why) add(r.path, r.line, r.symbol?.name, label, why, 3);
      }
      for (const [path, count] of counts) if (count >= max) capped.push(path);
    };
    const paths = [...new Set([...wanted].map(ref => ref.split('::')[0].replace(/:\d+$/, '')))];
    const literals = [...new Set(terms)].filter(Boolean).map(term => term.replace(/[\\^$.*+?()[\]{}|]/g, '\\$&'));
    if (paths.length && literals.length) {
      const pattern = literals.join('|');
      const matched = new RegExp('\\b(?:' + pattern + ')\\b');
      const owner = ref => ref.slice(0, Math.max(ref.lastIndexOf('.'), ref.lastIndexOf('::')));
      const receivers = new Set([...wanted, ...roots.map(normalize)].map(owner).filter(ref => ref.includes('::')));
      scan(pattern, paths, 'same-file', ({path, line, text, symbol}) => {
        const term = matched.exec(text)?.[0];
        if (!term || !symbol || /^\s*(?:\/\/|# |\/\*)/.test(text)) return;
        if (/[.:]/.test(term) || receivers.has(owner(path + '::' + symbol.name)) ||
            (line === symbol.lines[0] && /^[A-Z][\w]*$/.test(term))) return term;
      }, true);
    }
    if (wiring?.pattern && wiring.paths?.length) {
      scan(wiring.pattern, wiring.paths, 'wiring lead', () => wiring.pattern, false);
    }
    const covered = new Set([...wanted, ...candidatesAtLine.values(), ...roots.map(normalize)]);
    const ranked = [...evidence].filter(([site, entry]) => !covered.has(site) && entry.rank >= 2)
      .sort((a, b) => b[1].rank - a[1].rank);
    const suggestions = ranked.slice(0, Math.max(0, Math.min(8, limit))).map(([, e]) => e.row);
    const isLead = row => ['same-file', 'wiring lead', 'receiver match'].includes(row[1]);
    return {
      candidates: [...wanted].map(site => {
        const row = evidence.get(candidatesAtLine.get(site) ?? site)?.row;
        return row ? [site, row[1], row[2]] : [site, 'unverified'];
      }),
      missing: suggestions.filter(row => !isLead(row)),
      leads: suggestions.filter(isLead),
      omitted: ranked.length - suggestions.length,
      capped: [...new Set(capped)],
      unresolved,
    };
  };
  const formatRow = (row, compact, seen = new Map()) => {
    if (!isPlain(row)) return typeof row === 'string' ? row : stringify(row) ?? '';
    const path = row.path ?? row.file;
    const line = row.line ?? row.lines?.[0];
    if (typeof row.body === 'string' && path && line != null) {
      const lines = row.body.split('\n');
      const count = row.lines ? row.lines[1] - line + 1 : 0;
      if (lines.length === count + 1 && lines.at(-1) === '') lines.pop();
      const numbered = row.lines && !row.truncated;
      const unique = (s, i) => {
        if (!numbered) return s;
        const key = path + ':' + (line + i);
        if (lines.length === count) {
          if (seen.get(key) === s) return null;
          seen.set(key, s);
        }
        return String(line + i).padStart(6) + '\t' + s;
      };
      const omit = compact && !row.truncated && lines.length > 32;
      const body = (omit ? [...lines.slice(0, 20).map(unique),
        '… lines ' + (line + 20) + '-' + (line + lines.length - 9) + ' omitted …',
        ...lines.slice(-8).map((s, i) => unique(s, lines.length - 8 + i))]
        : (row.body ? lines.map(unique) : [])).filter(s => s !== null);
      if (row.body && !body.length && !row.imports && !row.more && !row.hint) return '';
      return [row.header ?? '## ' + path + ':' + (row.lines?.join('-') ?? line), ...body, ...(row.imports ? [row.imports] : []),
        ...(row.more ? ['## more: symslice show ' + row.more] : row.hint ? [row.hint] : [])].join('\n');
    }
    if (path && line != null) {
      const sep = row.matched === false ? '-' : ':';
      const loc = path + sep + line;
      const evidence = row.evidence ? ' [' + row.evidence + ']' : '';
      if (typeof row.text === 'string') return loc + sep + row.text;
      if (!compact && (row.ref || row.kind)) {
        const name = (row.name ?? row.ref?.split('::')[1])?.split('#')[0];
        return loc + ': ' + (name ?? (row.kind === 'def' ? '(definition)' : '(top level)')) +
          (row.signature ? ': ' + row.signature : '') + evidence;
      }
      return [loc, row.signature ?? row.name ?? ''].join(' ').trimEnd() + evidence;
    }
    return row.message ?? stringify(row);
  };
  api.compact = rows => {
    const seen = new Map();
    const symbols = new Set();
    return rows.map(row => {
      if (row?.matched === false) return '';
      if (!row?.symbol) return formatRow(row, true, seen);
      const {name, lines} = row.symbol;
      const key = row.path + ':' + lines.join('-') + ':' + name;
      if (symbols.has(key)) return '';
      symbols.add(key);
      return row.path + ':' + row.line + ' ' + name + ' L' + lines.join('-');
    }).filter(Boolean).join('\n');
  };
  api.text = value => {
    if (Array.isArray(value)) {
      let previous;
      const seen = new Map();
      return value.map(row => {
        const key = row?.symbol && row.path + ':' + row.symbol.lines.join('-');
        const header = key && key !== previous && row.line !== row.symbol.lines[0]
          ? '## ' + row.path + ' > ' + row.symbol.name + ' L' + row.symbol.lines.join('-') + '\n' : '';
        previous = key;
        return header + formatRow(row, false, seen);
      }).filter(Boolean).join('\n');
    }
    if (Array.isArray(value?.items)) return api.text(value.items);
    const data = value?.data;
    if (data?.symbols) return api.text(data.symbols.map(([line, , name, signature]) =>
      ({path: data.path, line, name, signature})));
    if (Array.isArray(data?.items)) return api.text(data.items);
    if (isPlain(data?.files) && typeof data.identifier === 'string') {
      const section = (label, rows) => rows.length ? [label, api.text(rows)] : [];
      return [api.text(refRows(data.files, false)),
        ...section('## possible references', refRows(data.ambiguous, true)),
        ...section('## name-only matches', refRows(data.weak, true)),
        ...(data.follow_up ? ['## ' + data.name_only_count + ' name-only matches. ' +
          data.follow_up.tool + '(' + stringify(data.follow_up.args) + ')'] : []),
      ].filter(Boolean).join('\n');
    }
    for (const kind of ['imports', 'importers']) {
      if (data?.[kind]) return api.text(Object.entries(data[kind]).flatMap(([dir, names]) =>
        names.map(name => dir ? dir + '/' + name : name)));
    }
    return formatRow(data ?? value, false);
  };
  const graph = (reply, items) => ({
    items,
    truncated: reply.data?.truncated === true || (reply.warnings ?? []).includes('TRUNCATED'),
    warnings: reply.warnings ?? [],
    confidence: reply._meta?.confidence,
  });
  const callSites = (files, ambiguous) => Object.entries(files ?? {}).flatMap(([file, rows]) =>
      rows.filter(row => row[2] === 'call' && row[3]).map(([line, column, , enclosing, evidence]) =>
        ({file, line, column, ref: file + '::' + enclosing, ambiguous, evidence})));
  api.callers = (ref, options = {}) => {
    const args = typeof ref === 'string'
      ? {...options, ref}
      : isPlain(ref) && (options === undefined || isPlain(options))
        ? {...(options ?? {}), ...ref}
        : argError('callers', '(ref: string, options?) or {ref: string, ...}');
    const reply = invoke('callers', args);
    const rows = [...callSites(reply.data?.files, false), ...callSites(reply.data?.ambiguous, true)];
    return list(reply, rows, {...graph(reply, rows), overrides: reply.data?.overrides ?? {}});
  };
  for (const kind of ['imports', 'importers']) {
    api[kind] = (path, options) => {
      const a = typeof path === 'string'
        ? {...(isPlain(options) ? options : {}), kind, path}
        : isPlain(path) && options === undefined
          ? {kind, ...path}
          : null;
      if (!a) argError(kind, '(path: string, options?) or {kind, path, ...}');
      const reply = api.references(a);
      const paths = Object.entries(reply.data?.[kind] ?? {}).flatMap(([dir, names]) =>
        names.map(name => dir ? dir + '/' + name : name));
      return graph(reply, paths);
    };
  }
  api.symbols = (path, options) => {
    const a = typeof path === 'string'
      ? {...(isPlain(options) ? options : {}), path}
      : isPlain(path) && options === undefined
        ? path
        : null;
    if (!a) argError('symbols', '(path: string, options?) or {path: string, ...}');
    const reply = api.outline(a);
    return graph(reply, (reply.data?.symbols ?? []).map(([line, end, name, signature]) =>
      ({path: reply.data.path, ref: reply.data.path + '::' + name, line, end, name, signature})));
  };
  api.callees = (ref, options) => {
    const args = typeof ref === 'string'
      ? {...(isPlain(options) ? options : {}), ref}
      : isPlain(ref) && options === undefined
        ? ref
        : null;
    if (!args) argError('callees', '(ref: string, options?) or {ref: string, ...}');
    return invoke('callees', args);
  };
  Object.defineProperty(globalThis, 'symslice', {value: Object.freeze(api)});
})();
