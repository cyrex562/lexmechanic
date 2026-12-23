// The Review screen: what a row shows, the keys, the bulk buttons, the
// alternatives, and starting "Find ISBNs in PDFs" from it.

import { createApp, nextTick, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { AcceptReport, Proposal, ProposalPage } from "../library/api";
import { dismissToast, toastState } from "../library/deleteFlow";
import { createReviewController } from "../library/reviewQueue";
import type { ReviewApi } from "../library/reviewQueue";
import ReviewQueueDialog from "./ReviewQueueDialog.vue";

const confirm = vi.hoisted(() => ({ confirmDialog: vi.fn() }));
vi.mock("./dialogs/confirm", () => ({ confirmDialog: confirm.confirmDialog }));

const proposal = (id: number, over: Partial<Proposal> = {}): Proposal => ({
  id,
  run_id: "fix-1",
  book_id: id * 10,
  field: "identifiers:isbn",
  old_value: null,
  new_value: "9780306406157",
  source: "pdf-text",
  evidence: { snippet: "Copyright 2019 ISBN [978-0-306-40615-7] Printed in the USA", page: 3, occurrences: 2, alternatives: [{ value: "9780804429573", score: 0.3, page: 20, snippet: "Bibliography [9780804429573]" }] },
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
const page = (items: Proposal[]): ProposalPage => ({ total: items.length, offset: 0, limit: 200, items, counts: { by_status: { pending: items.length, accepted: 4 }, by_source: { "pdf-text": items.length } } });
const accepted = (over: Partial<AcceptReport> = {}): AcceptReport => ({ applied: 1, stale: 0, failed: 0, change_batch: "acc-1", applied_ids: [1], stale_ids: [], failures: [], skipped: 0, ...over });

let app: App | null = null;
let host: HTMLElement | null = null;

beforeEach(() => {
  dismissToast();
  confirm.confirmDialog.mockReset();
});
afterEach(() => {
  app?.unmount();
  host?.remove();
  app = null;
  host = null;
});

function fakeApi(over: Partial<ReviewApi> = {}): ReviewApi {
  return {
    fetchProposals: vi.fn(async () => page([proposal(1), proposal(2, { score: 0.5, title: "Second", authors: [] }), proposal(3, { score: 0.2, evidence: { snippet: "plain text", page: 9 } })])),
    acceptProposals: vi.fn(async () => accepted()),
    rejectProposals: vi.fn(async () => ({ rejected: 1 })),
    undoProposals: vi.fn(async () => ({ restored: 1, skipped: 0, failed: 0 })),
    matchMetadata: vi.fn(async () => ({
      run_id: "m",
      in_scope: 2,
      already_examined: 0,
      examined: 2,
      proposed: 3,
      auto_accepted: 0,
      by_source: { filename: 3 },
      not_proposed_again: 0,
      kept_existing: 0,
      skipped_not_junk: 0,
      no_guess: 0,
      no_isbn: 0,
      catalog: { requests: 0, cache_hits: 0, not_found: 0, failed: 0, google_quota_exceeded: false, open_library_stopped: false, unreachable: false, skipped_stopped: 0 },
      cancelled: false,
    })),
    findIsbns: vi.fn(async () => ({ run_id: "r", in_scope: 2, already_examined: 0, examined: 2, proposed: 1, auto_accepted: 0, not_proposed_again: 0, needs_ocr: 1, no_isbn_found: 0, failed_count: 0, failed: [], missing_count: 0, cancelled: false })),
    ...over,
  };
}

async function settle() {
  for (let i = 0; i < 4; i++) {
    await new Promise((r) => setTimeout(r, 0));
    await nextTick();
  }
}

async function mount(api: ReviewApi = fakeApi(), props: Record<string, unknown> = {}) {
  const controller = createReviewController(api);
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(ReviewQueueDialog, { controller, selectedIds: [5, 6], ...props });
  app.mount(host);
  await settle();
  return { controller, api };
}

const q = <T extends HTMLElement = HTMLElement>(sel: string) => document.body.querySelector<T>(sel);
const qa = (sel: string) => [...document.body.querySelectorAll<HTMLElement>(sel)];
const press = (key: string) => q("[data-testid=list]")!.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));

describe("a row", () => {
  it("shows the book, the change, a coloured score band, and the evidence with the ISBN highlighted and its page", async () => {
    await mount();
    const rows = qa("[data-testid=row]");
    expect(rows).toHaveLength(3);
    const first = rows[0];
    expect(first.textContent).toContain("Book 1");
    expect(first.textContent).toContain("Ann Author");
    expect(first.textContent).toContain("ISBN");
    expect(first.querySelector("[data-testid=new-value]")!.textContent).toBe("978-0306406157");
    const score = first.querySelector("[data-testid=score]")!;
    expect(score.textContent!.trim()).toBe("High 90%");
    expect(score.classList.contains("high")).toBe(true);
    expect(rows[1].querySelector("[data-testid=score]")!.classList.contains("medium")).toBe(true);
    expect(rows[2].querySelector("[data-testid=score]")!.classList.contains("low")).toBe(true);
    expect(first.querySelector("mark")!.textContent).toBe("978-0-306-40615-7");
    expect(first.querySelector("[data-testid=evidence]")!.textContent).toContain("page 3");
    expect(first.querySelector("[data-testid=evidence]")!.textContent).toContain("printed 2 times");
    // A snippet with nothing marked is shown plain.
    expect(rows[2].querySelector("mark")).toBeNull();
  });

  it("is a window onto the list: a long queue renders far fewer rows than it has", async () => {
    const many = Array.from({ length: 500 }, (_, i) => proposal(i + 1));
    await mount(fakeApi({ fetchProposals: vi.fn(async () => ({ ...page(many), total: 500 })) }));
    expect(qa("[data-testid=row]").length).toBeLessThan(40);
    // The rest is a spacer, so the scrollbar still stands for all 500.
    expect(qa("[data-testid=list] > div:not([data-testid=row])").some((d) => d.style.height.endsWith("px") && parseInt(d.style.height) > 10000)).toBe(true);
  });
});

describe("accepting and rejecting", () => {
  it("accepts one row from its button and leaves an Undo toast", async () => {
    const { api } = await mount();
    q("[data-testid=accept-1]")!.click();
    await vi.waitFor(() => expect(api.acceptProposals).toHaveBeenCalledWith({ ids: [1] }, {}));
    await vi.waitFor(() => expect(toastState.toast?.actionLabel).toBe("Undo"));
    expect(q("[data-testid=note]")!.textContent).toBe("Accepted 1");
  });

  it("rejects one row from its button", async () => {
    const { api } = await mount();
    q("[data-testid=reject-2]")!.click();
    await vi.waitFor(() => expect(api.rejectProposals).toHaveBeenCalledWith({ ids: [2] }));
  });

  it("takes the selected rows with Accept selected, and the row under the cursor when none is selected", async () => {
    const { api, controller } = await mount();
    expect(q("[data-testid=accept-selected]")!.textContent!.trim()).toBe("Accept this one");
    qa("[data-testid=row] input[type=checkbox]")[0].click();
    qa("[data-testid=row] input[type=checkbox]")[2].click();
    await nextTick();
    expect(controller.state.selected).toEqual([1, 3]);
    expect(q("[data-testid=accept-selected]")!.textContent!.trim()).toBe("Accept selected");
    q("[data-testid=reject-selected]")!.click();
    await vi.waitFor(() => expect(api.rejectProposals).toHaveBeenCalledWith({ ids: [1, 3] }));
  });

  it("asks before accepting all High, then sends the filter and not the ids", async () => {
    confirm.confirmDialog.mockResolvedValue(true);
    const { api } = await mount();
    q("[data-testid=accept-high]")!.click();
    await vi.waitFor(() => expect(api.acceptProposals).toHaveBeenCalled());
    expect(confirm.confirmDialog.mock.calls[0][0]).toContain("3 proposals scoring 80% or higher");
    expect(api.acceptProposals).toHaveBeenLastCalledWith({ filter: { status: "pending", minScore: 0.8 } }, {});
  });

  it("writes nothing when the confirm is declined", async () => {
    confirm.confirmDialog.mockResolvedValue(false);
    const { api } = await mount();
    q("[data-testid=accept-high]")!.click();
    await vi.waitFor(() => expect(confirm.confirmDialog).toHaveBeenCalled());
    await settle();
    expect(api.acceptProposals).not.toHaveBeenCalled();
  });

  it("disables Accept all High when the score filter excludes High, and hides the buttons on other tabs", async () => {
    await mount();
    const band = q<HTMLSelectElement>("[data-testid=band]")!;
    band.value = "low";
    band.dispatchEvent(new Event("change"));
    await settle();
    expect(q<HTMLButtonElement>("[data-testid=accept-high]")!.disabled).toBe(true);
    q("[data-testid=tab-accepted]")!.click();
    await settle();
    expect(q("[data-testid=accept-high]")).toBeNull();
    expect(q("[data-testid^=accept-1]")).toBeNull();
  });
});

describe("the keyboard", () => {
  it("moves with j and k, selects with Space, and accepts and rejects with a and r", async () => {
    const { api, controller } = await mount();
    press("j");
    await nextTick();
    expect(qa("[data-testid=row]")[1].classList.contains("cursor")).toBe(true);
    press(" ");
    await nextTick();
    expect(controller.state.selected).toEqual([2]);
    press("a");
    await vi.waitFor(() => expect(api.acceptProposals).toHaveBeenCalledWith({ ids: [2] }, {}));
    await vi.waitFor(() => expect(controller.state.busy).toBe(false));
    press("r");
    await vi.waitFor(() => expect(api.rejectProposals).toHaveBeenCalled());
  });

  it("leaves letters alone while typing in a field", async () => {
    const { api } = await mount();
    const field = q<HTMLSelectElement>("[data-testid=band]")!;
    field.dispatchEvent(new KeyboardEvent("keydown", { key: "a", bubbles: true, cancelable: true }));
    await settle();
    expect(api.acceptProposals).not.toHaveBeenCalled();
  });
});

describe("other candidates", () => {
  it("lists them, and picking one makes it the value an accept writes", async () => {
    const { api } = await mount();
    q("[data-testid=alternatives-1]")!.click();
    await nextTick();
    q("[data-testid=alt-1-0]")!.click();
    await nextTick();
    const row = qa("[data-testid=row]")[0];
    expect(row.querySelector("[data-testid=new-value]")!.textContent).toBe("978-0804429573");
    expect(row.querySelector("[data-testid=score]")!.textContent!.trim()).toBe("Low 30%");
    expect(row.querySelector("mark")!.textContent).toBe("9780804429573");
    expect(row.querySelector("[data-testid=evidence]")!.textContent).toContain("page 20");
    q("[data-testid=accept-1]")!.click();
    await vi.waitFor(() => expect(api.acceptProposals).toHaveBeenCalledWith({ ids: [1] }, { 1: "9780804429573" }));
  });
});

describe("Find ISBNs in PDFs", () => {
  it("opens from the Review screen, offers the scope, and starts the job with auto-accept when asked", async () => {
    const { api } = await mount();
    expect(q("[data-testid=finder]")).toBeNull();
    q("[data-testid=open-finder]")!.click();
    await nextTick();
    expect(q("[data-testid=scope-selected]")).not.toBeNull();
    expect(q("[data-testid=scope-search]")).toBeNull();
    q("[data-testid=scope-selected]")!.click();
    q("[data-testid=auto-accept]")!.click();
    await nextTick();
    const above = q<HTMLInputElement>("[data-testid=auto-above]")!;
    above.value = "0.95";
    above.dispatchEvent(new Event("input"));
    q("[data-testid=run-finder]")!.click();
    await vi.waitFor(() => expect(api.findIsbns).toHaveBeenCalled());
    expect(api.findIsbns).toHaveBeenCalledWith({ bookIds: [5, 6] }, { autoAcceptAbove: 0.95, rescan: false }, expect.anything());
    await vi.waitFor(() => expect(q("[data-testid=finder-report]")).not.toBeNull());
    expect(q("[data-testid=finder-report]")!.textContent).toContain("1 ISBN found in 2 books");
    expect(q("[data-testid=finder-report]")!.textContent).toContain("1 need OCR");
  });

  it("opens with the job's panel showing when it is started from the toolbar menu", async () => {
    await mount(fakeApi(), { startFinder: true, searchActive: true, searchIds: [1, 2, 3] });
    expect(q("[data-testid=finder]")).not.toBeNull();
    expect(q("[data-testid=scope-search]")!.parentElement!.textContent).toContain("3 books in the current search");
  });

  it("shows an empty queue's pointer to the job", async () => {
    await mount(fakeApi({ fetchProposals: vi.fn(async () => page([])) }));
    expect(q("[data-testid=empty]")!.textContent).toContain("Find ISBNs in PDFs");
  });
});

describe("match metadata", () => {
  const multi = () =>
    page([
      proposal(1, { book_id: 7, title: "Untitled", field: "title", old_value: "Untitled", new_value: "Red Tide", source: "catalog:openlibrary", score: 0.92, evidence: { why: "ISBN 9780306406157 (book) found in Open Library; the catalog title agrees", catalog_title: "Red Tide", matched_on: "isbn", isbn: "9780306406157", distance: 0.1, alternatives: [{ value: "Red Tide (file)", score: 0.5, source: "filename" }] } }),
      proposal(2, { book_id: 7, title: "Untitled", field: "authors", old_value: ["Unknown"], new_value: ["Kevin Crawford", "Ann Lee"], source: "catalog:openlibrary", score: 0.9, evidence: { why: "found in Open Library" } }),
      proposal(3, { book_id: 8, title: "Scan", field: "title", old_value: "Scan", new_value: "Dune", source: "filename", score: 0.5, evidence: { why: "the file name", matched_on: "filename" } }),
    ]);
  const withFields = (): ProposalPage => ({ ...multi(), counts: { by_status: { pending: 3 }, by_source: { filename: 1, "catalog:openlibrary": 2 }, by_field: { title: 2, authors: 1 } } });

  it("shows why, the catalog title, list values as 'A & B', and the source by name", async () => {
    await mount(fakeApi({ fetchProposals: vi.fn(async () => withFields()) }));
    const rows = qa("[data-testid=row]");
    expect(rows[0].querySelector("[data-testid=why]")!.textContent).toContain("agrees");
    expect(rows[0].querySelector("[data-testid=catalog-title]")!.textContent).toContain("Red Tide");
    expect(rows[0].querySelector("[data-testid=source-label]")!.textContent).toBe("Open Library");
    expect(rows[1].querySelector("[data-testid=new-value]")!.textContent).toBe("Kevin Crawford & Ann Lee");
    expect(rows[2].querySelector("[data-testid=source-label]")!.textContent).toBe("File name");
  });

  it("filters by field from a menu built from the counts", async () => {
    const { api } = await mount(fakeApi({ fetchProposals: vi.fn(async () => withFields()) }));
    const select = q<HTMLSelectElement>("[data-testid=field]")!;
    expect([...select.options].map((o) => o.textContent!.trim())).toEqual(["All fields", "Authors (1)", "Title (2)"]);
    select.value = "authors";
    select.dispatchEvent(new Event("change"));
    await settle();
    expect(api.fetchProposals).toHaveBeenLastCalledWith(expect.objectContaining({ field: "authors" }), 0, 200);
  });

  it("offers 'Accept all N for this book' on a book with several fields, and nowhere else", async () => {
    const { api } = await mount(fakeApi({ fetchProposals: vi.fn(async () => withFields()) }));
    expect(q("[data-testid=accept-book-1]")!.textContent!.trim()).toBe("Accept all 2 for this book");
    expect(q("[data-testid=accept-book-2]")).not.toBeNull();
    expect(q("[data-testid=accept-book-3]")).toBeNull();
    q("[data-testid=accept-book-2]")!.click();
    await vi.waitFor(() => expect(api.acceptProposals).toHaveBeenCalledWith({ ids: [1, 2] }, {}));
  });

  it("lists other sources' values under 'Other candidates' with the source named", async () => {
    await mount(fakeApi({ fetchProposals: vi.fn(async () => withFields()) }));
    q("[data-testid=alternatives-1]")!.click();
    await nextTick();
    expect(q("[data-testid=alt-1-0]")!.textContent).toContain("Red Tide (file)");
    expect(q("[data-testid=alt-1-0]")!.textContent).toContain("File name");
  });

  it("opens the panel, runs the job on the chosen sources and shows the report", async () => {
    const { api } = await mount(fakeApi(), { startMatcher: true });
    expect(q("[data-testid=matcher]")).not.toBeNull();
    q<HTMLInputElement>("[data-testid=source-catalog]")!.click();
    q<HTMLInputElement>("[data-testid=only-junk]")!.click();
    await nextTick();
    q("[data-testid=run-matcher]")!.click();
    await vi.waitFor(() => expect(api.matchMetadata).toHaveBeenCalledWith({ all: true }, { sources: ["filename"], onlyJunk: false, autoAcceptAbove: undefined, rescan: false }, expect.anything()));
    await vi.waitFor(() => expect(q("[data-testid=matcher-report]")!.textContent).toContain("3 suggestions for 2 books"));
  });

  it("is closed until asked for", async () => {
    await mount();
    expect(q("[data-testid=matcher]")).toBeNull();
    q("[data-testid=open-matcher]")!.click();
    await nextTick();
    expect(q("[data-testid=matcher]")).not.toBeNull();
  });
});
