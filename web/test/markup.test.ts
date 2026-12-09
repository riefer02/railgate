// @vitest-environment jsdom

import { readFile } from "node:fs/promises";
import { resolve } from "node:path";

import { JSDOM } from "jsdom";
import { describe, expect, it } from "vitest";

// `import.meta.url` is an http URL under the jsdom environment, so resolve
// from the package root instead.
const pages = {
  gateway: resolve(process.cwd(), "../src/admin/http/dashboard.html"),
  review: resolve(process.cwd(), "../src/admin/http/review.html"),
  runtime: resolve(process.cwd(), "../runtime/src/dashboard.html"),
};

const sources = {
  gateway: resolve(process.cwd(), "src/gateway/dashboard.ts"),
  review: resolve(process.cwd(), "src/gateway/review.ts"),
  runtime: resolve(process.cwd(), "src/runtime/dashboard.ts"),
};

describe("dashboard markup", () => {
  it("contains every element the scripts look up", async () => {
    for (const name of Object.keys(pages) as Array<keyof typeof pages>) {
      const html = await readFile(pages[name], "utf8");
      const source = await readFile(sources[name], "utf8");
      const dom = new JSDOM(html);
      const ids = [...source.matchAll(/byId<[^>]+>\("([^"]+)"\)/g)].flatMap(
        (match) => (match[1] ? [match[1]] : []),
      );

      // These are built with the traffic detail, not present in the shell.
      const dynamic =
        name === "gateway"
          ? new Set(["chart", "chart-empty"])
          : new Set<string>();

      for (const id of ids) {
        if (dynamic.has(id)) continue;
        expect(
          dom.window.document.getElementById(id),
          `${name}: #${id}`,
        ).not.toBeNull();
      }
    }
  });

  it("serves every compiled page from an external script", async () => {
    for (const [name, path] of Object.entries(pages)) {
      const html = await readFile(path, "utf8");
      const dom = new JSDOM(html);

      expect(
        dom.window.document.querySelectorAll("script:not([src])"),
        `${name} has an inline script`,
      ).toHaveLength(0);

      expect(
        dom.window.document.querySelector("script[src]"),
        `${name} has no external script`,
      ).not.toBeNull();
    }
  });
});
