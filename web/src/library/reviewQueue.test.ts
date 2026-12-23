import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { acceptProposals, fetchProposals, findIsbns, matchMetadata, proposalFilterBody, rejectProposals, undoProposals } from "./api";
import type { AcceptReport, FindIsbnsReport, MatchMetadataReport, Proposal, ProposalPage } from "./api";
import { dismissToast, runToastAction, toastState } from "./deleteFlow";
import {
  authorsLine,
  bandRange,
  createReviewController,
  describeAccept,
  describeFindIsbnsReport,
  describeMatchReport,
  displayField,
  displayIsbn,
  displayValue,
  fieldLabel,
  finderScopeFor,
  formatScore,
  highFilter,
  scoreBand,
  splitSnippet,
  tabCount,
} from "./reviewQueue";
import type { ReviewApi } from "./reviewQueue";

const proposal = (id: number, over: Partial<Proposal> = {}): Proposal => ({
  id,
  run_id: "fix-1",
  book_id: id * 10,
  field: "identifiers:isbn",
  old_value: null,
  new_value: "9780306406157",
  source: "pdf-text",
  evidence: { snippet: "Copyright 2019 ISBN [978-0-306-40615-7] Printed", page: 3, occurrences: 1, alternatives: [{ value: "9780804429573", score: 0.3, page: 20, snippet: "see [9780804429573]" }] },
  score: 0.9,
  status: "pending",
  created: 1,
  decided: null,
  batch: null,
  decided_by: null,
  title: `Book ${id}`,
  authors: ["Ann Author"],
  ...over,
});

const page = (items: Proposal[], over: Partial<ProposalPage> = {}): ProposalPage => ({ total: items.length, offset: 0, limit: 200, items, counts: { by_status: { pending: items.length, accepted: 2 }, by_source: { "pdf-text": items.length } }, ...over });
const matchReport = (over: Partial<MatchMetadataReport> = {}): MatchMetadataReport => ({
  run_id: "match-1",
  in_scope: 10,
  already_examined: 0,
  examined: 10,
  proposed: 7,
  auto_accepted: 0,
  by_source: { filename: 4, "catalog:openlibrary": 3 },
  not_proposed_again: 0,
  kept_existing: 0,
  skipped_not_junk: 0,
  no_guess: 0,
  no_isbn: 0,
  catalog: { requests: 3, cache_hits: 1, not_found: 0, failed: 0, google_quota_exceeded: false, open_library_stopped: false, unreachable: false, skipped_stopped: 0 },
  cancelled: false,
  ...over,
});
const accepted = (over: Partial<AcceptReport> = {}): AcceptReport => ({ applied: 1, stale: 0, failed: 0, change_batch: "acc-1", applied_ids: [1], stale_ids: [], failures: [], skipped: 0, ...over });

function fakeApi(over: Partial<ReviewApi> = {}): ReviewApi {
  return {
    fetchProposals: vi.fn(async () => page([proposal(1), proposal(2, { score: 0.5 }), proposal(3, { score: 0.2 })])),
    acceptProposals: vi.fn(async () => accepted()),
    rejectProposals: vi.fn(async () => ({ rejected: 1 })),
    undoProposals: vi.fn(async () => ({ restored: 1, skipped: 0, failed: 0 })),
    findIsbns: vi.fn(async () => ({ run_id: "fix-2", in_scope: 3, already_examined: 0, examined: 3, proposed: 2, auto_accepted: 0, not_proposed_again: 0, needs_ocr: 1, no_isbn_found: 0, failed_count: 0, failed: [], missing_count: 0, cancelled: false }) as FindIsbnsReport),
    matchMetadata: vi.fn(async () => matchReport()),
    ...over,
  };
}

beforeEach(() => dismissToast());

describe("scores", () => {
  it("fall into High from 0.8, Low under 0.4, and Medium between, with no gap or overlap", () => {
    expect([1, 0.8, 0.79, 0.4, 0.39, 0].map(scoreBand)).toEqual(["high", "high", "medium", "medium", "low", "low"]);
    // The server's max is exclusive, so the three ranges tile 0..1.
    expect(bandRange("high")).toEqual({ minScore: 0.8 });
    expect(bandRange("medium")).toEqual({ minScore: 0.4, maxScore: 0.8 });
    expect(bandRange("low")).toEqual({ maxScore: 0.4 });
    expect(bandRange("any")).toEqual({});
    expect(formatScore(0.874)).toBe("87%");
    expect(formatScore(2)).toBe("100%");
  });

  it("make 'Accept all High' act on the high part of the current view, or on nothing", () => {
    expect(highFilter("", "any")).toEqual({ status: "pending", minScore: 0.8 });
    expect(highFilter("pdf-text", "high")).toEqual({ status: "pending", source: "pdf-text", minScore: 0.8 });
    expect(highFilter("", "medium")).toBeNull();
    expect(highFilter("", "low")).toBeNull();
  });
});

describe("text helpers", () => {
  it("split a snippet around the marked match", () => {
    expect(splitSnippet("a ISBN [978-0-306-40615-7] b")).toEqual({ before: "a ISBN ", match: "978-0-306-40615-7", after: " b" });
    expect(splitSnippet("no match here")).toEqual({ before: "no match here", match: "", after: "" });
    expect(splitSnippet(undefined)).toEqual({ before: "", match: "", after: "" });
  });

  it("show values, isbns, fields and authors", () => {
    expect(displayValue(null)).toBe("—");
    expect(displayValue("")).toBe("—");
    expect(displayValue(["a", "b"])).toBe("a, b");
    expect(displayIsbn("9780306406157")).toBe("978-0306406157");
    expect(displayIsbn(null)).toBe("—");
    expect(fieldLabel("identifiers:isbn")).toBe("ISBN");
    expect(fieldLabel("identifiers:doi")).toBe("Doi");
    expect(fieldLabel("publisher")).toBe("Publisher");
    expect(authorsLine(["A", "B"])).toBe("A & B");
    expect(authorsLine(["A", "B", "C"])).toBe("A and 2 more");
    expect(tabCount({ by_status: { pending: 4 }, by_source: {} }, "pending")).toBe(4);
    expect(tabCount({ by_status: {}, by_source: {} }, "accepted")).toBe(0);
  });

  it("describe an accept and a finished Find ISBNs job", () => {
    expect(describeAccept(accepted({ applied: 5, stale: 2, failed: 1 }))).toBe("Accepted 5 · 2 skipped: the book changed since · 1 failed");
    const report: FindIsbnsReport = { run_id: "r", in_scope: 10, already_examined: 0, examined: 10, proposed: 6, auto_accepted: 2, not_proposed_again: 1, needs_ocr: 2, no_isbn_found: 1, failed_count: 0, failed: [], missing_count: 0, cancelled: false };
    expect(describeFindIsbnsReport(report)).toBe("6 ISBNs found in 10 books · 2 accepted automatically · 2 need OCR (no text on the pages) · 1 had no ISBN · 1 already proposed or rejected");
    expect(describeFindIsbnsReport({ ...report, examined: 0, proposed: 0, already_examined: 4, needs_ocr: 0, no_isbn_found: 0, auto_accepted: 0, not_proposed_again: 0 })).toBe("nothing new to read (4 books already looked at)");
    expect(describeFindIsbnsReport({ ...report, cancelled: true })).toContain("stopped early");
  });

  it("turn a scope choice into the job's scope", () => {
    expect(finderScopeFor("all", [1])).toEqual({ all: true });
    expect(finderScopeFor("selected", [1, 2])).toEqual({ bookIds: [1, 2] });
    expect(finderScopeFor("search", [3])).toEqual({ bookIds: [3] });
  });
});

describe("the controller's list", () => {
  it("loads the pending proposals and changes the view with the tab, source and band", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    expect(c.state.items.map((p) => p.id)).toEqual([1, 2, 3]);
    expect(api.fetchProposals).toHaveBeenLastCalledWith({ status: "pending" }, 0, 200);
    await c.setBand("medium");
    expect(api.fetchProposals).toHaveBeenLastCalledWith({ status: "pending", minScore: 0.4, maxScore: 0.8 }, 0, 200);
    await c.setSource("pdf-text");
    await c.setTab("rejected");
    expect(api.fetchProposals).toHaveBeenLastCalledWith({ status: "rejected", source: "pdf-text", minScore: 0.4, maxScore: 0.8 }, 0, 200);
  });

  it("loads further pages as the cursor nears the end and never repeats a row", async () => {
    const first = Array.from({ length: 30 }, (_, i) => proposal(i + 1));
    const api = fakeApi({
      fetchProposals: vi.fn(async (_f, offset) => (offset === 0 ? page(first, { total: 32 }) : page([proposal(30), proposal(31), proposal(32)], { total: 32, offset: 30 }))),
    });
    const c = createReviewController(api);
    await c.load();
    c.moveCursor(25);
    await vi.waitFor(() => expect(c.state.items).toHaveLength(32));
    expect(new Set(c.state.items.map((p) => p.id)).size).toBe(32);
    expect(api.fetchProposals).toHaveBeenLastCalledWith({ status: "pending" }, 30, 200);
  });

  it("ignores a slow page of a view that was left", async () => {
    let release: (p: ProposalPage) => void = () => undefined;
    const slow = new Promise<ProposalPage>((r) => (release = r));
    const api = fakeApi({ fetchProposals: vi.fn().mockReturnValueOnce(slow).mockResolvedValue(page([proposal(9)])) });
    const c = createReviewController(api);
    const stale = c.load();
    await c.setTab("accepted");
    release(page([proposal(1)]));
    await stale;
    expect(c.state.items.map((p) => p.id)).toEqual([9]);
  });

  it("keeps the selection to rows that are still listed", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    c.toggle(1);
    c.toggle(3);
    expect(c.isSelected(1)).toBe(true);
    c.toggle(1);
    expect(c.state.selected).toEqual([3]);
    (api.fetchProposals as ReturnType<typeof vi.fn>).mockResolvedValueOnce(page([proposal(1), proposal(2)]));
    await c.load();
    expect(c.state.selected).toEqual([]);
    c.selectAllLoaded(true);
    expect(c.state.selected).toEqual([1, 2]);
  });
});

describe("deciding", () => {
  it("accepts the selection, else the row under the cursor", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    c.moveCursor(1);
    await c.accept();
    expect(api.acceptProposals).toHaveBeenLastCalledWith({ ids: [2] }, {});
    c.toggle(1);
    c.toggle(3);
    await c.accept();
    expect(api.acceptProposals).toHaveBeenLastCalledWith({ ids: [1, 3] }, {});
    expect(c.state.selected).toEqual([]);
  });

  it("writes a picked alternative, with its own score, and only for that proposal", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    const p = c.state.items[0];
    expect(c.valueFor(p)).toBe("9780306406157");
    c.choose(p, "9780804429573");
    expect(c.valueFor(p)).toBe("9780804429573");
    expect(c.scoreFor(p)).toBe(0.3);
    await c.accept([1]);
    expect(api.acceptProposals).toHaveBeenLastCalledWith({ ids: [1] }, { 1: "9780804429573" });
    expect(c.state.chosen).toEqual({});
    // Picking the original again clears the choice.
    c.choose(p, "9780804429573");
    c.choose(p, "9780306406157");
    expect(c.state.chosen).toEqual({});
  });

  it("offers Undo after an accept, and undoing reloads and says what was put back", async () => {
    const api = fakeApi();
    const changed = vi.fn();
    const c = createReviewController(api, { libraryChanged: changed });
    await c.load();
    await c.accept([1]);
    expect(changed).toHaveBeenCalledTimes(1);
    expect(toastState.toast?.message).toBe("Accepted 1");
    expect(toastState.toast?.actionLabel).toBe("Undo");
    await runToastAction();
    expect(api.undoProposals).toHaveBeenCalledWith("acc-1");
    expect(toastState.toast?.result).toBe("Put back 1");
    expect(changed).toHaveBeenCalledTimes(2);
    expect(api.fetchProposals).toHaveBeenCalledTimes(3);
  });

  it("offers no Undo when nothing was written, and reports a stale one", async () => {
    const api = fakeApi({ acceptProposals: vi.fn(async () => accepted({ applied: 0, stale: 1, change_batch: null })) });
    const c = createReviewController(api);
    await c.load();
    await c.accept([1]);
    expect(toastState.toast).toBeNull();
    expect(c.state.note).toBe("Accepted 0 · 1 skipped: the book changed since");
  });

  it("rejects, and only on the Pending tab", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    expect(await c.reject([2])).toBe(1);
    expect(api.rejectProposals).toHaveBeenCalledWith({ ids: [2] });
    expect(c.state.note).toContain("will not be proposed again");
    await c.setTab("accepted");
    expect(await c.reject([2])).toBe(0);
    expect(await c.accept([2])).toBeNull();
    expect(api.rejectProposals).toHaveBeenCalledTimes(1);
  });

  it("accepts all High by filter, not by ids, and counts them first", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    await c.setSource("pdf-text");
    expect(await c.countHigh()).toBe(3);
    expect(api.fetchProposals).toHaveBeenLastCalledWith({ status: "pending", source: "pdf-text", minScore: 0.8 }, 0, 1);
    await c.acceptAllHigh();
    expect(api.acceptProposals).toHaveBeenLastCalledWith({ filter: { status: "pending", source: "pdf-text", minScore: 0.8 } }, {});
    await c.setBand("low");
    expect(await c.acceptAllHigh()).toBeNull();
  });

  it("shows the server's refusal and carries on", async () => {
    const api = fakeApi({ acceptProposals: vi.fn(async () => Promise.reject(new Error("409 a file-moving job is running"))) });
    const c = createReviewController(api);
    await c.load();
    expect(await c.accept([1])).toBeNull();
    expect(c.state.error).toContain("file-moving job");
    expect(c.state.busy).toBe(false);
  });
});

describe("keys", () => {
  const key = (k: string) => ({ key: k, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false });

  it("a accepts, r rejects, j and k move, space selects", async () => {
    const api = fakeApi();
    const c = createReviewController(api);
    await c.load();
    expect(c.handleKey(key("j"))).toBe(true);
    expect(c.state.cursor).toBe(1);
    expect(c.handleKey(key(" "))).toBe(true);
    expect(c.state.selected).toEqual([2]);
    expect(c.handleKey(key(" "))).toBe(true);
    expect(c.state.selected).toEqual([]);
    c.handleKey(key("k"));
    c.handleKey(key("k"));
    expect(c.state.cursor).toBe(0);
    c.handleKey(key("a"));
    await vi.waitFor(() => expect(api.acceptProposals).toHaveBeenCalledWith({ ids: [1] }, {}));
    await vi.waitFor(() => expect(c.state.busy).toBe(false));
    c.handleKey(key("r"));
    await vi.waitFor(() => expect(api.rejectProposals).toHaveBeenCalledWith({ ids: [1] }));
  });

  it("stays out of the way of shortcuts with a modifier and of other keys", async () => {
    const c = createReviewController(fakeApi());
    await c.load();
    expect(c.handleKey({ ...key("a"), ctrlKey: true })).toBe(false);
    expect(c.handleKey(key("x"))).toBe(false);
    expect(c.handleKey(key("ArrowDown"))).toBe(true);
    expect(c.state.cursor).toBe(1);
  });
});

describe("the Find ISBNs job", () => {
  it("runs with the scope and auto-accept chosen, shows progress, reports, and reloads the queue", async () => {
    const api = fakeApi({
      findIsbns: vi.fn(async (_scope, _options, handlers) => {
        handlers?.onStart?.(7);
        handlers?.onProgress?.({ id: 7, kind: "find_isbns", state: "running", progress: { phase: "finding ISBNs", cancelled: false, total: 10, seen: 0, hashed: 0, added: 2, already_known: 0, ignored: 0, enriched: 4, errors: 0, bytes_hashed: 0 }, report: null, error: null });
        return { run_id: "r", in_scope: 3, already_examined: 0, examined: 3, proposed: 2, auto_accepted: 1, not_proposed_again: 0, needs_ocr: 0, no_isbn_found: 1, failed_count: 0, failed: [], missing_count: 0, cancelled: false } as FindIsbnsReport;
      }),
    });
    const changed = vi.fn();
    const c = createReviewController(api, { libraryChanged: changed });
    c.state.finder.scope = "selected";
    c.state.finder.autoAccept = true;
    c.state.finder.autoAcceptAbove = 0.85;
    await c.startFinder([4, 5]);
    expect(api.findIsbns).toHaveBeenCalledWith({ bookIds: [4, 5] }, { autoAcceptAbove: 0.85, rescan: false }, expect.anything());
    expect(c.state.finder.phase).toBe("done");
    expect(c.state.finder.report?.proposed).toBe(2);
    expect(changed).toHaveBeenCalled();
    expect(api.fetchProposals).toHaveBeenCalled();
  });

  it("leaves auto-accept off unless asked, and shows a failure", async () => {
    const api = fakeApi({ findIsbns: vi.fn(async () => Promise.reject(new Error("409 a scan job is already running"))) });
    const c = createReviewController(api);
    await c.startFinder([]);
    expect(api.findIsbns).toHaveBeenCalledWith({ all: true }, { autoAcceptAbove: undefined, rescan: false }, expect.anything());
    expect(c.state.finder.error).toContain("already running");
    expect(c.state.finder.phase).toBe("done");
  });
});

describe("several fields per book", () => {
  const fields = () =>
    page([
      proposal(1, { book_id: 7, field: "title", old_value: "Untitled", new_value: "Red Tide", source: "filename", evidence: { why: "x", matched_on: "filename" }, score: 0.55 }),
      proposal(2, { book_id: 7, field: "authors", old_value: ["Unknown"], new_value: ["Kevin Crawford", "Ann Lee"], source: "catalog:openlibrary", score: 0.9 }),
      proposal(3, { book_id: 8, field: "title", old_value: "Scan", new_value: "Dune", source: "filename", score: 0.5 }),
    ]);

  it("shows list values as 'A & B', dates by year, and a field filter that narrows the server request", async () => {
    expect(displayField("authors", ["A", "B"])).toBe("A & B");
    expect(displayField("authors", [])).toBe("—");
    expect(displayField("pubdate", "2019-01-01T00:00:00+00:00")).toBe("2019");
    expect(displayField("pubdate", "2019-05-17T00:00:00+00:00")).toBe("2019-05-17");
    expect(displayField("languages", ["eng", "fra"])).toBe("eng, fra");
    expect(displayField("identifiers:isbn", "9780306406157")).toBe("978-0306406157");
    expect(displayField("series_index", 3)).toBe("3");
    expect(fieldLabel("pubdate")).toBe("Published");
    expect(fieldLabel("series_index")).toBe("Series number");

    const api = fakeApi({ fetchProposals: vi.fn(async () => ({ ...fields(), counts: { by_status: { pending: 3 }, by_source: {}, by_field: { title: 2, authors: 1 } } })) });
    const c = createReviewController(api);
    await c.load();
    await c.setField("authors");
    expect(c.filter()).toMatchObject({ status: "pending", field: "authors" });
    expect(api.fetchProposals).toHaveBeenLastCalledWith(expect.objectContaining({ field: "authors" }), 0, 200);
    expect(c.state.counts.by_field).toEqual({ title: 2, authors: 1 });
    // "Accept all High" stays inside the chosen field.
    expect(highFilter("", "any", "authors")).toEqual({ status: "pending", field: "authors", minScore: 0.8 });
    expect(highFilter("", "any")).toEqual({ status: "pending", minScore: 0.8 });
  });

  it("accepts every loaded field of one book in one request, with the alternatives picked for them", async () => {
    const api = fakeApi({ fetchProposals: vi.fn(async () => fields()) });
    const c = createReviewController(api);
    await c.load();
    expect(c.rowsOfBook(7).map((p) => p.id)).toEqual([1, 2]);
    c.choose(c.state.items[0], "Red Tide (Revised)");
    await c.acceptBook(7);
    expect(api.acceptProposals).toHaveBeenCalledTimes(1);
    expect(api.acceptProposals).toHaveBeenCalledWith({ ids: [1, 2] }, { 1: "Red Tide (Revised)" });
  });
});

describe("the Match metadata job", () => {
  it("describes what it did, source by source, and what it could not do", () => {
    expect(describeMatchReport(matchReport())).toBe("7 suggestions for 10 books · 4 from File name, 3 from Open Library · catalog: 3 asked, 1 remembered, 0 unknown");
    const text = describeMatchReport(matchReport({ proposed: 1, auto_accepted: 1, skipped_not_junk: 4, no_guess: 2, no_isbn: 3, kept_existing: 1, catalog: { requests: 0, cache_hits: 0, not_found: 0, failed: 2, google_quota_exceeded: true, open_library_stopped: false, unreachable: false, skipped_stopped: 1 } }));
    expect(text).toContain("1 suggestion for 10 books");
    expect(text).toContain("1 accepted automatically");
    expect(text).toContain("4 skipped: title and author look fine");
    expect(text).toContain("2 file names said nothing usable");
    expect(text).toContain("3 have no ISBN to look up");
    expect(text).toContain("Google Books quota used up");
    expect(text).toContain("2 lookups failed");
    expect(describeMatchReport(matchReport({ examined: 0, proposed: 0, already_examined: 5, by_source: {} }))).toContain("nothing new to look at (5 books already looked at)");
    expect(describeMatchReport(matchReport({ cancelled: true }))).toContain("stopped early");
  });

  it("runs with the scope, sources and options chosen, shows progress, reports, and reloads the queue", async () => {
    const api = fakeApi({
      matchMetadata: vi.fn(async (_scope, _options, handlers) => {
        handlers?.onStart?.(9);
        handlers?.onProgress?.({ id: 9, kind: "match_metadata", state: "running", progress: { phase: "matching metadata", cancelled: false, total: 10, seen: 0, hashed: 0, added: 2, already_known: 0, ignored: 0, enriched: 4, errors: 0, bytes_hashed: 0 }, report: null, error: null });
        return matchReport({ auto_accepted: 2 });
      }),
    });
    const changed = vi.fn();
    const c = createReviewController(api, { libraryChanged: changed });
    c.state.matcher.scope = "selected";
    c.state.matcher.catalog = false;
    c.state.matcher.onlyJunk = false;
    c.state.matcher.autoAccept = true;
    c.state.matcher.autoAcceptAbove = 0.85;
    await c.startMatcher([4, 5]);
    expect(api.matchMetadata).toHaveBeenCalledWith({ bookIds: [4, 5] }, { sources: ["filename"], onlyJunk: false, autoAcceptAbove: 0.85, rescan: false }, expect.anything());
    expect(c.state.matcher.phase).toBe("done");
    expect(c.state.matcher.report?.proposed).toBe(7);
    expect(changed).toHaveBeenCalled();
    expect(api.fetchProposals).toHaveBeenCalled();
  });

  it("needs a source, and shows a failure", async () => {
    const api = fakeApi({ matchMetadata: vi.fn(async () => Promise.reject(new Error("409 a scan job is already running"))) });
    const c = createReviewController(api);
    c.state.matcher.filename = false;
    c.state.matcher.catalog = false;
    await c.startMatcher([]);
    expect(api.matchMetadata).not.toHaveBeenCalled();
    expect(c.state.matcher.error).toContain("at least one source");
    c.state.matcher.catalog = true;
    await c.startMatcher([]);
    expect(api.matchMetadata).toHaveBeenCalledWith({ all: true }, { sources: ["catalog"], onlyJunk: true, autoAcceptAbove: undefined, rescan: false }, expect.anything());
    expect(c.state.matcher.error).toContain("already running");
  });

  it("is started by the real request with its options", async () => {
    const calls: { url: string; body?: unknown }[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        calls.push({ url, body: init?.body ? JSON.parse(init.body as string) : undefined });
        const body = url.startsWith("/library-jobs/") ? { id: 7, state: "finished", progress: {}, report: { run_id: "r" }, error: null } : { job_id: 7 };
        return new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } });
      }),
    );
    try {
      await matchMetadata({ bookIds: [1, 2] }, { sources: ["filename", "catalog"], onlyJunk: true, autoAcceptAbove: 0.9, rescan: true });
      expect(calls[0]).toEqual({ url: "/match-metadata/default", body: { scope: { book_ids: [1, 2] }, sources: ["filename", "catalog"], only_junk: true, auto_accept_above: 0.9, rescan: true } });
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

describe("the requests", () => {
  const calls: { url: string; method?: string; body?: unknown }[] = [];
  beforeEach(() => {
    calls.length = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        calls.push({ url, method: init?.method, body: init?.body ? JSON.parse(init.body as string) : undefined });
        const body = url.startsWith("/library-jobs/") ? { id: 7, state: "finished", progress: {}, report: { run_id: "r" }, error: null } : url.startsWith("/find-isbns") ? { job_id: 7 } : {};
        return new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } });
      }),
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  it("list with the filter and the page", async () => {
    await fetchProposals({ status: "pending", source: "pdf-text", minScore: 0.8, maxScore: 1 }, 400, 200);
    expect(calls[0].url).toBe("/proposals/default?status=pending&source=pdf-text&min_score=0.8&max_score=1&offset=400&limit=200");
  });

  it("accept by ids with a choice, and by filter", async () => {
    await acceptProposals({ ids: [1, 2] }, { 2: "9780804429573" });
    await acceptProposals({ filter: { status: "pending", minScore: 0.8 } });
    expect(calls[0]).toMatchObject({ url: "/proposals/accept/default", method: "POST", body: { ids: [1, 2], chosen: { 2: "9780804429573" } } });
    // The filter is sent without its status: the server takes pending ones.
    expect(calls[1].body).toEqual({ filter: { min_score: 0.8 }, chosen: {} });
    expect(proposalFilterBody({ status: "accepted", source: "x", field: "f", minScore: 0.1, maxScore: 0.9 })).toEqual({ source: "x", field: "f", min_score: 0.1, max_score: 0.9 });
  });

  it("reject, undo and start the job", async () => {
    await rejectProposals({ ids: [3] });
    await undoProposals("acc-9");
    await findIsbns({ bookIds: [1] }, { autoAcceptAbove: 0.9, rescan: true });
    await findIsbns({ all: true }, {});
    expect(calls[0]).toMatchObject({ url: "/proposals/reject/default", body: { ids: [3] } });
    expect(calls[1]).toMatchObject({ url: "/proposals/undo/default", body: { change_batch: "acc-9" } });
    expect(calls[2]).toMatchObject({ url: "/find-isbns/default", body: { scope: { book_ids: [1] }, auto_accept_above: 0.9, rescan: true } });
    expect(calls[4].body).toEqual({ scope: { all: true } });
  });
});
