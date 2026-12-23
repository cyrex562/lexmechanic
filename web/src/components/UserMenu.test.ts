// The status bar's user menu: who is signed in, and "Sign out".

import { createApp, nextTick, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import UserMenu from "./UserMenu.vue";
import { parseSignedInUser } from "../library/api";

let app: App | null = null;
let host: HTMLElement | null = null;

beforeEach(() => {
  vi.stubGlobal("fetch", vi.fn(async () => ({ ok: true, status: 200 })));
});
afterEach(() => {
  app?.unmount();
  host?.remove();
  app = null;
  host = null;
  vi.unstubAllGlobals();
});

function mount(user: { name: string; readonly: boolean }) {
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(UserMenu, { user });
  app.mount(host);
  return host;
}

describe("UserMenu", () => {
  it("names the signed-in user and keeps the menu closed until asked", () => {
    const el = mount({ name: "alice", readonly: false });
    expect(el.querySelector("[data-testid=user-menu-button]")!.textContent).toContain("alice");
    expect(el.querySelector("[data-testid=sign-out]")).toBeNull();
    expect(el.textContent).not.toContain("read-only");
  });

  it("marks a read-only account", () => {
    const el = mount({ name: "ro", readonly: true });
    expect(el.textContent).toContain("read-only");
  });

  it("opens, and closes again on Escape", async () => {
    const el = mount({ name: "alice", readonly: false });
    (el.querySelector("[data-testid=user-menu-button]") as HTMLElement).click();
    await nextTick();
    expect(el.querySelector("[data-testid=sign-out]")).not.toBeNull();
    el.querySelector("[data-testid=user-menu]")!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await nextTick();
    expect(el.querySelector("[data-testid=sign-out]")).toBeNull();
  });

  it("signs out with a POST to /logout and lands on the login page", async () => {
    const assign = vi.fn();
    vi.stubGlobal("location", { assign });
    const el = mount({ name: "alice", readonly: false });
    (el.querySelector("[data-testid=user-menu-button]") as HTMLElement).click();
    await nextTick();
    (el.querySelector("[data-testid=sign-out]") as HTMLElement).click();
    await new Promise((r) => setTimeout(r, 0));
    const fetchMock = fetch as unknown as ReturnType<typeof vi.fn>;
    expect(fetchMock).toHaveBeenCalledWith("/logout", expect.objectContaining({ method: "POST" }));
    expect(assign).toHaveBeenCalledWith("/login");
  });
});

describe("parseSignedInUser", () => {
  it("reads the field library-info reports", () => {
    expect(parseSignedInUser({ name: "alice", readonly: false })).toEqual({ name: "alice", readonly: false });
    expect(parseSignedInUser({ name: "ro", readonly: true })).toEqual({ name: "ro", readonly: true });
  });

  it("is null when there is no login (the desktop app) or the shape is wrong", () => {
    expect(parseSignedInUser(null)).toBeNull();
    expect(parseSignedInUser(undefined)).toBeNull();
    expect(parseSignedInUser({ name: "" })).toBeNull();
    expect(parseSignedInUser("alice")).toBeNull();
  });
});
