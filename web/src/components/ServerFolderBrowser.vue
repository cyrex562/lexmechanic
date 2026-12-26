<script setup lang="ts">
// Server-side folder (or file) browser modal (T38).
//
// Lets remote browser users on a laptop or tablet pick a server path inside
// operator-configured allowed browse roots without typing raw paths. Single-tap
// opens a folder (no double-click trap on touchscreens); "Choose this folder"
// picks the open directory, or in file mode picking a file selects it for
// "Choose file".

import { computed, onMounted, ref } from "vue";
import { fetchBrowseList, filterBrowseEntries, type BrowseEntry } from "../library/browseFs";
import AppIcon from "./AppIcon.vue";
import Dialog from "./Dialog.vue";

const props = withDefaults(
  defineProps<{
    title?: string;
    /** "folder" picks a directory; "file" picks a regular file inside a directory. */
    mode?: "folder" | "file";
    /** Optional file extensions (without dot, e.g. ["zip"]) when mode === "file". */
    extensions?: readonly string[];
    /** Optional starting server path; falls back to the allowed roots list if invalid/outside. */
    initialPath?: string;
  }>(),
  {
    title: "Browse server folders",
    mode: "folder",
    extensions: () => [],
    initialPath: "",
  },
);

const emit = defineEmits<{
  close: [];
  select: [path: string];
}>();

const loading = ref(false);
const error = ref<string | null>(null);
const current = ref<string | null>(null);
const parent = ref<string | null>(null);
const entries = ref<BrowseEntry[]>([]);
const truncated = ref(false);
const filter = ref("");
const selectedFile = ref<string | null>(null);

const visibleEntries = computed(() => filterBrowseEntries(entries.value, filter.value));
const canChoose = computed(() => (props.mode === "file" ? selectedFile.value !== null : current.value !== null));
const chooseLabel = computed(() => (props.mode === "file" ? "Choose file" : "Choose this folder"));

async function openPath(path: string | null) {
  loading.value = true;
  error.value = null;
  selectedFile.value = null;
  try {
    const res = await fetchBrowseList({
      path,
      includeFiles: props.mode === "file",
      extensions: props.mode === "file" ? props.extensions : undefined,
    });
    current.value = res.current;
    parent.value = res.parent;
    entries.value = res.entries;
    truncated.value = res.truncated;
    filter.value = "";
  } catch (e) {
    // If an initial path fell outside the allowed roots or doesn't exist yet,
    // fall back once to the roots list rather than stranding the picker.
    if (path !== null && current.value === null) {
      await openPath(null);
      return;
    }
    error.value = e instanceof Error ? e.message : String(e);
  } finally {
    loading.value = false;
  }
}

function goUp() {
  if (current.value === null) return;
  void openPath(parent.value);
}

function activate(entry: BrowseEntry) {
  if (entry.kind === "dir") {
    void openPath(entry.path);
  } else if (props.mode === "file") {
    selectedFile.value = entry.path;
  }
}

function confirmSelection() {
  if (props.mode === "file") {
    if (selectedFile.value) emit("select", selectedFile.value);
  } else if (current.value) {
    emit("select", current.value);
  }
}

onMounted(() => {
  const start = props.initialPath.trim();
  void openPath(start || null);
});
</script>

<template>
  <Dialog :title="title" size="lg" show-close @close="emit('close')">
    <div class="sfb-nav">
      <button type="button" :disabled="loading || current === null" data-testid="sfb-roots" @click="openPath(null)">Allowed folders</button>
      <button type="button" :disabled="loading || current === null" data-testid="sfb-up" @click="goUp">Up</button>
      <code class="sfb-current" data-testid="sfb-current" :title="current ?? 'Allowed folders'">{{ current ?? "Allowed folders" }}</code>
    </div>

    <div class="sfb-filter">
      <input v-model="filter" type="search" placeholder="Filter this folder…" aria-label="Filter this folder" data-testid="sfb-filter" />
    </div>

    <p v-if="error" class="error" role="alert" data-testid="sfb-error">{{ error }}</p>
    <p v-if="loading" class="hint" role="status">Loading…</p>
    <template v-else-if="!error || entries.length > 0">
      <p v-if="visibleEntries.length === 0" class="hint" data-testid="sfb-empty">
        {{ entries.length === 0 ? (current === null ? "No allowed folders are available." : "This folder is empty.") : "No items match that filter." }}
      </p>
      <ul v-else class="sfb-list" role="listbox" :aria-label="current ?? 'Allowed folders'" data-testid="sfb-list">
        <li v-for="entry in visibleEntries" :key="entry.path">
          <button
            type="button"
            class="sfb-row"
            :class="{ selected: selectedFile === entry.path }"
            :data-kind="entry.kind"
            :data-path="entry.path"
            @click="activate(entry)"
          >
            <AppIcon :name="entry.kind === 'dir' ? 'tb_folder' : 'catalog'" :size="16" class="sfb-icon" />
            <span class="sfb-name">{{ entry.name }}</span>
            <span v-if="current === null" class="sfb-root-path">{{ entry.path }}</span>
          </button>
        </li>
      </ul>
      <p v-if="truncated" class="hint">Showing the first {{ entries.length.toLocaleString("en-US") }} items.</p>
    </template>

    <template #footer>
      <button type="button" @click="emit('close')">Cancel</button>
      <button type="button" class="primary" :disabled="!canChoose || loading" data-testid="sfb-choose" @click="confirmSelection">{{ chooseLabel }}</button>
    </template>
  </Dialog>
</template>

<style scoped>
.sfb-nav {
  display: flex;
  align-items: center;
  gap: var(--sp-2);
  flex-wrap: wrap;
}
.sfb-current {
  flex: 1;
  min-width: 12rem;
  font-family: var(--font-mono);
  font-size: var(--fs-small);
  color: var(--fg-muted);
  overflow-wrap: anywhere;
}
.sfb-filter input {
  width: 100%;
}
.sfb-list {
  list-style: none;
  margin: 0;
  padding: 0;
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-field);
  max-height: min(46vh, 420px);
  overflow-y: auto;
}
.sfb-list li + li {
  border-top: 1px solid var(--border);
}
.sfb-row {
  width: 100%;
  height: auto;
  min-height: 36px;
  padding: var(--sp-2) var(--sp-4);
  border: none;
  border-radius: 0;
  background: transparent;
  display: flex;
  align-items: center;
  gap: var(--sp-3);
  text-align: left;
}
.sfb-row:hover {
  background: var(--bg-hover);
}
.sfb-row.selected {
  background: var(--bg-selected);
  color: var(--fg-on-selected);
}
.sfb-icon {
  flex-shrink: 0;
  color: var(--fg-muted);
}
.sfb-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.sfb-root-path {
  font-family: var(--font-mono);
  font-size: var(--fs-small);
  color: var(--fg-faint);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 50%;
}
</style>
