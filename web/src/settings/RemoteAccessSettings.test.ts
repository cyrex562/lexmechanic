// The desktop app's "Remote access" settings: the switch, port, mode, trusted host,
// the command to copy, and the users.

import { createApp, nextTick, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import RemoteAccessSettings from "./RemoteAccessSettings.vue";
import { enableBlocker, remoteUrl, serveCommand, statusLine, type RemoteAccessSettings as Settings, type RemoteAccessStatus, type RemoteUser } from "./remoteAccess";

const OFF: Settings = { enabled: false, port: 8080, mode: "tailscale", trusted_host: "", listen_on: "0.0.0.0", browse_roots: [], last_error: null };

function statusFor(settings: Settings, extra: Partial<RemoteAccessStatus> = {}): RemoteAccessStatus {
  return { settings, running_port: 41234, listening: true, active: false, user_count: 0, serve_command: serveCommand(settings.port), url: remoteUrl(settings), library_path: "D:\\Library", ...extra };
}

let app: App | null = null;
let host: HTMLElement | null = null;
let users: RemoteUser[];
let calls: { cmd: string; args?: Record<string, unknown> }[];
let tailscaleName: string | null;
let stored: Settings;

beforeEach(() => {
  users = [];
  calls = [];
  tailscaleName = null;
  stored = { ...OFF };
  (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__ = {
    invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
      calls.push({ cmd, args });
      switch (cmd) {
        case "get_remote_access":
          return statusFor(stored, { user_count: users.length });
        case "detect_tailscale_host":
          return tailscaleName;
        case "remote_users_list":
          return users;
        case "remote_users_add": {
          const a = args as { name: string; readonly: boolean };
          users = [...users, { name: a.name, readonly: a.readonly }];
          return users;
        }
        case "remote_users_remove":
          users = users.filter((u) => u.name !== (args as { name: string }).name);
          return users;
        case "remote_users_set_readonly": {
          const a = args as { name: string; readonly: boolean };
          users = users.map((u) => (u.name === a.name ? { ...u, readonly: a.readonly } : u));
          return users;
        }
        case "remote_users_set_password":
          return undefined;
        case "save_remote_access":
          stored = (args as { settings: Settings }).settings;
          return statusFor(stored, { user_count: users.length });
        case "pick_folder":
          return "D:\\Books\\Inbox";
      }
      throw new Error(`unexpected command ${cmd}`);
    }),
  };
});
afterEach(() => {
  app?.unmount();
  host?.remove();
  app = null;
  host = null;
  delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.unstubAllGlobals();
});

async function settle() {
  for (let i = 0; i < 6; i++) {
    await new Promise((r) => setTimeout(r, 0));
    await nextTick();
  }
}
async function mount() {
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(RemoteAccessSettings);
  app.mount(host);
  await settle();
  return host;
}
const q = (el: HTMLElement, id: string) => el.querySelector(`[data-testid=${id}]`) as HTMLInputElement | HTMLButtonElement;
async function type(el: HTMLInputElement, value: string) {
  el.value = value;
  el.dispatchEvent(new Event("input", { bubbles: true }));
  await nextTick();
}
async function click(el: HTMLElement) {
  el.click();
  await settle();
}
const sent = (cmd: string) => calls.filter((c) => c.cmd === cmd);

describe("the settings section", () => {
  it("starts off, on Tailscale, port 8080, and says remote access is off", async () => {
    const el = await mount();
    expect((q(el, "remote-enable") as HTMLInputElement).checked).toBe(false);
    expect((q(el, "remote-port") as HTMLInputElement).value).toBe("8080");
    expect((q(el, "remote-mode-tailscale") as HTMLInputElement).checked).toBe(true);
    expect(q(el, "remote-status").textContent).toContain("off");
  });

  it("prefills the Tailscale name from the app and shows the command to copy, never running it", async () => {
    tailscaleName = "box.tail1234.ts.net";
    const el = await mount();
    expect((q(el, "remote-host") as HTMLInputElement).value).toBe("box.tail1234.ts.net");
    expect(q(el, "remote-command").textContent).toBe("tailscale serve --bg --https=443 http://127.0.0.1:8080");
    expect(q(el, "remote-url").textContent).toBe("https://box.tail1234.ts.net/");
    // The command follows the port.
    await type(q(el, "remote-port") as HTMLInputElement, "9090");
    expect(q(el, "remote-command").textContent).toContain("127.0.0.1:9090");
    // Nothing but reads and the user's own button presses went to the app.
    expect(calls.map((c) => c.cmd)).not.toContain("save_remote_access");
  });

  it("leaves the name to be typed when Tailscale is not there, and says so on Detect", async () => {
    const el = await mount();
    expect((q(el, "remote-host") as HTMLInputElement).value).toBe("");
    expect(el.querySelector("[data-testid=remote-serve]")).toBeNull();
    await click(q(el, "remote-detect"));
    expect(el.textContent).toContain("Could not read this computer's Tailscale name");
  });

  it("copies the command", async () => {
    tailscaleName = "box.tail1234.ts.net";
    const writeText = vi.fn(async () => undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    const el = await mount();
    await click(q(el, "remote-copy"));
    expect(writeText).toHaveBeenCalledWith("tailscale serve --bg --https=443 http://127.0.0.1:8080");
  });

  it("refuses to apply with no users, and points at Add a user", async () => {
    tailscaleName = "box.tail1234.ts.net";
    const el = await mount();
    await click(q(el, "remote-enable"));
    expect((q(el, "remote-apply") as HTMLButtonElement).disabled).toBe(true);
    expect(q(el, "remote-blocker").textContent).toContain("Add a user first");
    expect(el.textContent).toContain("Add a user");
  });

  it("applies once there is a user and a name, sending what was chosen", async () => {
    tailscaleName = "box.tail1234.ts.net";
    const el = await mount();
    await type(q(el, "remote-new-name") as HTMLInputElement, "alice");
    await type(q(el, "remote-new-password") as HTMLInputElement, "hunter2");
    await click(q(el, "remote-add"));
    expect(sent("remote_users_add")[0].args).toEqual({ name: "alice", password: "hunter2", readonly: false });
    expect(el.querySelector("[data-user=alice]")).not.toBeNull();
    // The password box is cleared once it has been sent.
    expect((q(el, "remote-new-password") as HTMLInputElement).value).toBe("");

    await click(q(el, "remote-enable"));
    expect(el.querySelector("[data-testid=remote-blocker]")).toBeNull();
    await click(q(el, "remote-apply"));
    expect(sent("save_remote_access")[0].args).toEqual({ settings: { enabled: true, port: 8080, mode: "tailscale", trusted_host: "box.tail1234.ts.net", listen_on: "0.0.0.0", browse_roots: [], last_error: null } });
    expect(el.textContent).toContain("Restarting the server");
  });

  it("manages allowed folders for remote browsing and saves them on Apply", async () => {
    tailscaleName = "box.tail1234.ts.net";
    users = [{ name: "alice", readonly: false }];
    const el = await mount();
    expect(q(el, "remote-library-root").textContent).toContain("D:\\Library");
    expect(q(el, "remote-no-roots")).not.toBeNull();

    // Pick via native dialog.
    await click(q(el, "remote-root-pick"));
    expect(sent("pick_folder")).toHaveLength(1);
    expect(el.textContent).toContain("D:\\Books\\Inbox");

    // Add another typed path and remove the first.
    await type(q(el, "remote-root-input") as HTMLInputElement, "E:\\Exports");
    await click(q(el, "remote-root-add"));
    expect(el.querySelectorAll("[data-testid=remote-roots-list] li")).toHaveLength(2);

    await click(el.querySelector("[data-root='D:\\\\Books\\\\Inbox'] [data-testid=remote-root-remove]") as HTMLElement);
    expect(el.querySelectorAll("[data-testid=remote-roots-list] li")).toHaveLength(1);

    await click(q(el, "remote-enable"));
    await click(q(el, "remote-apply"));
    expect(sent("save_remote_access")[0].args).toEqual({
      settings: { enabled: true, port: 8080, mode: "tailscale", trusted_host: "box.tail1234.ts.net", listen_on: "0.0.0.0", browse_roots: ["E:\\Exports"], last_error: null },
    });
  });

  it("warns that Local network mode is plain HTTP and asks for no Tailscale name there", async () => {
    users = [{ name: "alice", readonly: false }];
    const el = await mount();
    expect(el.querySelector("[data-testid=remote-lan-warning]")).toBeNull();
    await click(q(el, "remote-mode-lan"));
    expect(q(el, "remote-lan-warning").textContent).toContain("plain HTTP");
    expect(el.querySelector("[data-testid=remote-host]")).toBeNull();
    await click(q(el, "remote-enable"));
    expect((q(el, "remote-apply") as HTMLButtonElement).disabled).toBe(false);
  });

  it("manages users: read-only, password, remove", async () => {
    users = [{ name: "alice", readonly: false }, { name: "bob", readonly: true }];
    const el = await mount();
    const row = (name: string) => el.querySelector(`[data-user=${name}]`) as HTMLElement;
    await click(row("alice").querySelector("[data-testid=remote-user-readonly]") as HTMLElement);
    expect(sent("remote_users_set_readonly")[0].args).toEqual({ name: "alice", readonly: true });

    await click(row("bob").querySelector("[data-testid=remote-user-passwd]") as HTMLElement);
    await type(row("bob").querySelector("[data-testid=remote-user-newpw]") as HTMLInputElement, "new-secret");
    await click(row("bob").querySelector("[data-testid=remote-user-savepw]") as HTMLElement);
    expect(sent("remote_users_set_password")[0].args).toEqual({ name: "bob", password: "new-secret" });
    expect(el.textContent).toContain("signed out everywhere");

    await click(row("bob").querySelector("[data-testid=remote-user-remove]") as HTMLElement);
    expect(el.querySelector("[data-user=bob]")).toBeNull();
  });

  it("shows why the last attempt failed", async () => {
    stored = { ...OFF, last_error: "port 8080 is not available on 127.0.0.1" };
    const el = await mount();
    expect(q(el, "remote-last-error").textContent).toContain("port 8080 is not available");
  });

  it("shows an error from the app instead of swallowing it", async () => {
    const el = await mount();
    (window as unknown as { __TAURI_INTERNALS__: { invoke: (c: string) => Promise<unknown> } }).__TAURI_INTERNALS__.invoke = async (c: string) => {
      if (c === "remote_users_add") throw "The username alice already exists";
      return c === "remote_users_list" ? [] : null;
    };
    await type(q(el, "remote-new-name") as HTMLInputElement, "alice");
    await type(q(el, "remote-new-password") as HTMLInputElement, "x");
    await click(q(el, "remote-add"));
    expect(q(el, "remote-error").textContent).toContain("already exists");
  });
});

describe("the helpers", () => {
  it("builds the command and the address", () => {
    expect(serveCommand(8080)).toBe("tailscale serve --bg --https=443 http://127.0.0.1:8080");
    expect(remoteUrl({ mode: "tailscale", trusted_host: "box.ts.net", port: 8080 })).toBe("https://box.ts.net/");
    expect(remoteUrl({ mode: "tailscale", trusted_host: "", port: 8080 })).toBeNull();
    expect(remoteUrl({ mode: "lan", trusted_host: "", port: 9000 })).toBe("http://<this machine's address>:9000/");
  });

  it("explains what blocks enabling", () => {
    const on = { ...OFF, enabled: true, trusted_host: "box.ts.net" };
    expect(enableBlocker(OFF, 0)).toBeNull();
    expect(enableBlocker(on, 0)).toContain("Add a user");
    expect(enableBlocker({ ...on, trusted_host: "" }, 1)).toContain("Tailscale name");
    expect(enableBlocker({ ...on, port: 80 }, 1)).toContain("port");
    expect(enableBlocker(on, 1)).toBeNull();
  });

  it("says whether the server is listening and the trusted host is set", () => {
    const on = { ...OFF, enabled: true, trusted_host: "box.ts.net" };
    expect(statusLine(statusFor(on, { active: true, listening: true }))).toBe("Server listening on port 8080. Trusted host: box.ts.net.");
    expect(statusLine(statusFor({ ...on, trusted_host: "" }, { active: true, listening: true }))).toContain("Trusted host not set");
    expect(statusLine(statusFor(on, { active: false }))).toContain("has not restarted");
    expect(statusLine(statusFor(on, { running_port: null }))).toContain("not running");
    expect(statusLine(null)).toBe("");
  });
});
