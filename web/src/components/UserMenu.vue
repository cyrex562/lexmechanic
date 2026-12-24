<script setup lang="ts">
// Who is signed in, with "Sign out": shown in the status bar when the server asks
// for a login (a remote device). The desktop app has no login, so it never gets a
// user and this is not rendered there.

import { onBeforeUnmount, ref } from "vue";
import { signOut, type SignedInUser } from "../library/api";
import AppIcon from "./AppIcon.vue";

defineProps<{ user: SignedInUser }>();

const open = ref(false);
const busy = ref(false);
const root = ref<HTMLElement | null>(null);

function onDocumentClick(e: MouseEvent) {
  if (root.value && !root.value.contains(e.target as Node)) close();
}
function toggle() {
  open.value = !open.value;
  if (open.value) document.addEventListener("click", onDocumentClick, true);
  else document.removeEventListener("click", onDocumentClick, true);
}
function close() {
  open.value = false;
  document.removeEventListener("click", onDocumentClick, true);
}
async function doSignOut() {
  busy.value = true;
  await signOut();
}
onBeforeUnmount(() => document.removeEventListener("click", onDocumentClick, true));
</script>

<template>
  <span ref="root" class="user-menu" data-testid="user-menu" @keydown.esc="close">
    <button type="button" class="user-menu-button" :aria-expanded="open" aria-haspopup="menu" :title="`Signed in as ${user.name}`" data-testid="user-menu-button" @click="toggle">
      <AppIcon name="user_profile" :size="14" />
      <span class="user-menu-name">{{ user.name }}</span>
      <span v-if="user.readonly" class="user-menu-flag" title="This account can look but not change anything">read-only</span>
    </button>
    <span v-if="open" class="user-menu-popup" role="menu">
      <span class="user-menu-who">Signed in as <strong>{{ user.name }}</strong></span>
      <button type="button" role="menuitem" :disabled="busy" data-testid="sign-out" @click="doSignOut">{{ busy ? "Signing out…" : "Sign out" }}</button>
    </span>
  </span>
</template>

<style scoped>
.user-menu {
  position: relative;
  display: inline-flex;
}
.user-menu-button {
  display: inline-flex;
  align-items: center;
  gap: 0.35em;
  padding: 0.1em 0.5em;
  font-size: var(--fs-body);
  max-width: 24ch;
}
.user-menu-name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.user-menu-flag {
  opacity: 0.75;
  font-size: var(--fs-small);
}
.user-menu-popup {
  position: absolute;
  right: 0;
  bottom: 100%;
  min-width: 14em;
  display: flex;
  flex-direction: column;
  gap: var(--sp-2);
  padding: var(--sp-3);
  background: var(--bg-raised);
  border: 1px solid var(--border-strong);
  z-index: 20;
}
.user-menu-who {
  color: var(--fg-muted);
}
</style>
