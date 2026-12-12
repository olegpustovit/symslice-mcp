declare namespace symslice {
  type ToolReply = {ok: true; data?: unknown};
  type GraphResult = {items: unknown[]; truncated: boolean; warnings: string[]; confidence?: string};
  function search(args: object): ToolReply; // Find code by name, behaviour or a pasted stack trace, ranked, instead of rg
  function search(query: string, options?: object): ToolReply;
  function outline(args?: object): ToolReply; // A file's functions and classes with lines and signatures: a 3,000-line file in ~300 tokens
  function outline(path?: string, options?: object): ToolReply;
  function read(args: object): ToolReply; // Print functions or classes by name, batched; replaces sed -n and grep -A
  function read(ref: string, options?: object): ToolReply;
  function references(args?: object): ToolReply; // Every use of a symbol, by file and calling function, from parsed code
  function references(ref: string, options?: object): ToolReply;
  function impact(args: object): ToolReply; // Files that use a symbol, to check before changing it
  function impact(ref: string, options?: object): ToolReply;
  function health(args: object): ToolReply; // Hotspots, dead code, untested complex functions
  function health(analysis: string, options?: object): ToolReply;
  function callers(ref: string, options?: {limit?: number; scope?: string}): GraphResult; // Call sites with enclosing symbol refs and an ambiguity flag.
  function callees(ref: string): GraphResult & {unresolved: number}; // Resolved outgoing call sites for an indexed path::Name ref.
  function importers(path: string): GraphResult; // Paths with resolved imports from this file.
  function imports(path: string): GraphResult; // Resolved outgoing import paths.
  function symbols(path: string): GraphResult; // File outline rows with symbol refs and signatures.
  const refs: typeof references;
  function call(name: string, args?: object): ToolReply; // Dispatch by name
}
