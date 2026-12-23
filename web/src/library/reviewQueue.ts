// The review queue: proposals made by automated steps ("Find ISBNs", "Match metadata"),
// waiting for you to accept or reject them in bulk. Nothing here writes to a
// book except through the server's accept, which re-checks each book first and
// writes the lot as one undoable batch (crates/lexmechanic_db/src/proposals.rs).
//
// This module is the screen's state machine and its pure rules, so they can be
// tested without mounting anything:
//
// * the list is the server's page of proposals, best score first, loaded a
//   page at a time as you scroll (a library can queue tens of thousands);
// * a score is a band: High (0.8 and up), Low (under 0.4), Medium between;
// * `a` accepts and `r` rejects the selected rows, or the current row when
//   nothing is selected; `j`/`k` move, Space toggles selection;
// * a proposal can offer other candidates; picking one makes it the value an
//   accept writes;
// * "Accept all High" acts on the whole current filter by sending the filter,
//   not thousands of ids;
// * an accept offers Undo in the shared toast;
// * a book can have several pending fields (title, authors, ...): each is a row,
//   and "Accept all N for this book" takes the book's loaded rows in one batch.

import { reactive } from "vue";
import * as realApi from "./api";
import { describeJobProgress } from "./api";
import type { AcceptReport, FindIsbnsReport, FindIsbnsScope, MatchMetadataReport, MatchMetadataSource, Proposal, ProposalCounts, ProposalFilter, ProposalSelection, ProposalStatus } from "./api";
import { showToast } from "./deleteFlow";

export type ReviewApi = Pick<typeof realApi, "fetchProposals" | "acceptProposals" | "rejectProposals" | "undoProposals" | "findIsbns" | "matchMetadata">;

/** Rows fetched per request. */
export const REVIEW_PAGE_SIZE = 200;
/** Fixed row height in pixels: the list is windowed, so every row is the same height. */
export const REVIEW_ROW_HEIGHT = 96;
/** A score at or above this is High. */
export const HIGH_SCORE = 0.8;
/** A score below this is Low. */
export const LOW_SCORE = 0.4;

export type ScoreBand = "high" | "medium" | "low";
export type BandFilter = "any" | ScoreBand;
export type ReviewTab = "pending" | "accepted" | "rejected";
export const REVIEW_TABS: { value: ReviewTab; label: string }[] = [
  { value: "pending", label: "Pending" },
  { value: "accepted", label: "Accepted" },
  { value: "rejected", label: "Rejected" },
];

export const BAND_LABEL: Record<ScoreBand, string> = { high: "High", medium: "Medium", low: "Low" };

export function scoreBand(score: number): ScoreBand {
  return score >= HIGH_SCORE ? "high" : score < LOW_SCORE ? "low" : "medium";
}

/** `0.87` as `87%`: the score is a likelihood, not a count. */
export function formatScore(score: number): string {
  return `${Math.round(Math.min(1, Math.max(0, score)) * 100)}%`;
}

/** The server filter's score range for a band. `maxScore` is exclusive, so the bands tile 0..1. */
export function bandRange(band: BandFilter): { minScore?: number; maxScore?: number } {
  switch (band) {
    case "high":
      return { minScore: HIGH_SCORE };
    case "medium":
      return { minScore: LOW_SCORE, maxScore: HIGH_SCORE };
    case "low":
      return { maxScore: LOW_SCORE };
    default:
      return {};
  }
}

/**
 * The filter "Accept all High" acts on: the current filter narrowed to scores of 0.8 and up,
 * or null when the band filter already excludes every High score.
 */
export function highFilter(source: string, band: BandFilter, field = ""): ProposalFilter | null {
  const { minScore, maxScore } = bandRange(band);
  if (maxScore !== undefined && maxScore <= HIGH_SCORE) return null;
  return { status: "pending", ...(source ? { source } : {}), ...(field ? { field } : {}), minScore: Math.max(HIGH_SCORE, minScore ?? 0) };
}

/** A snippet with its matched text, which the server marks `[like this]`, split for highlighting. */
export function splitSnippet(snippet: string | undefined): { before: string; match: string; after: string } {
  const text = snippet ?? "";
  const open = text.indexOf("[");
  const close = open < 0 ? -1 : text.indexOf("]", open);
  if (open < 0 || close < 0) return { before: text, match: "", after: "" };
  return { before: text.slice(0, open), match: text.slice(open + 1, close), after: text.slice(close + 1) };
}

export const FIELD_LABEL: Record<string, string> = {
  "identifiers:isbn": "ISBN",
  title: "Title",
  authors: "Authors",
  publisher: "Publisher",
  pubdate: "Published",
  series: "Series",
  series_index: "Series number",
  languages: "Languages",
};

export function fieldLabel(field: string): string {
  if (FIELD_LABEL[field]) return FIELD_LABEL[field];
  const kind = field.startsWith("identifiers:") ? field.slice("identifiers:".length) : field;
  return kind.charAt(0).toUpperCase() + kind.slice(1);
}

export const SOURCE_LABEL: Record<string, string> = { "pdf-text": "PDF text", filename: "File name", "catalog:openlibrary": "Open Library", "catalog:google": "Google Books" };

export function sourceLabel(source: string): string {
  return SOURCE_LABEL[source] ?? source;
}

/** A proposal's value as text; nothing is a dash. */
export function displayValue(v: unknown): string {
  if (v === null || v === undefined || v === "") return "—";
  if (Array.isArray(v)) return v.length ? v.join(", ") : "—";
  return String(v);
}

/** A field's value as the row shows it: authors "A & B", a date by its year (or its day, when it is not a January 1), languages and the rest in a list. */
export function displayField(field: string, v: unknown): string {
  if (field === "identifiers:isbn") return displayIsbn(v);
  if (field === "authors" && Array.isArray(v)) return v.length ? v.join(" & ") : "—";
  if (field === "pubdate" && typeof v === "string" && v) {
    const day = v.slice(0, 10);
    return day.endsWith("-01-01") ? day.slice(0, 4) : day;
  }
  return displayValue(v);
}

/** An ISBN-13 with its usual hyphen grouping is not computable without the range table: group 3-1-... as printed is enough. */
export function displayIsbn(v: unknown): string {
  const s = displayValue(v);
  return /^\d{13}$/.test(s) ? `${s.slice(0, 3)}-${s.slice(3)}` : s;
}

/** The authors line, "Ann Author and 2 more". */
export function authorsLine(authors: string[]): string {
  if (authors.length === 0) return "";
  if (authors.length <= 2) return authors.join(" & ");
  return `${authors[0]} and ${authors.length - 1} more`;
}

/** The status line after an accept. */
export function describeAccept(r: AcceptReport): string {
  const parts = [`Accepted ${r.applied.toLocaleString("en-US")}`];
  if (r.stale > 0) parts.push(`${r.stale.toLocaleString("en-US")} skipped: the book changed since`);
  if (r.failed > 0) parts.push(`${r.failed.toLocaleString("en-US")} failed`);
  return parts.join(" · ");
}

/** One line for the finished "Find ISBNs" job. */
export function describeFindIsbnsReport(r: FindIsbnsReport): string {
  const n = (v: number) => v.toLocaleString("en-US");
  const parts: string[] = [];
  if (r.cancelled) parts.push("stopped early — run it again to continue");
  if (r.examined === 0 && !r.cancelled) {
    parts.push(r.already_examined > 0 ? `nothing new to read (${n(r.already_examined)} books already looked at)` : "no PDFs without an ISBN to read");
  } else {
    parts.push(`${n(r.proposed)} ISBN${r.proposed === 1 ? "" : "s"} found in ${n(r.examined)} books`);
  }
  if (r.auto_accepted > 0) parts.push(`${n(r.auto_accepted)} accepted automatically`);
  if (r.needs_ocr > 0) parts.push(`${n(r.needs_ocr)} need OCR (no text on the pages)`);
  if (r.no_isbn_found > 0) parts.push(`${n(r.no_isbn_found)} had no ISBN`);
  if (r.not_proposed_again > 0) parts.push(`${n(r.not_proposed_again)} already proposed or rejected`);
  if (r.failed_count > 0) parts.push(`${n(r.failed_count)} could not be read`);
  if (r.missing_count > 0) parts.push(`${n(r.missing_count)} files missing`);
  return parts.join(" · ");
}

/** One line for the finished "Match metadata" job. */
export function describeMatchReport(r: MatchMetadataReport): string {
  const n = (v: number) => v.toLocaleString("en-US");
  const parts: string[] = [];
  if (r.cancelled) parts.push("stopped early — run it again to continue");
  if (r.examined === 0 && !r.cancelled) {
    parts.push(r.already_examined > 0 ? `nothing new to look at (${n(r.already_examined)} books already looked at)` : "no books in scope");
  } else {
    parts.push(`${n(r.proposed)} suggestion${r.proposed === 1 ? "" : "s"} for ${n(r.examined)} books`);
  }
  const bySource = Object.entries(r.by_source ?? {}).map(([source, count]) => `${n(count)} from ${sourceLabel(source)}`);
  if (bySource.length) parts.push(bySource.join(", "));
  if (r.auto_accepted > 0) parts.push(`${n(r.auto_accepted)} accepted automatically`);
  if (r.kept_existing > 0) parts.push(`${n(r.kept_existing)} kept as other candidates of better suggestions already waiting`);
  if (r.not_proposed_again > 0) parts.push(`${n(r.not_proposed_again)} already proposed or rejected`);
  if (r.skipped_not_junk > 0) parts.push(`${n(r.skipped_not_junk)} skipped: title and author look fine`);
  if (r.no_guess > 0) parts.push(`${n(r.no_guess)} file names said nothing usable`);
  if (r.no_isbn > 0) parts.push(`${n(r.no_isbn)} have no ISBN to look up`);
  const c = r.catalog;
  if (c) {
    if (c.requests > 0 || c.cache_hits > 0) parts.push(`catalog: ${n(c.requests)} asked, ${n(c.cache_hits)} remembered, ${n(c.not_found)} unknown`);
    if (c.google_quota_exceeded) parts.push("Google Books quota used up — run again later to continue");
    if (c.open_library_stopped) parts.push("Open Library asked to slow down — run again later to continue");
    if (c.unreachable) parts.push("a catalog could not be reached");
    if (c.failed > 0) parts.push(`${n(c.failed)} lookups failed`);
  }
  return parts.join(" · ");
}

export type FinderScopeKind = "selected" | "search" | "all";

export function finderScopeFor(kind: FinderScopeKind, ids: number[]): FindIsbnsScope {
  return kind === "all" ? { all: true } : { bookIds: [...ids] };
}

export type FinderPhase = "idle" | "running" | "done";

export function createReviewController(api: ReviewApi = realApi, hooks: { libraryChanged?: () => void } = {}) {
  const state = reactive({
    tab: "pending" as ReviewTab,
    source: "",
    /** The field filter: `title`, `authors`, ... or all. */
    field: "",
    band: "any" as BandFilter,
    items: [] as Proposal[],
    total: 0,
    counts: { by_status: {}, by_source: {}, by_field: {} } as ProposalCounts,
    loading: false,
    error: null as string | null,
    /** Selected proposal ids. */
    selected: [] as number[],
    /** Index in `items` of the row the keyboard acts on. */
    cursor: 0,
    /** The alternative picked for a proposal id, written instead of its top value on accept. */
    chosen: {} as Record<number, unknown>,
    /** Proposal id whose alternatives list is open. */
    openAlternatives: null as number | null,
    busy: false,
    note: "",
    finder: {
      phase: "idle" as FinderPhase,
      scope: "all" as FinderScopeKind,
      autoAccept: false,
      autoAcceptAbove: 0.9,
      rescan: false,
      progress: "",
      jobId: null as number | null,
      report: null as FindIsbnsReport | null,
      error: null as string | null,
    },
    /** The "Match metadata" job's panel. */
    matcher: {
      phase: "idle" as FinderPhase,
      scope: "all" as FinderScopeKind,
      filename: true,
      catalog: true,
      onlyJunk: true,
      autoAccept: false,
      autoAcceptAbove: 0.9,
      rescan: false,
      progress: "",
      jobId: null as number | null,
      report: null as MatchMetadataReport | null,
      error: null as string | null,
    },
  });
  // Bumped by every reload, so a slow page of an old filter cannot land on a new one.
  let epoch = 0;

  function filter(): ProposalFilter {
    return { status: state.tab, ...(state.source ? { source: state.source } : {}), ...(state.field ? { field: state.field } : {}), ...bandRange(state.band) };
  }

  /** Reloads from the first page. Keeps the cursor near where it was. */
  async function load(): Promise<void> {
    const mine = ++epoch;
    state.loading = true;
    state.error = null;
    try {
      const page = await api.fetchProposals(filter(), 0, REVIEW_PAGE_SIZE);
      if (mine !== epoch) return;
      state.items = page.items;
      state.total = page.total;
      state.counts = page.counts;
      const alive = new Set(page.items.map((p) => p.id));
      state.selected = state.selected.filter((id) => alive.has(id));
      state.cursor = Math.min(state.cursor, Math.max(0, page.items.length - 1));
    } catch (e) {
      if (mine === epoch) state.error = e instanceof Error ? e.message : String(e);
    } finally {
      if (mine === epoch) state.loading = false;
    }
  }

  /** Appends the next page, when there is one. */
  async function loadMore(): Promise<void> {
    if (state.loading || state.items.length >= state.total) return;
    const mine = epoch;
    state.loading = true;
    try {
      const page = await api.fetchProposals(filter(), state.items.length, REVIEW_PAGE_SIZE);
      if (mine !== epoch) return;
      const have = new Set(state.items.map((p) => p.id));
      state.items.push(...page.items.filter((p) => !have.has(p.id)));
      state.total = page.total;
      state.counts = page.counts;
    } catch (e) {
      if (mine === epoch) state.error = e instanceof Error ? e.message : String(e);
    } finally {
      if (mine === epoch) state.loading = false;
    }
  }

  function resetView(): void {
    state.selected = [];
    state.cursor = 0;
    state.chosen = {};
    state.openAlternatives = null;
  }

  async function setTab(tab: ReviewTab): Promise<void> {
    state.tab = tab;
    resetView();
    await load();
  }

  async function setSource(source: string): Promise<void> {
    state.source = source;
    resetView();
    await load();
  }

  async function setField(field: string): Promise<void> {
    state.field = field;
    resetView();
    await load();
  }

  async function setBand(band: BandFilter): Promise<void> {
    state.band = band;
    resetView();
    await load();
  }

  // ----- selection and the cursor -----

  function isSelected(id: number): boolean {
    return state.selected.includes(id);
  }

  function toggle(id: number): void {
    state.selected = isSelected(id) ? state.selected.filter((s) => s !== id) : [...state.selected, id];
  }

  function selectAllLoaded(on: boolean): void {
    state.selected = on ? state.items.map((p) => p.id) : [];
  }

  function moveCursor(delta: number): void {
    if (state.items.length === 0) return;
    state.cursor = Math.min(state.items.length - 1, Math.max(0, state.cursor + delta));
    // Near the end of what is loaded: fetch the next page before the list runs out.
    if (state.cursor >= state.items.length - 20) void loadMore();
  }

  /** The ids a key or a bulk button acts on: the selection, else the row under the cursor. */
  function targetIds(): number[] {
    if (state.selected.length > 0) return [...state.selected];
    const row = state.items[state.cursor];
    return row ? [row.id] : [];
  }

  // ----- alternatives -----

  /** Picks one of a proposal's other candidates as the value to write. */
  function choose(p: Proposal, value: unknown): void {
    if (value === p.new_value) delete state.chosen[p.id];
    else state.chosen[p.id] = value;
    state.openAlternatives = null;
  }

  /** The value an accept would write for this proposal. */
  function valueFor(p: Proposal): unknown {
    return p.id in state.chosen ? state.chosen[p.id] : p.new_value;
  }

  /** The score of the value an accept would write (a picked alternative has its own). */
  function scoreFor(p: Proposal): number {
    if (!(p.id in state.chosen)) return p.score;
    return p.evidence.alternatives?.find((a) => a.value === state.chosen[p.id])?.score ?? p.score;
  }

  // ----- deciding -----

  function chosenFor(ids: number[]): Record<number, unknown> {
    const out: Record<number, unknown> = {};
    for (const id of ids) if (id in state.chosen) out[id] = state.chosen[id];
    return out;
  }

  async function afterDecision(): Promise<void> {
    state.selected = [];
    await load();
  }

  async function runAccept(sel: ProposalSelection, chosen: Record<number, unknown>): Promise<AcceptReport | null> {
    if (state.busy) return null;
    state.busy = true;
    state.error = null;
    try {
      const report = await api.acceptProposals(sel, chosen);
      state.note = describeAccept(report);
      for (const id of Object.keys(chosen)) delete state.chosen[Number(id)];
      if (report.applied > 0) hooks.libraryChanged?.();
      const batch = report.change_batch;
      if (batch) {
        showToast(state.note, {
          label: "Undo",
          run: async () => {
            const undone = await api.undoProposals(batch);
            hooks.libraryChanged?.();
            await load();
            return `Put back ${undone.restored.toLocaleString("en-US")}${undone.skipped ? ` · ${undone.skipped.toLocaleString("en-US")} left alone: edited since` : ""}`;
          },
        });
      }
      await afterDecision();
      return report;
    } catch (e) {
      state.error = e instanceof Error ? e.message : String(e);
      return null;
    } finally {
      state.busy = false;
    }
  }

  /** Accepts the given proposals (the selection, or the current row, when omitted). */
  async function accept(ids: number[] = targetIds()): Promise<AcceptReport | null> {
    if (ids.length === 0 || state.tab !== "pending") return null;
    return runAccept({ ids }, chosenFor(ids));
  }

  async function reject(ids: number[] = targetIds()): Promise<number> {
    if (ids.length === 0 || state.tab !== "pending" || state.busy) return 0;
    state.busy = true;
    state.error = null;
    try {
      const { rejected } = await api.rejectProposals({ ids });
      state.note = `Rejected ${rejected.toLocaleString("en-US")}: they will not be proposed again`;
      for (const id of ids) delete state.chosen[id];
      await afterDecision();
      return rejected;
    } catch (e) {
      state.error = e instanceof Error ? e.message : String(e);
      return 0;
    } finally {
      state.busy = false;
    }
  }

  /** How many pending proposals "Accept all High" would take, for the confirm. */
  async function countHigh(): Promise<number> {
    const f = highFilter(state.source, state.band, state.field);
    if (!f || state.tab !== "pending") return 0;
    return (await api.fetchProposals(f, 0, 1)).total;
  }

  /** Accepts every pending High proposal in the current filter, by filter (no id list). */
  async function acceptAllHigh(): Promise<AcceptReport | null> {
    const f = highFilter(state.source, state.band, state.field);
    if (!f || state.tab !== "pending") return null;
    return runAccept({ filter: f }, {});
  }

  // ----- one book, several fields -----

  /** The loaded pending rows of one book. */
  function rowsOfBook(bookId: number): Proposal[] {
    return state.items.filter((p) => p.book_id === bookId);
  }

  /** Accepts every loaded row of one book, in one batch (each with the alternative picked for it, if any). */
  async function acceptBook(bookId: number): Promise<AcceptReport | null> {
    const ids = rowsOfBook(bookId).map((p) => p.id);
    return accept(ids);
  }

  /** Handles a key in the list. Returns whether it was used, so the caller can stop the event. */
  function handleKey(event: Pick<KeyboardEvent, "key" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey">): boolean {
    if (event.ctrlKey || event.metaKey || event.altKey) return false;
    switch (event.key) {
      case "a":
        void accept();
        return true;
      case "r":
        void reject();
        return true;
      case "j":
      case "ArrowDown":
        moveCursor(1);
        return true;
      case "k":
      case "ArrowUp":
        moveCursor(-1);
        return true;
      case " ": {
        const row = state.items[state.cursor];
        if (row) toggle(row.id);
        return true;
      }
      default:
        return false;
    }
  }

  // ----- the Find ISBNs job -----

  async function startFinder(ids: number[]): Promise<void> {
    const f = state.finder;
    if (f.phase === "running") return;
    f.phase = "running";
    f.error = null;
    f.report = null;
    f.progress = "Starting…";
    try {
      const report = await api.findIsbns(
        finderScopeFor(f.scope, ids),
        { autoAcceptAbove: f.autoAccept ? f.autoAcceptAbove : undefined, rescan: f.rescan },
        { onStart: (id) => (f.jobId = id), onProgress: (job) => (f.progress = describeJobProgress(job.progress)) },
      );
      f.report = report;
      if (report.auto_accepted > 0) hooks.libraryChanged?.();
    } catch (e) {
      f.error = e instanceof Error ? e.message : String(e);
    } finally {
      f.phase = "done";
      f.jobId = null;
      f.progress = "";
    }
    await load();
  }

  // ----- the Match metadata job -----

  async function startMatcher(ids: number[]): Promise<void> {
    const m = state.matcher;
    if (m.phase === "running") return;
    const sources: MatchMetadataSource[] = [...(m.filename ? (["filename"] as const) : []), ...(m.catalog ? (["catalog"] as const) : [])];
    if (sources.length === 0) {
      m.error = "Choose at least one source: file names or the online catalogs.";
      m.phase = "done";
      return;
    }
    m.phase = "running";
    m.error = null;
    m.report = null;
    m.progress = "Starting…";
    try {
      const report = await api.matchMetadata(
        finderScopeFor(m.scope, ids),
        { sources, onlyJunk: m.onlyJunk, autoAcceptAbove: m.autoAccept ? m.autoAcceptAbove : undefined, rescan: m.rescan },
        { onStart: (id) => (m.jobId = id), onProgress: (job) => (m.progress = describeJobProgress(job.progress)) },
      );
      m.report = report;
      if (report.auto_accepted > 0) hooks.libraryChanged?.();
    } catch (e) {
      m.error = e instanceof Error ? e.message : String(e);
    } finally {
      m.phase = "done";
      m.jobId = null;
      m.progress = "";
    }
    await load();
  }

  return { state, filter, load, loadMore, setTab, setSource, setField, setBand, rowsOfBook, acceptBook, startMatcher, isSelected, toggle, selectAllLoaded, moveCursor, targetIds, choose, valueFor, scoreFor, accept, reject, countHigh, acceptAllHigh, handleKey, startFinder };
}

export type ReviewController = ReturnType<typeof createReviewController>;

/** The tab's count, for its label. */
export function tabCount(counts: ProposalCounts, status: ProposalStatus): number {
  return counts.by_status[status] ?? 0;
}
