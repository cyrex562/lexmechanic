import { createApp, nextTick, type App } from "vue";
import { afterEach, describe, expect, it, vi } from "vitest";
import ServerFolderBrowser from "./ServerFolderBrowser.vue";
import type { BrowseListResult } from "../library/browseFs";

const api = vi.hoisted(() => ({ fetchBrowseList: vi.fn() }));
vi.mock("../library/browseFs", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../library/browseFs")>()),
  fetchBrowseList: api.fetchBrowseList,
}));

let app: App | null = null;
let host: HTMLElement | null = null;

afterEach(() => {
  app?.unmount();
  host?.remove();
  app = null;
  host = null;
  api.fetchBrowseList.mockReset();
});

async function settle() {
  for (let i = 0; i < 4; i++) {
    await new Promise((r) => setTimeout(r, 0));
    await nextTick();
  }
}

async function mount(props: Record<string, unknown> = {}) {
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(ServerFolderBrowser, props);
  app.mount(host);
  await settle();
}

describe("ServerFolderBrowser", () => {
  it("lists roots, navigates into subfolders, steps up, and chooses the open folder", async () => {
    const pages: Record<string, BrowseListResult> = {
      "": { current: null, parent: null, entries: [{ name: "Books", path: "D:\\Books", kind: "dir" }], truncated: false },
      "D:\\Books": { current: "D:\\Books", parent: null, entries: [{ name: "Inbox", path: "D:\\Books\\Inbox", kind: "dir" }], truncated: false },
      "D:\\Books\\Inbox": { current: "D:\\Books\\Inbox", parent: "D:\\Books", entries: [], truncated: false },
    };
    api.fetchBrowseList.mockImplementation(async (opts: { path?: string | null }) => pages[opts.path ?? ""]);

    const selected = vi.fn();
    await mount({ onSelect: selected });

    const choose = () => document.body.querySelector<HTMLButtonElement>("[data-testid=sfb-choose]")!;
    // At the roots list no folder is open yet.
    expect(choose().disabled).toBe(true);

    // Tap root -> opens D:\Books.
    document.body.querySelector<HTMLButtonElement>("[data-path='D:\\\\Books']")!.click();
    await settle();
    expect(document.body.querySelector("[data-testid=sfb-current]")!.textContent).toBe("D:\\Books");
    expect(choose().disabled).toBe(false);

    // Tap subfolder -> opens D:\Books\Inbox.
    document.body.querySelector<HTMLButtonElement>("[data-path='D:\\\\Books\\\\Inbox']")!.click();
    await settle();
    expect(document.body.querySelector("[data-testid=sfb-current]")!.textContent).toBe("D:\\Books\\Inbox");

    // Step Up -> returns to D:\Books.
    document.body.querySelector<HTMLButtonElement>("[data-testid=sfb-up]")!.click();
    await settle();
    expect(document.body.querySelector("[data-testid=sfb-current]")!.textContent).toBe("D:\\Books");

    // Choose this folder emits D:\Books.
    choose().click();
    await settle();
    expect(selected).toHaveBeenCalledWith("D:\\Books");
  });

  it("supports file selection mode filtered by extension", async () => {
    api.fetchBrowseList.mockResolvedValue({
      current: "/srv/plugins",
      parent: null,
      entries: [
        { name: "sub", path: "/srv/plugins/sub", kind: "dir" },
        { name: "my-plugin.zip", path: "/srv/plugins/my-plugin.zip", kind: "file" },
      ],
      truncated: false,
    } satisfies BrowseListResult);

    const selected = vi.fn();
    await mount({ mode: "file", extensions: ["zip"], initialPath: "/srv/plugins", onSelect: selected });
    expect(api.fetchBrowseList).toHaveBeenCalledWith({ path: "/srv/plugins", includeFiles: true, extensions: ["zip"] });

    const choose = () => document.body.querySelector<HTMLButtonElement>("[data-testid=sfb-choose]")!;
    expect(choose().disabled).toBe(true);

    document.body.querySelector<HTMLButtonElement>("[data-path='/srv/plugins/my-plugin.zip']")!.click();
    await settle();
    expect(choose().disabled).toBe(false);
    choose().click();
    await settle();
    expect(selected).toHaveBeenCalledWith("/srv/plugins/my-plugin.zip");
  });

  it("keeps the current folder list visible when opening a subfolder fails", async () => {
    api.fetchBrowseList
      .mockResolvedValueOnce({
        current: "D:\\Books",
        parent: null,
        entries: [
          { name: "Locked", path: "D:\\Books\\Locked", kind: "dir" },
          { name: "Open", path: "D:\\Books\\Open", kind: "dir" },
        ],
        truncated: false,
      } satisfies BrowseListResult)
      .mockRejectedValueOnce(new Error("Could not read folder: Access is denied"));

    await mount({ initialPath: "D:\\Books" });
    document.body.querySelector<HTMLButtonElement>("[data-path='D:\\\\Books\\\\Locked']")!.click();
    await settle();
    expect(document.body.querySelector("[data-testid=sfb-error]")!.textContent).toContain("Access is denied");
    expect(document.body.querySelector("[data-path='D:\\\\Books\\\\Open']")).not.toBeNull();
  });
});
