---
name: symslice
description: Locate changes across a repository with enclosing symbols, bound references, implementations, call edges and batch source reads.
---

# Locate change sites

Use repository-relative paths and keep the qualified symbol from each match. Plain `rg -l`, `rg --files`, and `rg -nF` work for path lists and exact strings. Use Symslice when you need enclosing symbols, bound uses, implementations, or source from several locations.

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
const hits = s.grep("openCache", {F: true, path: "pkg/cache", max: 2});
return s.compact(hits);
```

Start with signatures. Use `s.search("openCache", {scope: "pkg/**", limit: 6})` for a declaration ref, or `s.outline(path).data.symbols` for one known file. In grep, `max` is per file. Use `F: true` for literal text and `[(]` for a literal parenthesis in a regex. `compact` reports one hit per enclosing symbol.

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
  refs: refs.filter(r => !r.ambiguous).map(r => [r.path, r.line, r.name]),
  impls, chain, truncated: Boolean(refs.data?.truncated || callers.truncated),
  code: s.compact(s.read(wanted, {max_tokens: 1200})),
};
```

`callers` follows incoming edges and `callees(ref).items` follows outgoing edges. Keep ambiguous and name-only rows as leads to verify. If a scope hides implementations, broaden it once. If a result is capped, narrow the scope or follow its cursor before claiming coverage.

Return the signatures or locations first. Read only bodies that resolve uncertainty. Format one combined batch with `s.compact([...rows])` for short excerpts or `s.text([...rows])` for the numbered source. Both omit overlap within that batch. On a type with only unbound mentions, narrow to the relevant packages and verify declarations and uses. Move to a new range or symbol on follow-up reads.

Before answering, run the site check in one script. Use `return symslice.checkSites({roots:['path::ChangedAPI'], candidates:['path::ProposedSite'], terms:['OldField'], wiring:{pattern:'registerName',paths:['config']}})`.
Pass affected declarations as roots and old identifiers, fields or types as terms. Inspect missing calls, implementations and bound uses. Verify same-file and wiring leads before adding them. Remove name-only or unverified sites unless source confirms them.
CLI equivalent: run `symslice refs PATH::NAME` for changed declarations and `symslice grep -n -w 'OldField|OldType' PATH...` over candidate files. Check caller signatures and wiring before reporting them.
