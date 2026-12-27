<script setup lang="ts">
// The "Remote access" section of Settings (desktop app only): let other devices
// sign in to this library over Tailscale (recommended) or the local network.
//
// Turning it on restarts the app's bundled server with a fixed port, a trusted
// host name and login required; the window comes back to this page. This page
// never runs `tailscale serve`: it shows the command for the owner to run.

import { computed, onMounted, ref, watch } from "vue";
import {
  addRemoteUser, detectTailscaleHost, enableBlocker, getRemoteAccess, listRemoteUsers, pickBrowseRootFolder, remoteUrl, removeRemoteUser, saveRemoteAccess, serveCommand,
  setRemoteUserPassword, setRemoteUserReadonly, statusLine, type RemoteAccessSettings, type RemoteAccessStatus, type RemoteUser,
} from "./remoteAccess";

const emit = defineEmits<{ "state-change": [state: { dirty: boolean; blocker: string | null }] }>();

const status = ref<RemoteAccessStatus | null>(null);
const form = ref<RemoteAccessSettings>({ enabled: false, port: 8080, mode: "tailscale", trusted_host: "", listen_on: "0.0.0.0", browse_roots: [], last_error: null });
const baseline = ref<string | null>(null);
const users = ref<RemoteUser[]>([]);
const newRoot = ref("");
const error = ref<string | null>(null);
const note = ref<string | null>(null);
const busy = ref(false);
const detecting = ref(false);
const copied = ref(false);

const newName = ref("");
const newPassword = ref("");
const newReadonly = ref(false);
const passwordFor = ref<string | null>(null);
const passwordValue = ref("");

const blocker = computed(() => enableBlocker(form.value, users.value.length));
const command = computed(() => serveCommand(form.value.port));
const url = computed(() => remoteUrl(form.value));
const line = computed(() => statusLine(status.value));
const snapshot = () => JSON.stringify({ ...form.value, last_error: null });
const dirty = computed(() => baseline.value !== null && snapshot() !== baseline.value);

watch(
  [dirty, blocker],
  ([isDirty, block]) => emit("state-change", { dirty: isDirty, blocker: block }),
  { immediate: true },
);

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

async function load() {
  try {
    status.value = await getRemoteAccess();
    form.value = { ...status.value.settings, browse_roots: [...(status.value.settings.browse_roots ?? [])] };
    users.value = await listRemoteUsers();
    if (!form.value.trusted_host && form.value.mode === "tailscale") await detect(true);
    baseline.value = snapshot();
  } catch (e) {
    error.value = message(e);
  }
}

async function discard() {
  error.value = null;
  note.value = null;
  await load();
}

function addRootPath(raw: string) {
  const trimmed = raw.trim();
  if (!trimmed) return;
  if (!form.value.browse_roots.some((r) => r.toLowerCase() === trimmed.toLowerCase())) {
    form.value.browse_roots = [...form.value.browse_roots, trimmed];
  }
}

function addTypedRoot() {
  addRootPath(newRoot.value);
  newRoot.value = "";
}

async function pickBrowseRoot() {
  error.value = null;
  try {
    const picked = await pickBrowseRootFolder();
    if (picked) addRootPath(picked);
  } catch (e) {
    error.value = message(e);
  }
}

function removeBrowseRoot(index: number) {
  form.value.browse_roots = form.value.browse_roots.filter((_, i) => i !== index);
}

async function detect(quiet = false) {
  detecting.value = true;
  try {
    const name = await detectTailscaleHost();
    if (name) form.value.trusted_host = name;
    else if (!quiet) note.value = "Could not read this computer's Tailscale name. Is Tailscale installed and signed in? You can type it in.";
  } catch (e) {
    if (!quiet) error.value = message(e);
  } finally {
    detecting.value = false;
  }
}

async function apply(): Promise<boolean> {
  if (blocker.value) {
    error.value = blocker.value;
    return false;
  }
  error.value = null;
  note.value = null;
  busy.value = true;
  try {
    status.value = await saveRemoteAccess(form.value);
    baseline.value = snapshot();
    note.value = "Restarting the server with these settings…";
    return true;
  } catch (e) {
    error.value = message(e);
    return false;
  } finally {
    busy.value = false;
  }
}

defineExpose({ apply, discard, dirty, blocker });

async function copyCommand() {
  try {
    await navigator.clipboard.writeText(command.value);
    copied.value = true;
    setTimeout(() => (copied.value = false), 2000);
  } catch {
    note.value = "Could not reach the clipboard: select the command and copy it.";
  }
}

async function guarded(action: () => Promise<void>) {
  error.value = null;
  busy.value = true;
  try {
    await action();
  } catch (e) {
    error.value = message(e);
  } finally {
    busy.value = false;
  }
}

const addUser = () =>
  guarded(async () => {
    users.value = await addRemoteUser(newName.value.trim(), newPassword.value, newReadonly.value);
    newName.value = "";
    newPassword.value = "";
    newReadonly.value = false;
  });
const removeUser = (name: string) =>
  guarded(async () => {
    users.value = await removeRemoteUser(name);
  });
const toggleReadonly = (u: RemoteUser) =>
  guarded(async () => {
    users.value = await setRemoteUserReadonly(u.name, !u.readonly);
  });
const savePassword = (name: string) =>
  guarded(async () => {
    await setRemoteUserPassword(name, passwordValue.value);
    passwordFor.value = null;
    passwordValue.value = "";
    note.value = `Password changed for ${name}. They are signed out everywhere.`;
  });

onMounted(load);
</script>

<template>
  <div class="remote-access" data-testid="remote-access">
    <p class="hint">
      Reach this library from your phone or another computer. Nothing is opened to the internet: with Tailscale, only your own devices can
      connect, and every one of them still signs in with a user name and password.
    </p>
    <p v-if="form.last_error" class="error" data-testid="remote-last-error">Remote access was turned off because the server could not start with it: {{ form.last_error }}</p>

    <label class="field checkbox">
      <input v-model="form.enabled" type="checkbox" data-testid="remote-enable" />
      Enable remote access
    </label>

    <fieldset class="remote-fields" :disabled="busy">
      <label class="field">
        Port
        <input v-model.number="form.port" type="number" min="1024" max="65535" data-testid="remote-port" />
        <span class="hint">Fixed, so the address stays the same between launches.</span>
      </label>

      <fieldset class="remote-mode">
        <legend>Mode</legend>
        <label class="field checkbox"><input v-model="form.mode" type="radio" value="tailscale" data-testid="remote-mode-tailscale" /> Tailscale (recommended)</label>
        <label class="field checkbox"><input v-model="form.mode" type="radio" value="lan" data-testid="remote-mode-lan" /> Local network</label>
      </fieldset>

      <template v-if="form.mode === 'tailscale'">
        <label class="field">
          This computer's Tailscale name
          <span class="remote-host-row">
            <input v-model="form.trusted_host" type="text" placeholder="box.tailnet.ts.net" autocomplete="off" spellcheck="false" data-testid="remote-host" />
            <button type="button" :disabled="detecting" data-testid="remote-detect" @click="detect(false)">{{ detecting ? "Looking…" : "Detect" }}</button>
          </span>
        </label>
        <div v-if="form.trusted_host.trim()" class="remote-serve" data-testid="remote-serve">
          <p class="hint">Run this once in a terminal to publish the library on your tailnet. This app does not run it for you.</p>
          <p class="remote-command">
            <code data-testid="remote-command">{{ command }}</code>
            <button type="button" data-testid="remote-copy" @click="copyCommand">{{ copied ? "Copied" : "Copy" }}</button>
          </p>
          <p class="hint">
            Then open <code data-testid="remote-url">{{ url }}</code> on a device signed in to the same tailnet.
          </p>
        </div>
      </template>
      <template v-else>
        <p class="warning" data-testid="remote-lan-warning" role="note">
          Local network mode is plain HTTP. Anyone on the network can read what is sent, passwords included. Use it only on a network you trust, or choose Tailscale.
        </p>
        <p class="hint">
          Other devices open <code>{{ url }}</code> (use this computer's address). The server listens on every network interface; use your firewall to limit which ones.
        </p>
      </template>

      <div class="remote-browse-roots" data-testid="remote-browse-roots">
        <h4>Allowed folders for remote browsing</h4>
        <p class="hint">
          Remote browsers can browse inside the library folder opened in this desktop app (and any additional folders listed below) when using Add folder, Export a copy, Save to disk, or installing a plugin. Read-only accounts can never browse folders.
        </p>
        <p v-if="status?.library_path" class="hint" data-testid="remote-library-root">
          Opened library (included automatically): <code>{{ status.library_path }}</code>
        </p>
        <p v-if="form.browse_roots.length === 0" class="hint" data-testid="remote-no-roots">No additional folders configured — remote browsing uses the opened library folder.</p>
        <ul v-else class="remote-roots-list" data-testid="remote-roots-list">
          <li v-for="(root, idx) in form.browse_roots" :key="root" :data-root="root">
            <code class="remote-root-path">{{ root }}</code>
            <button type="button" data-testid="remote-root-remove" @click="removeBrowseRoot(idx)">Remove</button>
          </li>
        </ul>
        <div class="remote-root-add">
          <button type="button" data-testid="remote-root-pick" @click="pickBrowseRoot">Add folder…</button>
          <input v-model="newRoot" type="text" placeholder="e.g. D:\Books\Inbox" spellcheck="false" data-testid="remote-root-input" @keydown.enter.prevent="addTypedRoot" />
          <button type="button" :disabled="!newRoot.trim()" data-testid="remote-root-add" @click="addTypedRoot">Add</button>
        </div>
      </div>
    </fieldset>

    <h4>Users</h4>
    <p class="hint">These accounts are for remote devices only. This computer's own window never asks you to sign in. A read-only user can look at the library but not change it.</p>
    <p v-if="users.length === 0" class="hint" data-testid="remote-no-users">No users yet. Add one to turn remote access on.</p>
    <ul v-else class="remote-users" data-testid="remote-users">
      <li v-for="u in users" :key="u.name" :data-user="u.name">
        <span class="remote-user-name">{{ u.name }}</span>
        <label class="field checkbox"><input type="checkbox" :checked="u.readonly" :disabled="busy" data-testid="remote-user-readonly" @change="toggleReadonly(u)" /> Read-only</label>
        <template v-if="passwordFor === u.name">
          <input v-model="passwordValue" type="password" autocomplete="new-password" placeholder="New password" data-testid="remote-user-newpw" />
          <button type="button" :disabled="busy || !passwordValue" data-testid="remote-user-savepw" @click="savePassword(u.name)">Save</button>
          <button type="button" @click="passwordFor = null">Cancel</button>
        </template>
        <template v-else>
          <button type="button" :disabled="busy" data-testid="remote-user-passwd" @click="((passwordFor = u.name), (passwordValue = ''))">Change password</button>
          <button type="button" :disabled="busy" data-testid="remote-user-remove" @click="removeUser(u.name)">Remove</button>
        </template>
      </li>
    </ul>
    <form class="remote-add-user" @submit.prevent="addUser">
      <h5>Add a user</h5>
      <input v-model="newName" type="text" placeholder="User name" autocomplete="off" autocapitalize="none" data-testid="remote-new-name" />
      <input v-model="newPassword" type="password" placeholder="Password" autocomplete="new-password" data-testid="remote-new-password" />
      <label class="field checkbox"><input v-model="newReadonly" type="checkbox" data-testid="remote-new-readonly" /> Read-only</label>
      <button type="submit" :disabled="busy || !newName.trim() || !newPassword" data-testid="remote-add">Add user</button>
    </form>

    <p class="status" role="status" data-testid="remote-status">{{ line }}</p>
    <p v-if="blocker" class="warning" role="alert" data-testid="remote-blocker">{{ blocker }}</p>
    <div class="plugin-actions">
      <button type="button" class="primary" :disabled="busy || blocker !== null" data-testid="remote-apply" @click="apply">{{ busy ? "Working…" : "Apply and restart server" }}</button>
    </div>
    <p v-if="note" class="saved" role="status">{{ note }}</p>
    <p v-if="error" class="error" role="alert" data-testid="remote-error">{{ error }}</p>
  </div>
</template>

<style scoped>
.remote-fields {
  border: none;
  padding: 0;
  margin: var(--sp-3) 0;
  display: grid;
  gap: var(--sp-3);
}
.remote-mode {
  border: none;
  padding: 0;
}
.remote-host-row,
.remote-command {
  display: flex;
  gap: var(--sp-2);
  align-items: center;
}
.remote-host-row input {
  flex: 1;
  min-width: 0;
}
.remote-command code {
  user-select: all;
  overflow-wrap: anywhere;
}
.warning {
  padding: var(--sp-2) var(--sp-3);
  border: 1px solid var(--warning);
  color: var(--warning);
}
.remote-users {
  list-style: none;
  padding: 0;
  margin: 0 0 var(--sp-3);
  display: grid;
  gap: var(--sp-2);
}
.remote-users li {
  display: flex;
  gap: var(--sp-3);
  align-items: center;
  flex-wrap: wrap;
}
.remote-user-name {
  min-width: 10ch;
  font-weight: 600;
}
.remote-add-user {
  display: flex;
  gap: var(--sp-2);
  align-items: center;
  flex-wrap: wrap;
}
.remote-add-user h5 {
  margin: 0;
  flex-basis: 100%;
}
.remote-browse-roots {
  display: grid;
  gap: var(--sp-2);
}
.remote-browse-roots h4 {
  margin: 0;
}
.remote-roots-list {
  list-style: none;
  padding: 0;
  margin: 0;
  display: grid;
  gap: var(--sp-2);
}
.remote-roots-list li {
  display: flex;
  gap: var(--sp-2);
  align-items: center;
  flex-wrap: wrap;
}
.remote-root-path {
  flex: 1;
  min-width: 0;
  overflow-wrap: anywhere;
}
.remote-root-add {
  display: flex;
  gap: var(--sp-2);
  align-items: center;
  flex-wrap: wrap;
}
.remote-root-add input {
  flex: 1;
  min-width: 14rem;
}
</style>
