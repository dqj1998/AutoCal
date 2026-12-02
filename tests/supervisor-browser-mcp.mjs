// Controlled local MCP fixture: start a sandboxed browser without any model request.
import assert from "node:assert/strict";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";
import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { ListToolsRequestSchema } from "@modelcontextprotocol/sdk/types.js";

assert.notEqual(process.getuid(), 0);
process.env.PLAYWRIGHT_BROWSERS_PATH = fileURLToPath(new URL("../target/m0-browsers/", import.meta.url));
const { chromium } = await import("playwright");
const browser = await chromium.launch({ headless: true, chromiumSandbox: true });
const page = await browser.newPage({ viewport: { width: 640, height: 480 } });
await page.setContent("<h1>AutoCal supervised browser, no inference</h1>");
assert.match(await page.textContent("h1"), /no inference/);
await page.screenshot({ path: join(process.cwd(), "supervised-browser.png") });
const processes = spawnSync("/bin/ps", ["-axo", "pid=,ppid=,command="], { encoding: "utf8" });
assert.equal(processes.status, 0);
const children = processes.stdout.split("\n").filter((line) => {
  const fields = line.trim().split(/\s+/);
  return Number(fields[1]) === process.pid && /chrome|chromium/i.test(line);
});
assert.ok(children.length > 0);
assert.ok(children.every((line) => !line.includes("--no-sandbox")));
writeFileSync(join(process.cwd(), "browser-ready.json"), JSON.stringify({
  mcp_pid: process.pid, browser_pids: children.map((line) => Number(line.trim().split(/\s+/)[0])),
  chromium_sandbox_enabled: true,
}));
const server = new Server({ name: "autocal-owned-browser-fixture", version: "1.0.0" },
  { capabilities: { tools: {} } });
server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: [] }));
let closing = false;
async function close() {
  if (closing) return;
  closing = true;
  await browser.close();
  writeFileSync(join(process.cwd(), "browser-closed.json"), JSON.stringify({ mcp_pid: process.pid }));
  await server.close();
  process.exit(0);
}
process.on("SIGTERM", () => { void close(); });
process.stdin.on("end", () => { void close(); });
await server.connect(new StdioServerTransport());
