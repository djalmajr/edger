export type Diagnostic = {
  /** Starts at 0. */
  column: number;
  line: number;
  message: string;
  severity: "error" | "warning";
};
export type SearchResult = {
  path: string;
  matches: SearchMatch[];
};
export type SearchMatch = {
  line: number;
  start: number;
  end: number;
  text: string;
};
export type ProjectSearch = {
  error: string | null;
  matchCount: number;
  results: SearchResult[];
  /** The search stopped at its limit, so there can be more. */
  truncated: boolean;
};
export function highlightCode(path: string, source: string): string;
export function languageFor(path: string): string;
export function lintDocument(
  path: string,
  source: string,
  files: Record<string, string>,
): Diagnostic[];
export function searchProjectFiles(
  files: Record<string, string>,
  query: string,
  options?: { caseSensitive?: boolean; regex?: boolean },
): ProjectSearch;
