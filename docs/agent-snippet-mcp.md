The `symslice` MCP tools index this checkout.
- `search` finds declarations; `read` returns `path::Name` bodies or `path:120-180` ranges.
- `references` and `impact` include bound uses and unbound text mentions. Pass `include_weak: true` for the full text list if capped. No separate `rg` pass is needed.
- Shell: `symslice grep` is rg with enclosing symbols; `symslice show` replaces `sed -n`.
Use them to locate code; with Claude Code, Read the lines you will edit (Edit requires a Read).
