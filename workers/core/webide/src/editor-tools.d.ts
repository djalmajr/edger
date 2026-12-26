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
  /** The search stopped before the end of this file, so there can be more. */
  truncated: boolean;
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
  /** There can be files with a match that are not in `results`. */
  moreFiles: boolean;
  results: SearchResult[];
  /** There can be more matches than `matchCount`. */
  truncated: boolean;
};
export function highlightCode(path: string, source: string): string;
export function languageFor(path: string): string;
/** Problems stops at this number, so there can be more. */
export const MAX_PROBLEMS: number;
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
