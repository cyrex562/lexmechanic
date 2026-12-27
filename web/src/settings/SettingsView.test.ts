// The Appearance section of the settings view: it shows the saved skin and
// switches it at once, without waiting for the server's profiles to load.
// And the page's one Save: what counts as unsaved, what Save sends, and the nav.

import { createApp, nextTick, type App } from "vue";
import { createMemoryHistory, createRouter } from "vue-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { SKIN_KEY } from "../library/skin";
import SettingsView from "./SettingsView.vue";

let app: App | null = null;
let host: HTMLElement | null = null;

beforeEach(() => {
  localStorage.clear();
  document.documentElement.removeAttribute("data-skin");
  // No server: every profile request fails, which must not hide the Appearance section.
  vi.stubGlobal(
    "fetch",
    vi.fn(() => Promise.reject(new Error("offline"))),
  );
});
afterEach(() => {
  app?.unmount();
  host?.remove();
  app = null;
  host = null;
  vi.unstubAllGlobals();
});

async function mount() {
  const router = createRouter({ history: createMemoryHistory(), routes: [{ path: "/", component: { template: "<div />" } }] });
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(SettingsView);
  app.use(router);
  app.mount(host);
  await nextTick();
  return host;
}

const radio = (el: HTMLElement, value: string) => el.querySelector<HTMLInputElement>(`input[data-skin-option="${value}"]`)!;

describe("Appearance", () => {
  it("offers Classic and Modern, with Classic selected by default", async () => {
    const el = await mount();
    expect(el.querySelector("#appearance-heading")!.textContent).toBe("Appearance");
    expect(radio(el, "classic").checked).toBe(true);
    expect(radio(el, "modern").checked).toBe(false);
  });

  it("switches the skin at once and remembers it", async () => {
    const el = await mount();
    radio(el, "modern").click();
    await nextTick();
    expect(document.documentElement.getAttribute("data-skin")).toBe("modern");
    expect(localStorage.getItem(SKIN_KEY)).toBe("modern");
    expect(radio(el, "modern").checked).toBe(true);

    radio(el, "classic").click();
    await nextTick();
    expect(document.documentElement.getAttribute("data-skin")).toBe("classic");
    expect(localStorage.getItem(SKIN_KEY)).toBe("classic");
  });

  it("shows a saved Modern choice when the view opens", async () => {
    localStorage.setItem(SKIN_KEY, "modern");
    const el = await mount();
    expect(radio(el, "modern").checked).toBe(true);
  });
});

/** A server that holds the profiles and records what is saved. */
function serverWithProfiles() {
  const saved: { name: string; profile: unknown }[] = [];
  const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
    const json = (body: unknown) => ({ ok: true, status: 200, statusText: "OK", json: async () => body, text: async () => JSON.stringify(body) });
    if (url.startsWith("/reader-profiles/get-all")) return json({});
    if (url.startsWith("/reader-profiles/save")) {
      saved.push(JSON.parse(String(init?.body)));
      return json(true);
    }
    if (url.startsWith("/email-account")) return json({ account: null, ok: true });
    return { ok: false, status: 503, statusText: "Service Unavailable", json: async () => ({}), text: async () => "" };
  });
  vi.stubGlobal("fetch", fetchMock);
  return { saved, fetchMock };
}

const settle = async () => {
  for (let i = 0; i < 8; i++) {
    await new Promise((r) => setTimeout(r, 0));
    await nextTick();
  }
};

describe("the one Save", () => {
  it("has no unsaved changes at first, and lists the sections after an edit", async () => {
    serverWithProfiles();
    const el = await mount();
    await settle();
    const status = () => el.querySelector('[data-testid="save-status"]')!.textContent;
    const saveBtn = () => el.querySelector<HTMLButtonElement>('[data-testid="save-all"]')!;
    expect(status()).toBe("All changes saved.");
    expect(saveBtn().disabled).toBe(true);

    const sort = el.querySelector<HTMLSelectElement>("#settings-library select")!;
    sort.value = "title";
    sort.dispatchEvent(new Event("change"));
    await nextTick();
    expect(status()).toBe("1 unsaved change: Library");
    expect(saveBtn().disabled).toBe(false);
    expect(el.querySelector('[data-nav="library"] .unsaved-dot')).not.toBeNull();
    expect(el.querySelector('[data-nav="reading"] .unsaved-dot')).toBeNull();
  });

  it("saves only the sections that changed, then says so", async () => {
    const { saved } = serverWithProfiles();
    const el = await mount();
    await settle();
    const sort = el.querySelector<HTMLSelectElement>("#settings-library select")!;
    sort.value = "title";
    sort.dispatchEvent(new Event("change"));
    const theme = el.querySelector<HTMLSelectElement>("#settings-reading select")!;
    theme.value = "sepia";
    theme.dispatchEvent(new Event("change"));
    await nextTick();
    expect(el.querySelector('[data-testid="save-status"]')!.textContent).toBe("2 unsaved changes: Library, Reading");

    el.querySelector<HTMLButtonElement>('[data-testid="save-all"]')!.click();
    await settle();
    expect(saved.map((s) => s.name).sort()).toEqual(["library-prefs", "reader-prefs"]);
    expect(el.querySelector('[data-testid="save-status"]')!.textContent).toBe("Saved Library, Reading.");
    expect(el.querySelector<HTMLButtonElement>('[data-testid="save-all"]')!.disabled).toBe(true);
  });

  it("has one Save for the page, not one per section", async () => {
    serverWithProfiles();
    const el = await mount();
    await settle();
    const labels = Array.from(el.querySelectorAll("button")).map((b) => b.textContent!.trim());
    expect(labels.filter((l) => /^Save /.test(l))).toEqual(["Save changes"]);
  });

  it("lists the sections in a nav and leaves out the ones the server does not offer", async () => {
    serverWithProfiles();
    const el = await mount();
    await settle();
    const ids = Array.from(el.querySelectorAll("[data-nav]")).map((b) => b.getAttribute("data-nav"));
    expect(ids).toEqual(["appearance", "library", "typing", "reading", "keyboard", "toolbar", "colors", "email"]);
    expect(el.querySelector("#settings-plugins")).toBeNull();
  });

  it("hides server-mutating sections and shows a notice for read-only accounts", async () => {
    const fetchMock = vi.fn(async (url: string) => {
      const json = (body: unknown) => ({ ok: true, status: 200, statusText: "OK", json: async () => body, text: async () => JSON.stringify(body) });
      if (url.startsWith("/ajax/library-info")) return json({ default_library: "default", library_map: { default: "Lib" }, user: { name: "ro", readonly: true }, can_browse_fs: false });
      if (url.startsWith("/reader-profiles/get-all")) return json({});
      if (url.startsWith("/plugins/list")) return json({ plugins: [] });
      if (url.startsWith("/email-account")) return json({ account: null, ok: true });
      return { ok: false, status: 503, statusText: "Service Unavailable", json: async () => ({}), text: async () => "" };
    });
    vi.stubGlobal("fetch", fetchMock);
    const el = await mount();
    await settle();
    expect(el.querySelector('[data-testid="settings-readonly-note"]')).not.toBeNull();
    expect(el.querySelector("#settings-auto-add")).toBeNull();
    expect(el.querySelector("#settings-email")).toBeNull();
    expect(el.querySelector("#settings-plugins")).toBeNull();
    expect(el.querySelector('[data-nav="email"]')).toBeNull();
  });

  it("enables the bottom Save changes bar for Remote access (Local network) and shows blocker when no users exist", async () => {
    serverWithProfiles();
    let users: { name: string; readonly: boolean }[] = [];
    let savedRemote: unknown = null;
    (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__ = {
      invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
        switch (cmd) {
          case "get_auto_reopen":
            return true;
          case "get_auto_add_folder":
            return null;
          case "get_remote_access":
            return {
              settings: { enabled: false, port: 8080, mode: "tailscale", trusted_host: "", listen_on: "0.0.0.0", browse_roots: [], last_error: null },
              running_port: 41234,
              listening: true,
              active: false,
              user_count: users.length,
              serve_command: "tailscale serve --bg --https=443 http://127.0.0.1:8080",
              url: null,
              library_path: "D:\\Library",
            };
          case "detect_tailscale_host":
            return null;
          case "remote_users_list":
            return users;
          case "remote_users_add": {
            const a = args as { name: string; readonly: boolean };
            users = [...users, { name: a.name, readonly: a.readonly }];
            return users;
          }
          case "save_remote_access":
            savedRemote = (args as { settings: unknown }).settings;
            return {
              settings: savedRemote,
              running_port: 8080,
              listening: true,
              active: true,
              user_count: users.length,
              serve_command: "tailscale serve --bg --https=443 http://127.0.0.1:8080",
              url: "http://<this machine's address>:8080/",
              library_path: "D:\\Library",
            };
          default:
            return null;
        }
      }),
    };
    try {
      const el = await mount();
      await settle();
      const saveBtn = () => el.querySelector<HTMLButtonElement>('[data-testid="save-all"]')!;
      expect(saveBtn().disabled).toBe(true);

      // Enable remote access + pick Local network with no users yet: bar names Remote access AND shows the blocker.
      el.querySelector<HTMLInputElement>('[data-testid="remote-enable"]')!.click();
      el.querySelector<HTMLInputElement>('[data-testid="remote-mode-lan"]')!.click();
      await settle();
      expect(el.querySelector('[data-testid="save-status"]')!.textContent).toBe("1 unsaved change: Remote access");
      expect(el.querySelector('[data-testid="save-blocker"]')!.textContent).toContain("Add a user first");
      expect(saveBtn().disabled).toBe(true);

      // Add a user -> blocker clears and Save changes becomes clickable.
      const nameInput = el.querySelector<HTMLInputElement>('[data-testid="remote-new-name"]')!;
      const pwInput = el.querySelector<HTMLInputElement>('[data-testid="remote-new-password"]')!;
      nameInput.value = "alice";
      nameInput.dispatchEvent(new Event("input", { bubbles: true }));
      pwInput.value = "secret";
      pwInput.dispatchEvent(new Event("input", { bubbles: true }));
      await nextTick();
      el.querySelector<HTMLButtonElement>('[data-testid="remote-add"]')!.click();
      await settle();

      expect(el.querySelector('[data-testid="save-blocker"]')).toBeNull();
      expect(saveBtn().disabled).toBe(false);

      saveBtn().click();
      await settle();
      expect(savedRemote).toMatchObject({ enabled: true, mode: "lan", port: 8080 });
      expect(el.querySelector('[data-testid="save-status"]')!.textContent).toBe("Saved Remote access.");
      expect(saveBtn().disabled).toBe(true);
    } finally {
      delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    }
  });
});
