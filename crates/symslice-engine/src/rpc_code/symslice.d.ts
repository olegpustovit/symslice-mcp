declare namespace symslice {
  type ToolReply<T> = {ok: true; data?: T; status?: string; warnings?: string[]; _meta?: {confidence?: string}};
  // Find declarations, regex hits, or related code (nl). Rows give file index, line, kind, name, snippet and enclosing ref.
  interface searchArgs {
    cursor?: string;
    include_body?: boolean;
    mode?: "keyword" | "regex" | "nl";
    per_file_limit?: number;
    query: string;
    scope?: string;
    limit?: number;
    max_tokens?: number;
    fuzzy?: boolean;
    compact?: boolean;
    diagnostics?: boolean;
    with_neighbors?: boolean;
  }
  function search(query: string, options?: Omit<searchArgs, "query">): Array<{path: string; line: number; name: string; kind: string; signature: string; ref: string; body?: string}> & ToolReply<{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean; more_paths?: string[]; hint?: string}>;
  function search(args: searchArgs): Array<{path: string; line: number; name: string; kind: string; signature: string; ref: string; body?: string}> & ToolReply<{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean; more_paths?: string[]; hint?: string}>;
  // List file declarations and lines.
  interface outlineArgs {
    path?: string;
    paths?: string[];
    view?: string;
    max_tokens?: number;
  }
  function outline(path?: string, options?: Omit<outlineArgs, "path">): ToolReply<{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}>;
  function outline(args?: outlineArgs): ToolReply<{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}>;
  // Batch symbol bodies or path:N-M ranges.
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
  // Find bound uses and their callers.
  interface referencesArgs {
    kind?: string;
    path?: string;
    ref?: string;
    limit?: number;
    scope?: string;
    include_weak?: boolean;
  }
  function references(ref: string, options?: Omit<referencesArgs, "ref">): ToolReply<{identifier?: string; files?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string | null, evidence?: string][]>; ambiguous?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string | null, evidence?: string][]>; overrides?: Record<string, [number, number | null, string, string | null, string][]>; name_only_count?: number; imports?: Record<string, string[]>; importers?: Record<string, string[]>; truncated?: boolean}>;
  function references(args?: referencesArgs): ToolReply<{identifier?: string; files?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string | null, evidence?: string][]>; ambiguous?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string | null, evidence?: string][]>; overrides?: Record<string, [number, number | null, string, string | null, string][]>; name_only_count?: number; imports?: Record<string, string[]>; importers?: Record<string, string[]>; truncated?: boolean}>;
  function refs(ref: string | referencesArgs, options?: Omit<referencesArgs, "ref">): {path: string; line: number; column: number | null; kind: string; name?: string; ambiguous: boolean; evidence?: string}[];
  // Check affected files or rename collisions.
  interface impactArgs {
    analysis?: "blast_radius" | "rename_safety";
    new_name?: string;
    ref: string;
    limit?: number;
    scope?: string;
    max_tokens?: number;
  }
  function impact(ref: string, options?: Omit<impactArgs, "ref">): ToolReply<{status?: string; safe?: boolean; files?: Record<string, string[]>; sites?: Record<string, [number, number | null, string, (string | null)?, string?][]>; overrides?: Record<string, [number, number | null, string, string | null, string][]>}>;
  function impact(args: impactArgs): ToolReply<{status?: string; safe?: boolean; files?: Record<string, string[]>; sites?: Record<string, [number, number | null, string, (string | null)?, string?][]>; overrides?: Record<string, [number, number | null, string, string | null, string][]>}>;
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
  // Call sites with enclosing refs and ambiguity.
  function callers(ref: string, options?: {limit?: number; scope?: string}): GraphResult<{file: string; line: number; column: number | null; ref: string; ambiguous: boolean; evidence?: string}> & {overrides: Record<string, [line: number, column: number | null, kind: string, enclosing: string | null, evidence: string][]>};
  // Review proposed sites. Pass changed signatures as roots and old types or receiver-qualified fields as terms. Returns up to eight additional sites.
  type SiteEvidence = [site: string, evidence: string, source?: string];
  function checkSites(args: {roots?: string[]; candidates: string[]; terms?: string[]; wiring?: {pattern: string; paths: string[]}; scope?: string; limit?: number}): {candidates: SiteEvidence[]; missing: SiteEvidence[]; leads: SiteEvidence[]; omitted: number; capped: string[]; unresolved: string[]};
  // Resolved outgoing calls.
  function callees(ref: string): GraphResult<{line: number; column: number; ref: string; signature: string}> & {unresolved: number};
  // Files importing this file.
  function importers(path: string): GraphResult<string>;
  // Files imported by this file.
  function imports(path: string): GraphResult<string>;
  // Symbols and signatures.
  function symbols(path: string): GraphResult<{path: string; ref: string; line: number; end: number; name: string; signature: string}>;
  // Show signatures, one grep hit per enclosing symbol, or short excerpts of requested bodies.
  function compact(rows: {path?: string; file?: string; line?: number; signature?: string; name?: string; body?: string; text?: string}[]): string;
  function text(result: unknown): string;
  function call(name: "search" | "outline" | "read" | "references" | "impact" | "health", args?: Record<string, unknown>): ToolReply<unknown>;
}
