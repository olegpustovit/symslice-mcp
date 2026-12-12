The `symslice` MCP tools index this checkout.
- `search` finds declarations; `read` returns `path::Name` bodies or `path:120-180` ranges, several per call.
- `references` lists uses with enclosing symbols; `impact` shows what a change touches.
- In a shell, `symslice grep` is rg with enclosing-symbol headers; `symslice show` replaces `sed -n` and `cat`.
Use these to locate code. With Claude Code, Read the lines you will edit; Edit requires a Read.
