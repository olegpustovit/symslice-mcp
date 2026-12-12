declare namespace symslice {
  type ToolReply<T> = {ok: true; data?: T; status?: string; warnings?: string[]; _meta?: {confidence?: string}};
  // Find code by name, behaviour or a pasted stack trace, ranked, instead of rg. E.g. {"query":"where retries back off","mode":"nl"}.
  interface searchArgs {
    mode?: "keyword" | "regex" | "nl";
    query: string;
    scope?: string;
    limit?: number;
    max_tokens?: number;
    per_file_limit?: number;
    cursor?: string;
    fuzzy?: boolean;
    compact?: boolean;
    diagnostics?: boolean;
    with_neighbors?: boolean;
  }
  function search(query: string, options?: Omit<searchArgs, "query">): ToolReply<{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean}>;
  function search(args: searchArgs): ToolReply<{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean}>;
  // A file's functions and classes with lines and signatures: a 3,000-line file in ~300 tokens. E.g. {"path":"m.py"}; no path: repo summary.
  interface outlineArgs {
    path?: string;
    paths?: string[];
    view?: string;
    max_tokens?: number;
  }
  function outline(path?: string, options?: Omit<outlineArgs, "path">): ToolReply<{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}>;
  function outline(args?: outlineArgs): ToolReply<{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}>;
  // Print functions or classes by name, batched; replaces sed -n and grep -A. E.g. {"refs":["m.py::C.run","m.py:10-40"]}; goal keeps matching lines.
  interface readArgs {
    full?: boolean;
    goal?: string;
    max_tokens?: number;
    refs: Array<string>;
    context_lines?: number;
    with_neighbors?: boolean;
  }
  function read(ref: string, options?: Omit<readArgs, "refs">): ToolReply<{items?: {id?: string; path?: string; lines?: [number, number]; text?: string; signature?: string; truncated?: boolean}[]; errors?: {ref: string; code: string; message: string}[]}>;
  function read(args: readArgs): ToolReply<{items?: {id?: string; path?: string; lines?: [number, number]; text?: string; signature?: string; truncated?: boolean}[]; errors?: {ref: string; code: string; message: string}[]}>;
  // Every use of a symbol, by file and calling function, from parsed code. E.g. {"ref":"m.py::f#function"}; kind=importers or imports with path: file deps.
  interface referencesArgs {
    kind?: string;
    path?: string;
    ref?: string;
    limit?: number;
    scope?: string;
    include_weak?: boolean;
  }
  function references(ref: string, options?: Omit<referencesArgs, "ref">): ToolReply<{identifier?: string; files?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string][]>; ambiguous?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string][]>; imports?: Record<string, string[]>; importers?: Record<string, string[]>; truncated?: boolean}>;
  function references(args?: referencesArgs): ToolReply<{identifier?: string; files?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string][]>; ambiguous?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string][]>; imports?: Record<string, string[]>; importers?: Record<string, string[]>; truncated?: boolean}>;
  const refs: typeof references;
  // Files that use a symbol, to check before changing it. E.g. {"ref":"m.py::f#function"}; analysis=rename_safety with new_name finds clashes.
  interface impactArgs {
    analysis?: "blast_radius" | "rename_safety";
    new_name?: string;
    ref: string;
    limit?: number;
    scope?: string;
    max_tokens?: number;
  }
  function impact(ref: string, options?: Omit<impactArgs, "ref">): ToolReply<{status?: string; safe?: boolean; files?: Record<string, string[]>}>;
  function impact(args: impactArgs): ToolReply<{status?: string; safe?: boolean; files?: Record<string, string[]>}>;
  // Hotspots, dead code, untested complex functions. E.g. {"analysis":"hotspots"}.
  interface healthArgs {
    analysis: string;
    scope?: string;
    top_n?: number;
    max_tokens?: number;
    min_confidence?: number;
    include_tests?: boolean;
    fresh?: boolean;
  }
  function health(analysis: string, options?: Omit<healthArgs, "analysis">): ToolReply<Record<string, unknown>>;
  function health(args: healthArgs): ToolReply<Record<string, unknown>>;
  type GraphResult<T> = {items: T[]; truncated: boolean; warnings: string[]; confidence?: string};
  // Call sites with enclosing symbol refs and an ambiguity flag.
  function callers(ref: string, options?: {limit?: number; scope?: string}): GraphResult<{file: string; line: number; column: number | null; ref: string; ambiguous: boolean}>;
  // Resolved outgoing call sites for an indexed path::Name ref.
  function callees(ref: string): GraphResult<{line: number; column: number; ref: string; signature: string}> & {unresolved: number};
  // Paths with resolved imports from this file.
  function importers(path: string): GraphResult<string>;
  // Resolved outgoing import paths.
  function imports(path: string): GraphResult<string>;
  // File outline rows with symbol refs and signatures.
  function symbols(path: string): GraphResult<{ref: string; start: number; end: number; signature: string}>;
  function call(name: "search" | "outline" | "read" | "references" | "impact" | "health", args?: Record<string, unknown>): ToolReply<unknown>;
}
