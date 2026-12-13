# Symslice code mode

Use synchronous helpers on `symslice` and explicitly `return` from `code.run`. Batch lookups and their dependent reads in one script. Return the sites, then answer. Follow up only for a specific missing site or relationship.

Before answering, run `symslice.checkSites({roots:['pkg/a.go::Type.ChangedMethod'],candidates:['pkg/b.go::Caller'],terms:['receiver.oldField','OldType'],scope:'pkg/**'})` in your final lookup script.
Use roots whose signature or dispatch changes. Give receiver-qualified fields or type names as terms. Inspect the eight ranked suggestions, and verify same-file and wiring leads before reporting them. Optional `wiring:{pattern,paths}` searches an explicit registration pattern.


For literal change sites, use `return symslice.compact(symslice.grep('Name',{F:true,path:'src',max:2}));` with the real name and directory. `F:true` is for one literal. Omit it for regex such as `NameA|NameB`. `max` is per file.

For related sites, adapt the names and scope. Read bodies in the same call only if the locations leave a question.

```js
const s = symslice, scope = 'pkg/**';
const defs = ['Cache.open', 'Cache.restore'].map(q => s.search(q, {scope, limit: 6}));
const refs = [...new Set(defs.map(rows => rows.find(d => d.ref?.includes('::'))?.ref).filter(Boolean))];
const uses = refs.flatMap(ref => s.refs(ref, {scope, limit: 25}));
const sure = uses.filter(u => !u.ambiguous);
return {sites: s.compact([...defs.flat(), ...sure]), ambiguous: uses.length - sure.length,
        code: refs.length ? s.compact(s.read(refs, {max_tokens: 900})) : ''};
```

Use `s.symbols(path).items` for one file's declarations and `s.callers(ref,{scope}).overrides` for implementations. Pass references or ranges as one array to `s.read`. `compact` formats rows. Keep qualified names and verify ambiguous matches only where they could affect coverage.
