// A tiny static server for the Playwright suite. API responses are fulfilled
// by Playwright routes, so this only serves the shells and generated assets
// with the same security headers the real listeners use.

import {
  createServer,
  type IncomingMessage,
  type ServerResponse,
} from "node:http";
import { readFile } from "node:fs/promises";
import { extname, join } from "node:path";
import { fileURLToPath } from "node:url";

const gateway = fileURLToPath(new URL("../../src/admin/http", import.meta.url));
const runtime = fileURLToPath(new URL("../../runtime/src", import.meta.url));
const port = Number(process.env.PORT || 4173);

const csp =
  "default-src 'none'; script-src 'self'; connect-src 'self'; " +
  "style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'; " +
  "form-action 'none'; base-uri 'none'";

const contentTypes: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
};

const files = new Map([
  ["/dashboard", { root: gateway, file: "dashboard.html" }],
  ["/dashboard.js", { root: gateway, file: "dashboard.js" }],
  ["/quality/review", { root: gateway, file: "review.html" }],
  ["/quality/review.js", { root: gateway, file: "review.js" }],
  ["/runtime/dashboard", { root: runtime, file: "dashboard.html" }],
  ["/runtime/dashboard.js", { root: runtime, file: "dashboard.js" }],
]);

async function handle(
  request: IncomingMessage,
  response: ServerResponse,
): Promise<void> {
  const url = new URL(request.url || "/", `http://127.0.0.1:${port}`);
  const asset = files.get(url.pathname);

  if (!asset) {
    response.writeHead(404, { "content-type": "text/plain; charset=utf-8" });
    response.end("not found");
    return;
  }

  try {
    const body = await readFile(join(asset.root, asset.file));
    response.writeHead(200, {
      "content-type":
        contentTypes[extname(asset.file)] || "application/octet-stream",
      "content-security-policy": csp,
      "cache-control": "no-store",
      "x-content-type-options": "nosniff",
    });
    response.end(body);
  } catch {
    response.writeHead(500, { "content-type": "text/plain; charset=utf-8" });
    response.end("could not read asset");
  }
}

const server = createServer((request, response) => {
  void handle(request, response);
});

server.listen(port, "127.0.0.1", () => {
  console.log(`admin test server on http://127.0.0.1:${port}`);
});
