import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, writeFileSync, realpathSync, unlinkSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { createServer } from "node:net";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";

async function port() {
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const value = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  return value;
}

export async function supervisedFixture(executable, mcpServers = []) {
  const target = fileURLToPath(new URL("../target/", import.meta.url));
  mkdirSync(target, { recursive: true });
  const root = realpathSync(mkdtempSync(join(target, "supervised-")));
  const project = join(root, "project");
  mkdirSync(project);
  assert.equal(spawnSync("/usr/bin/git", ["init", "--quiet", project]).status, 0);
  const gatewayPort = await port();
  const executorPort = await port();
  const password = randomBytes(32).toString("hex");
  const token = randomBytes(32).toString("hex");
  const config = {
    execution_mode: "trusted-account", listen: `127.0.0.1:${gatewayPort}`, token,
    state_directory: join(root, "gate"),
    projects: { demo: { directory: project, executor_url: `http://127.0.0.1:${executorPort}`,
      executor_password: password, supervisor: { executable, runtime_directory: join(root, "runtime"), mcp_servers: mcpServers } } },
  };
  const path = join(root, "coordinator.json");
  writeFileSync(path, JSON.stringify(config), { mode: 0o600 });
  const binary = fileURLToPath(new URL("../target/debug/autocal", import.meta.url));
  let child;
  let diagnostics = "";
  async function request(route, { direct = false, ...options } = {}) {
    return fetch(`http://127.0.0.1:${direct ? executorPort : gatewayPort}${route}`, {
      ...options, redirect: "error", signal: AbortSignal.timeout(20_000),
      headers: { "content-type": "application/json", "x-autocal-project": "demo",
        authorization: direct ? `Basic ${Buffer.from(`opencode:${password}`).toString("base64")}` : `Bearer ${token}` },
    });
  }
  async function json(route, options) {
    const response = await request(route, options);
    assert.ok(response.ok, `${route}: HTTP ${response.status}: ${await response.clone().text()}\n${diagnostics}`);
    return response.json();
  }
  async function ready() {
    for (let attempt = 0; attempt < 150; attempt++) {
      assert.equal(child.exitCode, null, diagnostics);
      assert.equal(child.signalCode, null, diagnostics);
      try {
        const response = await request("/autocal/readiness");
        if (response.ok) {
          assert.equal((await response.json()).protocol, "autocal-m0-supervised-v1");
          return;
        }
      } catch (error) {
        if (error.cause?.code !== "ECONNREFUSED" && error.name !== "TimeoutError") throw error;
      }
      await sleep(100);
    }
    throw new Error(`supervised readiness timeout: ${diagnostics}`);
  }
  async function start(expectFailure = false) {
    diagnostics = "";
    child = spawn(binary, ["m0", "coordinator", path], { stdio: ["ignore", "pipe", "pipe"] });
    child.stdout.resume();
    child.stderr.on("data", (chunk) => { diagnostics = (diagnostics + chunk.toString()).slice(-4000); });
    await once(child, "spawn");
    if (expectFailure) {
      await once(child, "exit");
      assert.notEqual(child.exitCode, 0, "unknown generation was unexpectedly restarted");
      return;
    }
    await ready();
  }
  async function crash() {
    const exited = once(child, "exit");
    child.kill("SIGKILL");
    await exited;
  }
  function journal() {
    const database = new DatabaseSync(join(root, "gate", "gate.sqlite"), { readOnly: true });
    try {
      return {
        generations: database.prepare("SELECT phase, quiescent, run_id FROM supervisor_generations ORDER BY rowid").all(),
        leases: database.prepare("SELECT count(*) AS count FROM repository_leases").get().count,
      };
    } finally { database.close(); }
  }
  async function stop() {
    if (!child || child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, "exit");
    child.kill("SIGTERM");
    const timeout = setTimeout(() => child.kill("SIGKILL"), 25_000);
    try { await exited; } finally { clearTimeout(timeout); }
    assert.equal(child.exitCode, 0, `coordinator shutdown failed: ${diagnostics}`);
    const database = new DatabaseSync(join(root, "gate", "gate.sqlite"), { readOnly: true });
    try {
      const generations = database.prepare("SELECT phase, pid, identities FROM supervisor_generations").all();
      assert.ok(generations.length > 0 && generations.every((generation) => generation.phase === "STOPPED"),
        `shutdown lacked durable owned stop evidence: ${diagnostics}`);
      const live = spawnSync("/bin/ps", ["-axo", "pid=,pgid="], { encoding: "utf8" });
      assert.equal(live.status, 0);
      const processes = live.stdout.trim().split("\n").map((line) => line.trim().split(/\s+/).map(Number));
      for (const generation of generations) {
        const known = JSON.parse(generation.identities);
        assert.ok(processes.every(([pid, group]) => !Object.hasOwn(known, pid) && group !== generation.pid),
          "recorded owned PID/group survives; preserve evidence");
      }
    } finally { database.close(); }
  }
  async function released() {
    for (let attempt = 0; attempt < 150; attempt++) {
      const state = await json("/autocal/repository");
      if (!state.blocked) { await ready(); return state; }
      await sleep(100);
    }
    throw new Error(`release timeout: ${diagnostics}`);
  }
  async function close() {
    await stop();
    unlinkSync(path);
  }
  return { root, project, start, stop, close, crash, journal, request, json, ready, released };
}
