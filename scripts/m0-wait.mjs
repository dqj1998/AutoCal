import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { CallToolRequestSchema, ListToolsRequestSchema } from "@modelcontextprotocol/sdk/types.js";

const [mode, directory] = process.argv.slice(2);
assert.ok(directory, "private fixture directory required");
if (mode === "--worker") {
  let beats = 0;
  const beat = () => writeFileSync(join(directory, "heartbeat.json"), JSON.stringify({
    pid: process.pid, parent_pid: process.ppid, beats: ++beats,
  }));
  beat();
  const timer = setInterval(beat, 100);
  setTimeout(() => { clearInterval(timer); process.exit(0); }, 45000);
} else {
  assert.equal(mode, "--server");
  const server = new Server({ name: "autocal-controlled-wait", version: "1.0.0" },
    { capabilities: { tools: {} } });
  let child;
  let used = false;
  async function stop() {
    if (!child || child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, "exit");
    child.kill("SIGTERM");
    const timeout = setTimeout(() => child.kill("SIGKILL"), 2000);
    try { await exited; } finally { clearTimeout(timeout); }
  }
  server.setRequestHandler(ListToolsRequestSchema, () => ({ tools: [{
    name: "wait_probe",
    description: "Start the single controlled AutoCal synthetic waiting task. Call once with no arguments.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
  }] }));
  server.setRequestHandler(CallToolRequestSchema, async (request, extra) => {
    assert.equal(request.params.name, "wait_probe");
    assert.equal(Object.keys(request.params.arguments ?? {}).length, 0);
    assert.equal(used, false, "controlled tool is one-shot");
    used = true;
    extra.signal.throwIfAborted();
    child = spawn(process.execPath, [fileURLToPath(import.meta.url), "--worker", directory], {
      env: { PATH: "/usr/bin:/bin", HOME: process.env.HOME, TMPDIR: process.env.TMPDIR },
      stdio: "ignore",
    });
    const exited = once(child, "exit");
    const cancel = () => {
      writeFileSync(join(directory, "cancelled.json"), JSON.stringify({
        observed_at: Date.now(), mcp_pid: process.pid, child_pid: child.pid,
      }));
      void stop();
    };
    extra.signal.addEventListener("abort", cancel, { once: true });
    try {
      if (extra.signal.aborted) cancel();
      await exited;
      return { content: [{ type: "text", text: extra.signal.aborted ? "Cancelled" : "Wait completed" }] };
    } finally { extra.signal.removeEventListener("abort", cancel); }
  });
  let closing = false;
  const close = async () => {
    if (closing) return;
    closing = true;
    await stop();
    await server.close();
  };
  process.once("SIGTERM", () => void close());
  process.once("SIGINT", () => void close());
  process.stdin.once("end", () => void close());
  await server.connect(new StdioServerTransport());
}
