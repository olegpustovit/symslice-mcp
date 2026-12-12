`symslice` runs in any shell line or pipe.
- `symslice grep`: rg flags and output, plus `## path > Class.method L120-180` before matches inside a symbol.
- `symslice show path:120-180 path:Name Name`: numbered lines, like `sed -n` or `cat`.
- `symslice refs path::Name` lists bound uses and unbound text mentions. Use `--all` if the text list is capped. No separate `rg` pass is needed.
Use them to locate code; with Claude Code, Read the lines you will edit (Edit requires a Read).
