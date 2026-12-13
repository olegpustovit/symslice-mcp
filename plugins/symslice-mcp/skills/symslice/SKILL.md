---
name: symslice
description: Locate changes across a repository with enclosing symbols, bound references, implementations, call edges and batch source reads.
---

# Locate change sites

Use repository-relative paths and keep the qualified symbol from each match. Plain `rg -l`, `rg --files`, and `rg -nF` are fine for listing paths or finding one exact string in a known file. Use Symslice when a match needs its enclosing symbol or a name crosses files or types.

For a multi-file change, start with Symslice and one distinctive identifier or source pattern. Follow bound uses and implementations from the declaration, then read the bodies that resolve uncertainty. Include callers when the change reaches them.

## Shell

```sh
symslice grep -n -m 3 'openCache|resetCounter' pkg/cache pkg/runtime
symslice search openCache --scope 'pkg/**' --limit 8
symslice refs 'pkg/cache/cache.go::Cache.openCache' --scope 'pkg/**'
symslice outline pkg/cache/cache.go
symslice show pkg/cache/cache.go:Cache.openCache pkg/runtime/runtime.go:Worker.restore pkg/cache/cache.go:35-50
```

- `grep` prints enclosing names and line ranges above the hits. `-m` caps matches per file. Use those names with `show` to read several bodies in one shell call.
- `refs` lists bound uses with their enclosing symbols and includes supported implementations under `overrides`. Use `--all` only when you need the unresolved text mentions.
- Use `outline` to find declarations in a known file when the earlier hit gives no useful symbol. In the CLI arm, run `symslice` from the checkout.
- For a Go interface method with no override result, find receivers with `symslice grep -n 'func [(][^)]*[)] OpenCache[(]' pkg staging`. Verify parameter and result types, embedded methods, and any `var _ Interface = (*Type)(nil)` assertions before naming an implementation.

## Code mode

Put the JavaScript in the `code` argument of `code.run`. Helpers run synchronously. End with `return`. All helpers live on `symslice`.

```js
const s = symslice;
const hits = s.grep("openCache|resetCounter", {path: "pkg/cache", max: 3});
return hits.filter(h => h.symbol).map(h => [h.path, h.line, h.symbol.name]);
```

For a cross-file change, combine reference and implementation lookup with the reads it implies. Use `s.search("openCache", {scope: "pkg/**", limit: 6})` to find a declaration ref if it is unknown. Use `s.outline(path).data.symbols` to inspect one file.

```js
const s = symslice, ref = "pkg/cache/cache.go::Cache.openCache";
const refs = s.refs(ref, {scope: "pkg/**", limit: 35});
const callers = s.callers(ref, {scope: "pkg/**", limit: 24});
const impls = Object.entries(callers.overrides).flatMap(([file, rows]) =>
  rows.map(([line, , , name]) => [file, line, name]));
const chain = callers.filter(c => !c.ambiguous).slice(0, 3).map(c =>
  [c.ref, s.callers(c.ref, {limit: 5}).map(p => p.ref)]);
const wanted = [...new Set([ref, ...chain.map(([r]) => r)])];
return {
  refs: refs.map(r => [r.path, r.line, r.name, r.ambiguous]),
  impls, chain, truncated: Boolean(refs.data?.truncated || callers.truncated),
  code: s.text(s.read(wanted, {max_tokens: 1800})),
};
```

`callers` follows incoming edges and `callees(ref).items` follows outgoing edges. Keep ambiguous and name-only rows as leads to verify. If a scope hides implementations, broaden it once. If a result is capped, narrow the scope or follow its cursor before claiming coverage.

Return a short list of sites and the minimum source needed to decide. Use `symslice.text(rows)` for numbered source and select fields from graph rows. Avoid exporting the whole tool response or reading a body a second time without a specific question.
