import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import test from "node:test";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";

test("the controlled MCP fixture cancels its known child and stops its heartbeat", async () => {
  const directory = mkdtempSync(join(process.cwd(), ".autocal-interrupt-test-"));
  const client = new Client({ name: "test", version: "1" });
  let worker;
  try {
    await client.connect(new StdioClientTransport({
      command: process.execPath, args: [join(process.cwd(), "scripts", "m0-wait.mjs"), "--server", directory],
      env: { PATH: "/usr/bin:/bin", HOME: directory, TMPDIR: directory }, stderr: "pipe",
    }));
    const controller = new AbortController();
    const result = client.callTool({ name: "wait_probe", arguments: {} }, undefined,
      { signal: controller.signal }).catch((error) => error);
    const deadline = Date.now() + 10000;
    while (!existsSync(join(directory, "heartbeat.json"))) {
      assert.ok(Date.now() < deadline, "controlled child did not start");
      await sleep(50);
    }
    worker = JSON.parse(readFileSync(join(directory, "heartbeat.json"), "utf8"));
    process.kill(worker.pid, 0);
    controller.abort();
    assert.ok(await result instanceof Error);
    while (true) {
      try { process.kill(worker.pid, 0); }
      catch (error) { assert.equal(error.code, "ESRCH"); break; }
      assert.ok(Date.now() < deadline, "controlled child did not stop");
      await sleep(50);
    }
    assert.equal(JSON.parse(readFileSync(join(directory, "cancelled.json"), "utf8")).child_pid, worker.pid);
    const before = readFileSync(join(directory, "heartbeat.json"), "utf8");
    await sleep(200);
    assert.equal(readFileSync(join(directory, "heartbeat.json"), "utf8"), before);
  } finally {
    await client.close();
    rmSync(directory, { recursive: true });
  }
});
