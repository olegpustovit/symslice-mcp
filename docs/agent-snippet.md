`symslice` runs in any shell line or pipe.
- `symslice grep`: rg flags and output, plus `## path > Class.method L120-180` before matches inside a symbol.
- `symslice show path:120-180 path:Name Name`: numbered lines, like `sed -n` or `cat`.
- `symslice refs path::Name`: `path:line: enclosing: text`.
Use them to locate code; with Claude Code, Read the lines you will edit (Edit requires a Read).
