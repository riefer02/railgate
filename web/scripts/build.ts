// Build the checked-in browser assets. The Rust binaries embed these outputs
// with include_str!, so the generated files are committed and CI verifies that
// they are current with `--check`.

import { readFile, writeFile } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const here = dirname(fileURLToPath(import.meta.url));
const web = resolve(here, "..");
const banner = "/* Generated from web/src by `just js-build`; do not edit. */";

const entries = [
  {
    entry: "src/gateway/dashboard.ts",
    out: "../src/admin/http/dashboard.js",
  },
  {
    entry: "src/gateway/review.ts",
    out: "../src/admin/http/review.js",
  },
  {
    entry: "src/runtime/dashboard.ts",
    out: "../runtime/src/dashboard.js",
  },
];

const check = process.argv.includes("--check");
let stale = false;

for (const { entry, out } of entries) {
  const result = await build({
    entryPoints: [resolve(web, entry)],
    bundle: true,
    format: "iife",
    platform: "browser",
    target: ["es2020"],
    write: false,
    banner: { js: banner },
    charset: "utf8",
    legalComments: "none",
    minify: false,
    sourcemap: false,
  });

  const output = result.outputFiles?.[0]?.text;
  if (output === undefined) {
    throw new Error(`esbuild produced no output for ${entry}`);
  }

  const rendered = output.endsWith("\n") ? output : `${output}\n`;
  const outfile = resolve(web, out);

  if (check) {
    const current = await readFile(outfile, "utf8").catch(() => "");
    if (current !== rendered) {
      console.error(`${out} is out of date; run \`just js-build\`.`);
      stale = true;
    }
  } else {
    await writeFile(outfile, rendered);
    console.log(`wrote ${out}`);
  }
}

if (check) {
  if (stale) {
    process.exitCode = 1;
  } else {
    console.log("browser assets are current");
  }
}
