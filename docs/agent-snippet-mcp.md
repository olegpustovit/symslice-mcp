The `symslice` MCP tools index this checkout.
- `search` finds declarations; `read` returns `path::Name` bodies or `path:120-180` ranges.
- `references` lists uses; `impact` shows what a change touches.
- Shell: `symslice grep` is rg with enclosing symbols; `symslice show` replaces `sed -n`.
Use them to locate code; with Claude Code, Read the lines you will edit (Edit requires a Read).
