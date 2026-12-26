import { describe, expect, it } from "vitest";
import { buildBrowseListUrl, filterBrowseEntries, type BrowseEntry } from "./browseFs";

describe("browseFs helpers", () => {
  it("builds /fs/list URLs for roots, folders, and filtered files", () => {
    expect(buildBrowseListUrl()).toBe("/fs/list");
    expect(buildBrowseListUrl({ path: "  " })).toBe("/fs/list");
    expect(buildBrowseListUrl({ path: "D:\\Books" })).toBe("/fs/list?path=D%3A%5CBooks");
    expect(buildBrowseListUrl({ path: "/srv/plugins", includeFiles: true, extensions: [".ZIP", "tar"] })).toBe("/fs/list?path=%2Fsrv%2Fplugins&files=1&ext=zip%2Ctar");
  });

  it("filters entries case-insensitively by name", () => {
    const entries: BrowseEntry[] = [
      { name: "Alpha", path: "/a", kind: "dir" },
      { name: "Beta", path: "/b", kind: "dir" },
      { name: "plugin.zip", path: "/plugin.zip", kind: "file" },
    ];
    expect(filterBrowseEntries(entries, "")).toHaveLength(3);
    expect(filterBrowseEntries(entries, "  bet ").map((e) => e.name)).toEqual(["Beta"]);
    expect(filterBrowseEntries(entries, ".ZIP").map((e) => e.name)).toEqual(["plugin.zip"]);
  });
});
