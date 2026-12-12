declare namespace symslice {
  type ToolReply = {ok: true; data?: unknown};
  type GraphResult = {items: unknown[]; truncated: boolean; warnings: string[]; confidence?: string};
  function search(args: object): object[]; // Rank declarations
  function search(query: string, options?: object): object[];
  function outline(args?: object): ToolReply; // List file declarations and lines.
  function outline(path?: string, options?: object): ToolReply;
  function read(args: object): object[]; // Batch symbol bodies or path:N-M ranges.
  function read(ref: string | string[], options?: object): object[];
  function references(args?: object): ToolReply; // Find bound uses and their callers.
  function references(ref: string, options?: object): ToolReply;
  function impact(args: object): ToolReply; // Check affected files or rename collisions.
  function impact(ref: string, options?: object): ToolReply;
  function health(args: object): ToolReply; // Find hotspots, dead code and test gaps.
  function health(analysis: string, options?: object): ToolReply;
  function callers(ref: string, options?: {limit?: number; scope?: string}): GraphResult; // Call sites with enclosing symbol refs and an ambiguity flag.
  function callees(ref: string): GraphResult & {unresolved: number}; // Resolved outgoing call sites for an indexed path::Name ref.
  function importers(path: string): GraphResult; // Paths with resolved imports from this file.
  function imports(path: string): GraphResult; // Resolved outgoing import paths.
  function symbols(path: string): GraphResult; // File outline rows with symbol refs and signatures.
  function grep(pattern: string, opts?: object): object[];
  function show(targets: string | string[]): object[];
  function files(glob?: string | string[]): string[];
  function refs(ref: string | object, options?: object): object[];
  function compact(rows: object[]): string;
  function call(name: string, args?: object): ToolReply; // Dispatch by name
}
