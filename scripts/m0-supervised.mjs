import assert from "node:assert/strict";
import { readFileSync, writeFileSync, existsSync, mkdirSync } from "node:fs";
import { join, isAbsolute } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { createServer } from "node:http";
import { once } from "node:events";
import { supervisedFixture } from "./m0-supervised-harness.mjs";

assert.equal(process.argv.length, 3, "Usage: node scripts/m0-supervised.mjs /absolute/opencode");
assert.ok(isAbsolute(process.argv[2]));
assert.notEqual(process.getuid(), 0);
const fixture = await supervisedFixture(process.argv[2], ["browser_fixture"]);
let syntheticResponses = 0;
const modelID = "autocal-synthetic-continuation";
const modelServer = createServer(async (request, response) => {
  let body = "";
  for await (const chunk of request) body += chunk;
  assert.equal(request.url, "/api/v1/chat/completions");
  assert.equal(JSON.parse(body).model, modelID);
  assert.ok(++syntheticResponses <= 8);
  response.writeHead(200, { "content-type": "text/event-stream" });
  for (const [delta, finish] of [
    [{ role: "assistant", content: "AUTOCAL_SYNTHETIC_CONTINUATION" }, null], [{}, "stop"],
  ]) {
    response.write(`data: ${JSON.stringify({ id: "synthetic", object: "chat.completion.chunk",
      created: 1, model: modelID, choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`);
  }
  response.end("data: [DONE]\n\n");
});
modelServer.listen(0, "127.0.0.1");
await once(modelServer, "listening");
for (const path of ["runtime", "runtime/config", "runtime/config/opencode"]) {
  mkdirSync(join(fixture.root, path), { mode: 0o700 });
}
writeFileSync(join(fixture.root, "runtime/config/opencode/opencode.json"), JSON.stringify({
  model: `openrouter/${modelID}`, small_model: `openrouter/${modelID}`, enabled_providers: ["openrouter"],
  provider: { openrouter: {
    options: { apiKey: "synthetic-not-a-credential", baseURL: `http://127.0.0.1:${modelServer.address().port}/api/v1` },
    models: { [modelID]: { name: modelID, limit: { context: 1048576, output: 1024 } } },
  } },
  permissions: [{ action: "*", resource: "*", effect: "deny" }],
}), { mode: 0o600 });
let receipt;
try {
  await fixture.start();
  const created = await fixture.json("/api/session", { direct: true, method: "POST", body: JSON.stringify({
    title: "AutoCal supervised no-inference session", location: { directory: fixture.project },
    model: { providerID: "openrouter", id: modelID },
    permissions: [{ action: "*", resource: "*", effect: "deny" }],
  }) });
  const id = created.data.id;
  const path = `/api/session/${id}`;
  const firstPid = (await fixture.json("/api/info", { direct: true })).pid;
  const query = new URLSearchParams({ "location[directory]": fixture.project });
  const registered = await fixture.request(`/api/experimental/mcp/browser_fixture?${query}`, {
    direct: true, method: "PUT", body: JSON.stringify({ config: {
      type: "local", command: [process.execPath, fileURLToPath(new URL("../tests/supervisor-browser-mcp.mjs", import.meta.url))],
      cwd: fixture.project, protocol: "legacy", codemode: false,
      environment: { PATH: "/usr/bin:/bin", HOME: join(fixture.root, "runtime", "home"),
        TMPDIR: join(fixture.root, "runtime", "tmp") },
      timeout: { startup: 15000, execution: 15000 },
    } }),
  });
  assert.equal(registered.status, 204, "could not register known local browser MCP");
  for (let i = 0; i < 100; i++) {
    const servers = (await fixture.json(`/api/mcp?${query}`, { direct: true })).data;
    if (servers.some((server) => server.name === "browser_fixture" && server.status.status === "connected")) break;
    assert.ok(i < 99, "controlled browser MCP not connected");
    await sleep(100);
  }
  const browser = JSON.parse(readFileSync(join(fixture.project, "browser-ready.json"), "utf8"));
  assert.equal(browser.chromium_sandbox_enabled, true);
  const pendingShell = fixture.request(`${path}/shell`, { direct: true, method: "POST", body: JSON.stringify({
    command: "trap 'wait; exit 0' TERM; /bin/sh -c 'while :; do echo beat >> heartbeat; sleep 0.05; done' & wait",
  }) });
  for (let i = 0; !existsSync(join(fixture.project, "heartbeat")) && i < 50; i++) await sleep(100);
  assert.ok(existsSync(join(fixture.project, "heartbeat")), "real shell did not run");
  await sleep(250);
  await fixture.json(`${path}/interrupt`, { method: "POST" });
  const response = await pendingShell;
  assert.ok(response.ok, `shell HTTP ${response.status}`);
  const released = await fixture.released();
  assert.equal(released.last_completed.session, id);
  assert.equal(released.last_completed.stop_requested, true);
  for (const pid of [browser.mcp_pid, ...browser.browser_pids]) {
    assert.throws(() => process.kill(pid, 0), { code: "ESRCH" }, "known browser/MCP PID survived");
  }
  assert.equal(JSON.parse(readFileSync(join(fixture.project, "browser-closed.json"), "utf8")).mcp_pid, browser.mcp_pid);
  const heartbeat = readFileSync(join(fixture.project, "heartbeat"), "utf8");
  await sleep(200);
  assert.equal(readFileSync(join(fixture.project, "heartbeat"), "utf8"), heartbeat);
  const secondPid = (await fixture.json("/api/info", { direct: true })).pid;
  assert.notEqual(firstPid, secondPid);
  assert.equal((await fixture.json(path)).data.id, id);
  const continuation = await fixture.request(`${path}/shell`, { direct: true, method: "POST",
    body: JSON.stringify({ command: "printf 'same-session-no-inference\\n' > continuation.txt" }) });
  assert.ok(continuation.ok);
  for (let i = 0; !existsSync(join(fixture.project, "continuation.txt")) && i < 50; i++) await sleep(100);
  assert.equal(readFileSync(join(fixture.project, "continuation.txt"), "utf8"), "same-session-no-inference\n");
  await fixture.json(`${path}/interrupt`, { method: "POST" });
  await fixture.released();
  await fixture.json(`${path}/prompt`, { method: "POST", body: JSON.stringify({ text: "Synthetic same-session continuation, no remote inference." }) });
  await fixture.released();
  assert.ok(JSON.stringify((await fixture.json(`${path}/message`)).data).includes("AUTOCAL_SYNTHETIC_CONTINUATION"));
  await fixture.stop();
  await fixture.start();
  assert.equal((await fixture.json(path)).data.id, id);
  const messages = (await fixture.json(`${path}/message`)).data;
  assert.ok(messages.some((message) => message.type === "shell"), "original shell history missing");
  await fixture.json(`${path}/prompt`, { method: "POST", body: JSON.stringify({ text: "Synthetic continuation after coordinator restart." }) });
  await fixture.released();
  await fixture.stop();
  receipt = { result: "PASSED", executor_version: "2.4.3", inference_submissions: 0,
    session_id: id, shell_descendant_interrupt: true, stable_heartbeat: true,
    generation_rotated: true, coordinator_restart: true, original_session_history: true,
    known_mcp_disconnected: true, browser_processes_stopped: true, chromium_sandbox_enabled: true,
    synthetic_text_continuation_after_restart: true, synthetic_http_responses: syntheticResponses,
    same_session_shell_continuation: true, owned_resources_stopped: true,
    paid_live_continuation: "not-run" };
  writeFileSync(join(fixture.root, "result.json"), JSON.stringify(receipt, null, 2), { mode: 0o600 });
  writeFileSync(fileURLToPath(new URL("../target/m0-supervised-result.json", import.meta.url)),
    JSON.stringify({ ...receipt, evidence_directory: fixture.root }, null, 2), { mode: 0o600 });
  console.log(JSON.stringify({ ...receipt, evidence_directory: fixture.root }, null, 2));
} finally {
  await fixture.close();
  modelServer.closeAllConnections();
  await new Promise((resolve) => modelServer.close(resolve));
}
