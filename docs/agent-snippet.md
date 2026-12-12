`symslice` works in any shell line or pipe.
- `symslice grep` is rg (same flags and output) plus a `## path  Class > method (L120-180)` line per match group.
- `symslice show path:120-180 path:Name Name` replaces `sed -n` and `cat` for code, several targets per call.
- `symslice refs path::Name` prints `path:line: enclosing: text`.
Use them to locate code. With Claude Code, Read the lines you will edit; Edit requires a Read.
