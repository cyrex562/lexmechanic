// Server-side folder (and optional file) browser API + pure helpers (T38).
//
// Remote browser users cannot open an OS folder dialog on the server machine.
// When the operator configures allowed browse roots (Settings > Remote access,
// or `--browse-root` in headless mode), these endpoints let write-authorized
// users browse strictly inside those roots.

export interface BrowseRoot {
  name: string;
  path: string;
}

export interface BrowseEntry {
  name: string;
  path: string;
  kind: "dir" | "file";
}

export interface BrowseListResult {
  /** Current server path being listed, or null when viewing the allowed roots. */
  current: string | null;
  /** Parent path if still inside an allowed root; null at a root boundary. */
  parent: string | null;
  entries: BrowseEntry[];
  truncated: boolean;
}

export interface BrowseListOptions {
  /** Server path to list; omit or empty to list the configured allowed roots. */
  path?: string | null;
  /** Include regular files in addition to subfolders. */
  includeFiles?: boolean;
  /** Optional file extensions (without leading dot, e.g. ["zip"]). */
  extensions?: readonly string[];
}

export function buildBrowseListUrl(opts: BrowseListOptions = {}): string {
  const params = new URLSearchParams();
  const path = opts.path?.trim();
  if (path) params.set("path", path);
  if (opts.includeFiles) params.set("files", "1");
  if (opts.extensions && opts.extensions.length > 0) {
    const clean = opts.extensions.map((e) => e.trim().replace(/^\./, "").toLowerCase()).filter(Boolean);
    if (clean.length > 0) params.set("ext", clean.join(","));
  }
  const qs = params.toString();
  return qs ? `/fs/list?${qs}` : "/fs/list";
}

/** Case-insensitive substring filter over directory entries. */
export function filterBrowseEntries(entries: readonly BrowseEntry[], query: string): BrowseEntry[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [...entries];
  return entries.filter((e) => e.name.toLowerCase().includes(needle));
}

export async function fetchBrowseList(opts: BrowseListOptions = {}): Promise<BrowseListResult> {
  const res = await fetch(buildBrowseListUrl(opts));
  if (!res.ok) {
    const text = (await res.text().catch(() => "")).trim();
    throw new Error(text || `Browse folders failed (${res.status})`);
  }
  const body = (await res.json()) as Partial<BrowseListResult>;
  return {
    current: typeof body.current === "string" && body.current.length > 0 ? body.current : null,
    parent: typeof body.parent === "string" && body.parent.length > 0 ? body.parent : null,
    entries: Array.isArray(body.entries) ? body.entries : [],
    truncated: body.truncated === true,
  };
}
