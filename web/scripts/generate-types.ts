// Generate the TypeScript wire types from the repository's OpenAPI contract.
// Rust owns the runtime's API; this file must never be edited by hand. The
// `--check` mode is used by the gate so the checked-in types cannot drift.

import { readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import openapiTS, { astToString } from "openapi-typescript";

const root = resolve(import.meta.dirname, "..");
const schema = resolve(root, "../schemas/job-api.v1.yaml");
const outfile = resolve(root, "src/generated/job-api.ts");

const ast = await openapiTS(pathToFileURL(schema));
const contents = astToString(ast);

if (process.argv.includes("--check")) {
  const current = await readFile(outfile, "utf8").catch(() => "");
  if (current !== contents) {
    console.error(
      "src/generated/job-api.ts is out of date; run `just js-types`.",
    );
    process.exitCode = 1;
  } else {
    console.log("job-api.ts is current");
  }
} else {
  await writeFile(outfile, contents);
  console.log(`wrote ${outfile}`);
}
