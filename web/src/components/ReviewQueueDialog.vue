<script setup lang="ts">
// "Review…": the queue of metadata proposals made by automated steps ("Find ISBNs
// in PDFs", "Match metadata"), to accept or reject in bulk. Nothing is written until
// you accept, and an accept can be undone from the toast. The state machine and
// the rules are in ../library/reviewQueue.ts (tested there).

import { computed, nextTick, onMounted, ref, watch } from "vue";

import { cancelLibraryJob } from "../library/api";
import type { Proposal } from "../library/api";
import {
  authorsLine,
  BAND_LABEL,
  describeFindIsbnsReport,
  describeMatchReport,
  displayField,
  fieldLabel,
  formatScore,
  highFilter,
  REVIEW_ROW_HEIGHT,
  REVIEW_TABS,
  scoreBand,
  sourceLabel,
  splitSnippet,
  tabCount,
  type BandFilter,
  type FinderScopeKind,
  type ReviewController,
} from "../library/reviewQueue";
import { scrollTopForIndex, windowRange } from "../library/virtualList";
import { confirmDialog } from "./dialogs/confirm";
import Dialog from "./Dialog.vue";

const props = withDefaults(defineProps<{ controller: ReviewController; selectedIds: number[]; /** The books the list shows now, when a search or filter is active. */ searchIds?: number[]; searchActive?: boolean; startFinder?: boolean; startMatcher?: boolean }>(), {
  searchIds: () => [],
  searchActive: false,
  startFinder: false,
  startMatcher: false,
});
const emit = defineEmits<{ close: [] }>();

const c = props.controller;
const state = c.state;
const finder = state.finder;
const matcher = state.matcher;

const bands: { value: BandFilter; label: string }[] = [
  { value: "any", label: "Any score" },
  { value: "high", label: "High (80% and up)" },
  { value: "medium", label: "Medium" },
  { value: "low", label: "Low (under 40%)" },
];
const sources = computed(() => Object.keys(state.counts.by_source).sort());
const fields = computed(() => Object.keys(state.counts.by_field ?? {}).sort());
const finderOpen = ref(props.startFinder);
const matcherOpen = ref(props.startMatcher);
const finderRunning = computed(() => finder.phase === "running");
const matcherRunning = computed(() => matcher.phase === "running");
const jobRunning = computed(() => finderRunning.value || matcherRunning.value);
const scopeIds = computed(() => (finder.scope === "search" ? props.searchIds : props.selectedIds));
const matcherScopeIds = computed(() => (matcher.scope === "search" ? props.searchIds : props.selectedIds));
const allSelected = computed(() => state.items.length > 0 && state.selected.length === state.items.length);
const canDecide = computed(() => state.tab === "pending" && !state.busy);
const highPossible = computed(() => state.tab === "pending" && highFilter(state.source, state.band) !== null);
const actOn = computed(() => c.targetIds().length);

// ----- the windowed list -----

const scroller = ref<HTMLElement | null>(null);
const scrollTop = ref(0);
const viewport = ref(480);
const range = computed(() => windowRange({ count: state.items.length, rowHeight: REVIEW_ROW_HEIGHT, scrollTop: scrollTop.value, viewportHeight: viewport.value, overscan: 4 }));
const rows = computed(() => state.items.slice(range.value.start, range.value.end).map((p, i) => ({ p, index: range.value.start + i })));

function measure() {
  if (scroller.value && scroller.value.clientHeight > 0) viewport.value = scroller.value.clientHeight;
}
function onScroll() {
  if (!scroller.value) return;
  scrollTop.value = scroller.value.scrollTop;
  if (range.value.end >= state.items.length - 10) void c.loadMore();
}
// The keyboard cursor stays on screen.
watch(
  () => state.cursor,
  async () => {
    await nextTick();
    if (!scroller.value) return;
    const next = scrollTopForIndex(state.cursor, { count: state.items.length, rowHeight: REVIEW_ROW_HEIGHT, scrollTop: scroller.value.scrollTop, viewportHeight: viewport.value });
    if (next !== scroller.value.scrollTop) {
      scroller.value.scrollTop = next;
      scrollTop.value = next;
    }
  },
);

onMounted(async () => {
  measure();
  await c.load();
  await nextTick();
  scroller.value?.focus({ preventScroll: true });
});

function onKeydown(event: KeyboardEvent) {
  const t = event.target as HTMLElement | null;
  // Typing into a field, or a button's own Space and Enter, are not list commands.
  if (t && (["INPUT", "TEXTAREA", "SELECT"].includes(t.tagName) || (t.tagName === "BUTTON" && (event.key === " " || event.key === "Enter")))) return;
  if (c.handleKey(event)) event.preventDefault();
}

// ----- what a row shows -----

function oldText(p: Proposal): string {
  return displayField(p.field, p.old_value);
}
function newText(p: Proposal): string {
  return displayField(p.field, c.valueFor(p));
}
/** How many of this book's fields are waiting in the loaded rows. */
function bookRowCount(p: Proposal): number {
  return state.tab === "pending" ? c.rowsOfBook(p.book_id).length : 0;
}
function snippetOf(p: Proposal) {
  const alt = p.id in state.chosen ? p.evidence.alternatives?.find((a) => a.value === state.chosen[p.id]) : undefined;
  return splitSnippet(alt?.snippet ?? p.evidence.snippet);
}
function pageOf(p: Proposal): number | undefined {
  const alt = p.id in state.chosen ? p.evidence.alternatives?.find((a) => a.value === state.chosen[p.id]) : undefined;
  return alt?.page ?? p.evidence.page;
}
function toggleAlternatives(p: Proposal) {
  state.openAlternatives = state.openAlternatives === p.id ? null : p.id;
}
const decidedLabel = (p: Proposal) => (p.status === "accepted" ? `Accepted${p.decided_by === "auto" ? " automatically" : ""}` : p.status === "rejected" ? "Rejected" : p.status);

// ----- bulk -----

async function acceptSelected() {
  await c.accept();
}
async function acceptHigh() {
  const n = await c.countHigh();
  if (n === 0) {
    state.note = "Nothing scores High in this view.";
    return;
  }
  const sure = await confirmDialog(`Accept ${n.toLocaleString("en-US")} proposal${n === 1 ? "" : "s"} scoring 80% or higher${state.source ? ` from ${sourceLabel(state.source)}` : ""}? They are written as one batch that you can undo.`, { title: "Accept all High", confirmLabel: "Accept" });
  if (sure) await c.acceptAllHigh();
}
async function rejectSelected() {
  await c.reject();
}

// ----- Find ISBNs -----

async function runFinder() {
  await c.startFinder(scopeIds.value);
}
function cancelFinder() {
  if (finder.jobId !== null) void cancelLibraryJob(finder.jobId);
}
function setScope(kind: FinderScopeKind) {
  finder.scope = kind;
}

// ----- Match metadata -----

async function runMatcher() {
  await c.startMatcher(matcherScopeIds.value);
}
function cancelMatcher() {
  if (matcher.jobId !== null) void cancelLibraryJob(matcher.jobId);
}
function setMatcherScope(kind: FinderScopeKind) {
  matcher.scope = kind;
}
</script>

<template>
  <Dialog title="Review" size="full" show-close :busy="state.busy || jobRunning" @close="emit('close')">
    <p class="hint">
      Suggestions that automated steps made for your books wait here until you decide. Nothing changes in your library until you accept; an accept is one batch you can undo, and a rejected suggestion is never made again. <kbd>A</kbd> accepts, <kbd>R</kbd> rejects, <kbd>J</kbd>/<kbd>K</kbd> move,
      <kbd>Space</kbd> selects.
    </p>

    <div class="review-toolbar">
      <div role="tablist" aria-label="Status" class="tabs">
        <button v-for="t in REVIEW_TABS" :key="t.value" type="button" role="tab" class="tab" :class="{ active: state.tab === t.value }" :aria-selected="state.tab === t.value" :data-testid="`tab-${t.value}`" @click="c.setTab(t.value)">
          {{ t.label }} <span class="count">{{ tabCount(state.counts, t.value).toLocaleString("en-US") }}</span>
        </button>
      </div>
      <label>
        Source
        <select :value="state.source" data-testid="source" @change="c.setSource(($event.target as HTMLSelectElement).value)">
          <option value="">All sources</option>
          <option v-for="s in sources" :key="s" :value="s">{{ sourceLabel(s) }} ({{ (state.counts.by_source[s] ?? 0).toLocaleString("en-US") }})</option>
        </select>
      </label>
      <label>
        Score
        <select :value="state.band" data-testid="band" @change="c.setBand(($event.target as HTMLSelectElement).value as BandFilter)">
          <option v-for="b in bands" :key="b.value" :value="b.value">{{ b.label }}</option>
        </select>
      </label>
      <label>
        Field
        <select :value="state.field" data-testid="field" @change="c.setField(($event.target as HTMLSelectElement).value)">
          <option value="">All fields</option>
          <option v-for="f in fields" :key="f" :value="f">{{ fieldLabel(f) }} ({{ (state.counts.by_field?.[f] ?? 0).toLocaleString("en-US") }})</option>
        </select>
      </label>
      <span class="spacer" />
      <button type="button" data-testid="open-matcher" :aria-expanded="matcherOpen" @click="matcherOpen = !matcherOpen">Match metadata…</button>
      <button type="button" data-testid="open-finder" :aria-expanded="finderOpen" @click="finderOpen = !finderOpen">Find ISBNs in PDFs…</button>
    </div>

    <section v-if="matcherOpen" class="finder" aria-label="Match metadata" data-testid="matcher">
      <p class="hint">
        Suggests titles, authors, publishers and dates from what the file names say and from what Open Library and Google Books know about a book's ISBN. Every suggestion waits here for you; each shows what it was read from. The catalogs are asked politely, about a book a second, and answers are remembered.
      </p>
      <fieldset :disabled="matcherRunning" class="scope">
        <legend>Which books</legend>
        <label><input type="radio" name="matcher-scope" :checked="matcher.scope === 'selected'" :disabled="selectedIds.length === 0" data-testid="matcher-scope-selected" @change="setMatcherScope('selected')" /> The {{ selectedIds.length.toLocaleString("en-US") }} selected book{{ selectedIds.length === 1 ? "" : "s" }}</label>
        <label v-if="searchActive"><input type="radio" name="matcher-scope" :checked="matcher.scope === 'search'" :disabled="searchIds.length === 0" data-testid="matcher-scope-search" @change="setMatcherScope('search')" /> The {{ searchIds.length.toLocaleString("en-US") }} book{{ searchIds.length === 1 ? "" : "s" }} in the current search or filter</label>
        <label><input type="radio" name="matcher-scope" :checked="matcher.scope === 'all'" data-testid="matcher-scope-all" @change="setMatcherScope('all')" /> Every book in the library</label>
      </fieldset>
      <fieldset :disabled="matcherRunning" class="scope">
        <legend>Where from</legend>
        <label><input v-model="matcher.filename" type="checkbox" data-testid="source-filename" /> File names and folders</label>
        <label><input v-model="matcher.catalog" type="checkbox" data-testid="source-catalog" /> Online catalogs, by ISBN (Open Library, then Google Books)</label>
      </fieldset>
      <label class="inline"><input v-model="matcher.onlyJunk" type="checkbox" :disabled="matcherRunning" data-testid="only-junk" /> Only guess from file names for books whose title or author looks wrong (the file name, “Unknown”, “Untitled”)</label>
      <label class="inline"><input v-model="matcher.autoAccept" type="checkbox" :disabled="matcherRunning" data-testid="matcher-auto-accept" /> Accept clear matches automatically</label>
      <label v-if="matcher.autoAccept" class="inline indent">
        at or above
        <input v-model.number="matcher.autoAcceptAbove" type="number" min="0" max="1" step="0.05" :disabled="matcherRunning" class="narrow" data-testid="matcher-auto-above" />
        <span class="hint">(0 to 1) and a clear lead over the next candidate. The rest wait here.</span>
      </label>
      <label class="inline"><input v-model="matcher.rescan" type="checkbox" :disabled="matcherRunning" data-testid="matcher-rescan" /> Look at books looked at before, too</label>
      <div class="finder-run">
        <button type="button" class="primary" :disabled="matcherRunning || (matcher.scope !== 'all' && matcherScopeIds.length === 0)" data-testid="run-matcher" @click="runMatcher">{{ matcherRunning ? "Matching…" : "Match metadata" }}</button>
        <button v-if="matcherRunning && matcher.jobId !== null" type="button" data-testid="cancel-matcher" @click="cancelMatcher">Cancel</button>
        <span v-if="matcherRunning" class="hint" role="status" data-testid="matcher-progress">{{ matcher.progress }}</span>
      </div>
      <p v-if="matcher.report" class="hint" role="status" data-testid="matcher-report">{{ describeMatchReport(matcher.report) }}</p>
      <p v-if="matcher.error" class="error" role="alert">{{ matcher.error }}</p>
    </section>

    <section v-if="finderOpen" class="finder" aria-label="Find ISBNs in PDFs" data-testid="finder">
      <p class="hint">Reads the first and last pages of every PDF that has no ISBN and queues the ISBN it finds for your review. Scanned pages with no text layer are counted as needing OCR. Books it has looked at are skipped next time.</p>
      <fieldset :disabled="finderRunning" class="scope">
        <legend>Which books</legend>
        <label><input type="radio" name="finder-scope" :checked="finder.scope === 'selected'" :disabled="selectedIds.length === 0" data-testid="scope-selected" @change="setScope('selected')" /> The {{ selectedIds.length.toLocaleString("en-US") }} selected book{{ selectedIds.length === 1 ? "" : "s" }}</label>
        <label v-if="searchActive"><input type="radio" name="finder-scope" :checked="finder.scope === 'search'" :disabled="searchIds.length === 0" data-testid="scope-search" @change="setScope('search')" /> The {{ searchIds.length.toLocaleString("en-US") }} book{{ searchIds.length === 1 ? "" : "s" }} in the current search or filter</label>
        <label><input type="radio" name="finder-scope" :checked="finder.scope === 'all'" data-testid="scope-all" @change="setScope('all')" /> Every book in the library</label>
      </fieldset>
      <label class="inline"><input v-model="finder.autoAccept" type="checkbox" :disabled="finderRunning" data-testid="auto-accept" /> Accept clear matches automatically</label>
      <label v-if="finder.autoAccept" class="inline indent">
        at or above
        <input v-model.number="finder.autoAcceptAbove" type="number" min="0" max="1" step="0.05" :disabled="finderRunning" class="narrow" data-testid="auto-above" />
        <span class="hint">(0 to 1) and a clear lead over the next candidate. The rest wait here.</span>
      </label>
      <label class="inline"><input v-model="finder.rescan" type="checkbox" :disabled="finderRunning" data-testid="rescan" /> Read books looked at before, too</label>
      <div class="finder-run">
        <button type="button" class="primary" :disabled="finderRunning || (finder.scope !== 'all' && scopeIds.length === 0)" data-testid="run-finder" @click="runFinder">{{ finderRunning ? "Reading…" : "Find ISBNs" }}</button>
        <button v-if="finderRunning && finder.jobId !== null" type="button" data-testid="cancel-finder" @click="cancelFinder">Cancel</button>
        <span v-if="finderRunning" class="hint" role="status" data-testid="finder-progress">{{ finder.progress }}</span>
      </div>
      <p v-if="finder.report" class="hint" role="status" data-testid="finder-report">{{ describeFindIsbnsReport(finder.report) }}</p>
      <p v-if="finder.error" class="error" role="alert">{{ finder.error }}</p>
    </section>

    <div v-if="state.tab === 'pending'" class="bulk">
      <label class="inline"><input type="checkbox" :checked="allSelected" :disabled="state.items.length === 0" aria-label="Select all loaded" data-testid="select-all" @change="c.selectAllLoaded(($event.target as HTMLInputElement).checked)" /> {{ state.selected.length.toLocaleString("en-US") }} selected</label>
      <button type="button" :disabled="!canDecide || actOn === 0" data-testid="accept-selected" @click="acceptSelected">Accept {{ state.selected.length > 0 ? "selected" : "this one" }}</button>
      <button type="button" :disabled="!canDecide || actOn === 0" data-testid="reject-selected" @click="rejectSelected">Reject {{ state.selected.length > 0 ? "selected" : "this one" }}</button>
      <button type="button" class="primary" :disabled="!canDecide || !highPossible" data-testid="accept-high" @click="acceptHigh">Accept all High</button>
    </div>
    <p v-if="state.note" class="hint" role="status" data-testid="note">{{ state.note }}</p>
    <p v-if="state.error" class="error" role="alert">{{ state.error }}</p>

    <div ref="scroller" class="list" tabindex="0" role="listbox" aria-label="Proposals" aria-multiselectable="true" data-testid="list" @scroll="onScroll" @keydown="onKeydown">
      <p v-if="state.items.length === 0 && !state.loading" class="empty" role="status" data-testid="empty">
        {{ state.tab === "pending" ? "Nothing is waiting for review. Use “Find ISBNs in PDFs…” or “Match metadata…” to look for some." : state.tab === "accepted" ? "Nothing accepted yet." : "Nothing rejected." }}
      </p>
      <div :style="{ height: range.padTop + 'px' }" />
      <div
        v-for="{ p, index } in rows"
        :key="p.id"
        class="row"
        :class="{ cursor: index === state.cursor, selected: c.isSelected(p.id) }"
        :style="{ height: REVIEW_ROW_HEIGHT + 'px' }"
        role="option"
        :aria-selected="c.isSelected(p.id)"
        data-testid="row"
        @click="state.cursor = index"
      >
        <input v-if="state.tab === 'pending'" type="checkbox" :checked="c.isSelected(p.id)" :aria-label="`Select ${p.title}`" @click.stop="c.toggle(p.id)" />
        <div class="main">
          <div class="who">
            <strong class="title">{{ p.title || "(untitled)" }}</strong>
            <span v-if="p.authors.length" class="muted"> — {{ authorsLine(p.authors) }}</span>
          </div>
          <div class="change">
            <span class="field">{{ fieldLabel(p.field) }}</span>
            <span class="old">{{ oldText(p) }}</span>
            <span aria-hidden="true">→</span>
            <strong class="new" data-testid="new-value">{{ newText(p) }}</strong>
            <span class="band" :class="scoreBand(c.scoreFor(p))" :title="`Score ${c.scoreFor(p).toFixed(2)}`" data-testid="score">{{ BAND_LABEL[scoreBand(c.scoreFor(p))] }} {{ formatScore(c.scoreFor(p)) }}</span>
            <span class="source" data-testid="source-label">{{ sourceLabel(p.source) }}</span>
            <span v-if="p.status !== 'pending'" class="status">{{ decidedLabel(p) }}</span>
          </div>
          <div class="evidence" data-testid="evidence" :title="p.evidence.why">
            <template v-if="p.evidence.why">
              <span data-testid="why">{{ p.evidence.why }}</span>
              <span v-if="p.evidence.catalog_title" class="page" data-testid="catalog-title">catalog title: “{{ p.evidence.catalog_title }}”</span>
              <span v-if="p.evidence.agreed_with?.length" class="page">also from {{ p.evidence.agreed_with.map(sourceLabel).join(", ") }}</span>
            </template>
            <template v-else-if="snippetOf(p).match">
              …{{ snippetOf(p).before }}<mark>{{ snippetOf(p).match }}</mark
              >{{ snippetOf(p).after }}…
            </template>
            <template v-else>{{ snippetOf(p).before }}</template>
            <span v-if="pageOf(p)" class="page">page {{ pageOf(p) }}</span>
            <span v-if="p.evidence.occurrences && p.evidence.occurrences > 1" class="page">printed {{ p.evidence.occurrences }} times</span>
          </div>
        </div>
        <div class="actions">
          <template v-if="state.tab === 'pending'">
            <button type="button" :disabled="state.busy" :data-testid="`accept-${p.id}`" @click.stop="c.accept([p.id])">Accept</button>
            <button type="button" :disabled="state.busy" :data-testid="`reject-${p.id}`" @click.stop="c.reject([p.id])">Reject</button>
            <button v-if="bookRowCount(p) > 1" type="button" :disabled="state.busy" :data-testid="`accept-book-${p.id}`" :title="`Accept every field waiting for ${p.title || 'this book'} (${bookRowCount(p)} loaded) in one batch`" @click.stop="c.acceptBook(p.book_id)">Accept all {{ bookRowCount(p) }} for this book</button>
            <button v-if="p.evidence.alternatives?.length" type="button" class="link" :aria-expanded="state.openAlternatives === p.id" :data-testid="`alternatives-${p.id}`" @click.stop="toggleAlternatives(p)">Other candidates ({{ p.evidence.alternatives.length }})</button>
          </template>
          <ul v-if="state.openAlternatives === p.id && p.evidence.alternatives" class="alternatives" role="menu" @click.stop>
            <li v-if="p.id in state.chosen" role="none">
              <button type="button" role="menuitem" @click="c.choose(p, p.new_value)">{{ displayField(p.field, p.new_value) }} <span class="muted">{{ formatScore(p.score) }} · original</span></button>
            </li>
            <li v-for="(alt, i) in p.evidence.alternatives" :key="i" role="none">
              <button type="button" role="menuitem" :data-testid="`alt-${p.id}-${i}`" @click="c.choose(p, alt.value)">
                {{ displayField(p.field, alt.value) }} <span class="muted">{{ formatScore(alt.score) }}<template v-if="alt.page"> · page {{ alt.page }}</template><template v-if="alt.source"> · {{ sourceLabel(alt.source) }}</template></span>
              </button>
            </li>
          </ul>
        </div>
      </div>
      <div :style="{ height: range.padBottom + 'px' }" />
      <p v-if="state.items.length < state.total" class="muted more" role="status">Showing {{ state.items.length.toLocaleString("en-US") }} of {{ state.total.toLocaleString("en-US") }}; more load as you scroll.</p>
    </div>
    <template #footer>
      <button type="button" :disabled="state.busy || jobRunning" @click="emit('close')">Close</button>
    </template>
  </Dialog>
</template>

<style scoped>
.hint {
  color: var(--fg-muted);
  font-size: var(--fs-body);
  margin: 0;
}
.error {
  color: var(--danger);
  margin: 0;
}
.muted {
  color: var(--fg-muted);
}
kbd {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 0 0.3rem;
  font-size: 0.85em;
}
.review-toolbar,
.bulk,
.finder-run {
  display: flex;
  gap: 0.5rem;
  align-items: center;
  flex-wrap: wrap;
}
.spacer {
  flex: 1;
}
.tabs {
  display: flex;
  gap: 0.25rem;
}
.tab {
  border: 1px solid var(--border);
  background: none;
}
.tab.active {
  background: var(--accent-soft);
  border-color: var(--accent);
  font-weight: 600;
}
.count {
  color: var(--fg-muted);
  margin-left: 0.2rem;
}
.finder {
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  padding: 0.6rem 0.8rem;
  display: flex;
  flex-direction: column;
  gap: 0.4rem;
}
.finder fieldset {
  border: none;
  padding: 0;
  margin: 0;
  display: flex;
  flex-direction: column;
  gap: 0.2rem;
}
.inline {
  display: inline-flex;
  gap: 0.4rem;
  align-items: center;
}
.indent {
  margin-left: 1.4rem;
}
.narrow {
  width: 5rem;
}
.list {
  position: relative;
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  height: min(60vh, 560px);
  overflow-y: auto;
  min-width: 0;
}
.list:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}
.empty {
  padding: 1.5rem;
  text-align: center;
  color: var(--fg-muted);
  margin: 0;
}
.more {
  text-align: center;
  margin: 0;
  padding: 0.4rem;
}
.row {
  position: relative;
  display: flex;
  gap: 0.6rem;
  align-items: flex-start;
  box-sizing: border-box;
  padding: 0.4rem 0.6rem;
  border-bottom: 1px solid var(--border);
  overflow: visible;
}
.row.selected {
  background: var(--accent-soft);
}
.row.cursor {
  box-shadow: inset 3px 0 0 var(--accent);
}
.main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 0.15rem;
}
.who,
.change,
.evidence {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.change {
  display: flex;
  gap: 0.4rem;
  align-items: baseline;
}
.field {
  color: var(--fg-muted);
}
.old {
  color: var(--fg-muted);
  text-decoration: line-through;
  text-decoration-color: transparent;
}
.new {
  font-family: monospace;
}
.band {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 0 0.4rem;
  font-size: var(--fs-body);
  white-space: nowrap;
}
.band.high {
  color: var(--success);
  border-color: var(--success);
}
.band.medium {
  color: var(--warning);
  border-color: var(--warning);
}
.band.low {
  color: var(--danger);
  border-color: var(--danger);
}
.source,
.status,
.page {
  color: var(--fg-muted);
  font-size: var(--fs-body);
}
.evidence {
  color: var(--fg-muted);
  font-size: var(--fs-body);
}
.evidence .page {
  margin-left: 0.5rem;
}
mark {
  background: var(--accent-soft);
  color: var(--fg);
  font-weight: 600;
  padding: 0 0.1rem;
}
.actions {
  position: relative;
  display: flex;
  gap: 0.3rem;
  align-items: center;
  flex-shrink: 0;
}
.link {
  border: none;
  background: none;
  color: var(--accent);
  height: auto;
  padding: 0 0.2rem;
}
.alternatives {
  position: absolute;
  right: 0;
  top: 100%;
  z-index: 5;
  margin: 0.2rem 0 0;
  padding: 0.25rem;
  list-style: none;
  background: var(--bg-raised);
  border: 1px solid var(--border-strong);
  border-radius: var(--radius-md);
  box-shadow: var(--shadow-menu);
  min-width: 16rem;
}
.alternatives button {
  display: flex;
  width: 100%;
  justify-content: space-between;
  gap: 1rem;
  border: none;
  background: none;
  text-align: left;
  font-family: monospace;
}
.alternatives button:hover {
  background: var(--accent-soft);
}
</style>
