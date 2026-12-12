declare namespace symslice {
  type ToolReply<T> = {ok: true; data?: T; status?: string; warnings?: string[]; _meta?: {confidence?: string}};
  // Rank declarations by name. include_body shows the first body. Regex scans file text.
  interface searchArgs {
    include_body?: boolean;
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
  function search(query: string, options?: Omit<searchArgs, "query">): Array<{path: string; line: number; name: string; kind: string; signature: string; ref: string; body?: string}> & ToolReply<{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean}>;
  function search(args: searchArgs): Array<{path: string; line: number; name: string; kind: string; signature: string; ref: string; body?: string}> & ToolReply<{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean}>;
  // List declarations and line spans in a file.
  interface outlineArgs {
    path?: string;
    paths?: string[];
    view?: string;
    max_tokens?: number;
  }
  function outline(path?: string, options?: Omit<outlineArgs, "path">): ToolReply<{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}>;
  function outline(args?: outlineArgs): ToolReply<{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}>;
  // Read named bodies or path:N-M ranges in one batch.
  interface readArgs {
    full?: boolean;
    goal?: string;
    max_tokens?: number;
    refs: Array<string>;
    context_lines?: number;
    with_neighbors?: boolean;
  }
  function read(ref: string | string[], options?: Omit<readArgs, "refs">): Array<{path?: string; line?: number; ref?: string; signature?: string; body?: string}> & ToolReply<{items?: {id?: string; path?: string; lines?: [number, number]; text?: string; signature?: string; truncated?: boolean}[]; errors?: {ref: string; code: string; message: string}[]}>;
  function read(args: readArgs): Array<{path?: string; line?: number; ref?: string; signature?: string; body?: string}> & ToolReply<{items?: {id?: string; path?: string; lines?: [number, number]; text?: string; signature?: string; truncated?: boolean}[]; errors?: {ref: string; code: string; message: string}[]}>;
  // Find bound uses with file, line and enclosing symbol.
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
  function refs(ref: string | referencesArgs, options?: Omit<referencesArgs, "ref">): {path: string; line: number; column: number | null; kind: string; name?: string}[];
  // Check affected files or rename collisions.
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
  // Find hotspots, dead code and test gaps.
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
  function compact(rows: {path?: string; file?: string; line?: number; signature?: string; name?: string}[]): string;
  function call(name: "search" | "outline" | "read" | "references" | "impact" | "health", args?: Record<string, unknown>): ToolReply<unknown>;
}
