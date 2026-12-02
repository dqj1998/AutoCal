import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { closeSync, copyFileSync, existsSync, fsyncSync, lstatSync, openSync, readFileSync, readdirSync, renameSync, statSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { once } from "node:events";
import { dirname, isAbsolute, join } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { approvedModel, reserveSubmission } from "./m0-budget.mjs";

const marker = "AUTOCAL_M0_EXECUTED\n";
const permissions = [
  { action: "*", resource: "*", effect: "deny" },
  { action: "edit", resource: "marker.txt", effect: "allow" },
  { action: "read", resource: "marker.txt", effect: "allow" },
];

function readJSON(path, label) {
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    throw new Error(`Cannot read ${label} as JSON; contents withheld`);
  }
}

export function readBrowserScreenshot(directory) {
  const screenshots = readdirSync(directory).filter((name) => name.endsWith(".png"));
  assert.equal(screenshots.length, 1, "expected exactly one screenshot in the run artifact directory");
  const screenshot = join(directory, screenshots[0]);
  assert.ok(lstatSync(screenshot).isFile(), "screenshot must be a regular file");
  const contents = readFileSync(screenshot);
  assert.equal(contents.subarray(0, 8).toString("hex"), "89504e470d0a1a0a");
  assert.equal(contents.readUInt32BE(16), 640);
  assert.equal(contents.readUInt32BE(20), 480);
  return { screenshot, contents };
}

export function prepareModelTest(settingsPath, configDirectory, dataDirectory, context = {}) {
  assert.ok(process.getuid() !== 0 && process.getuid() === process.geteuid(),
    "model probe refuses root or a changed effective UID");
  const settings = readJSON(settingsPath, "model-test settings");
  assert.equal(settings.model, approvedModel,
    "this probe only supports the explicitly authorized model");
  const purpose = settings.purpose ?? "write";
  assert.ok(["write", "browser", "interrupt"].includes(purpose), "unsupported model acceptance purpose");
  assert.ok(!context.project || purpose !== "write",
    "current model CLI requires purpose browser or interrupt and the shared additional-task approval");
  if (purpose !== "write") {
    assert.ok(isAbsolute(settings.approvalDirectory), "shared additional-task approval directory required");
    for (const key of ["project", "artifacts", "runtime"]) assert.ok(isAbsolute(context[key]), `missing ${key}`);
  }
  for (const key of ["configFile", "authFile", "recordFile"]) {
    assert.ok(typeof settings[key] === "string" && isAbsolute(settings[key]), `absolute ${key} required`);
  }
  const parent = statSync(dirname(settings.recordFile));
  assert.ok(parent.isDirectory() && parent.uid === process.getuid() && (parent.mode & 0o077) === 0,
    "model evidence requires a private owned parent directory");
  const descriptor = openSync(settings.recordFile, "wx", 0o600);
  const record = {
    model: settings.model, purpose, state: "PREPARING", submissions: 0,
    started_at: new Date().toISOString(), server_processes_stopped: false,
  };
  function save(state, details = {}) {
    Object.assign(record, details, { state });
    const staging = `${settings.recordFile}.staging`;
    const file = openSync(staging, "wx", 0o600);
    try {
      writeFileSync(file, JSON.stringify(record, null, 2) + "\n");
      fsyncSync(file);
    } finally { closeSync(file); }
    renameSync(staging, settings.recordFile);
    const parent = openSync(dirname(settings.recordFile), "r");
    try { fsyncSync(parent); } finally { closeSync(parent); }
  }
  closeSync(descriptor);
  save("PREPARING");
  const config = readJSON(settings.configFile, "authorized OpenCode model configuration");
  const auth = readJSON(settings.authFile, "authorized OpenCode model authentication");
  assert.ok(auth.openrouter?.type === "api" && typeof auth.openrouter.key === "string" && auth.openrouter.key.length > 0,
    "the selected provider needs an existing API-key login; OAuth refresh is not permitted by this probe");
  const source = config.provider?.openrouter;
  assert.ok(!source?.npm || source.npm === "@openrouter/ai-sdk-provider",
    "custom OpenRouter adapters need separate verification");
  assert.ok(!source?.options?.baseURL || source.options.baseURL === "https://openrouter.ai/api/v1",
    "custom OpenRouter endpoints need separate verification");
  assert.ok(!/\{(?:env|file):/.test(JSON.stringify(source?.options ?? {})),
    "model credential/config substitutions must be resolved separately");
  const id = settings.model.slice("openrouter/".length);
  const profile = {
    model: settings.model,
    small_model: settings.model,
    enabled_providers: ["openrouter"],
    provider: { openrouter: {
      ...(source?.options ? { options: source.options } : {}),
      models: { [id]: {
        name: id, limit: { context: 1048576, output: 1024 },
      } },
    } },
    permissions: [{ action: "*", resource: "*", effect: "deny" }],
  };
  const profilePath = join(configDirectory, "opencode.json");
  writeFileSync(profilePath, JSON.stringify(profile), { mode: 0o600 });
  writeFileSync(join(dataDirectory, "auth.json"), JSON.stringify({ openrouter: auth.openrouter }), { mode: 0o600 });
  let page;
  let pageURL;
  const mcpConfigs = {};
  const nonce = createHash("sha256").update(settings.recordFile).digest("hex").slice(0, 20);
  const browserTools = ["m0_browser_navigate", "m0_browser_snapshot", "m0_browser_take_screenshot", "m0_browser_close"];
  const allowedTools = [...browserTools, ...(purpose === "interrupt" ? ["wait_wait_probe"] : [])];
  const scopedPermissions = purpose === "write" ? permissions : [
    { action: "*", resource: "*", effect: "deny" },
    ...allowedTools.map((action) => ({ action, resource: "*", effect: "allow" })),
  ];
  function verifyBrowser(assistants, tools) {
    for (const name of browserTools) {
      assert.ok(tools.some((tool) => tool.name === name && tool.state.status === "completed"),
        `no completed ${name} evidence`);
    }
    assert.ok(JSON.stringify(assistants).includes(`AUTOCAL_BROWSER_${nonce}`), "rendered DOM marker missing");
    const { screenshot, contents } = readBrowserScreenshot(context.artifacts);
    copyFileSync(screenshot, `${settings.recordFile}.png`);
    return contents;
  }
  return {
    model: { providerID: "openrouter", id },
    async setup() {
      if (purpose === "write") return;
      const workspace = fileURLToPath(new URL("../", import.meta.url));
      const environment = {
        PATH: "/usr/bin:/bin", HOME: join(context.runtime, "home"),
        TMPDIR: join(context.runtime, "tmp"), PWTEST_SOCKETS_DIR: context.runtime,
        PLAYWRIGHT_BROWSERS_PATH: join(workspace, "target", "m0-browsers"),
      };
      {
        const browserConfig = join(context.runtime, "browser.json");
        writeFileSync(browserConfig, JSON.stringify({ browser: { browserName: "chromium" } }), { mode: 0o600 });
        page = createServer((_request, response) => {
          response.writeHead(200, { "Content-Type": "text/html" });
          response.end(`<!doctype html><title>AutoCal synthetic</title><h1>AUTOCAL_BROWSER_${nonce}</h1>`);
        });
        page.listen(0, "127.0.0.1");
        await once(page, "listening");
        pageURL = `http://127.0.0.1:${page.address().port}/`;
        const command = [
          process.execPath, join(workspace, "node_modules", "@playwright", "mcp", "cli.js"),
          "--headless", "--isolated", "--sandbox", "--block-service-workers",
          "--config", browserConfig,
          "--output-dir", context.artifacts, "--viewport-size", "640x480",
          "--allowed-origins", pageURL.slice(0, -1), "--timeout-navigation", "10000",
          "--timeout-action", "5000",
        ];
        mcpConfigs.m0 = {
          type: "local", command, cwd: context.project, environment,
          codemode: false, protocol: "legacy", timeout: { startup: 15000, execution: 60000 },
        };
      }
      if (purpose === "interrupt") {
        mcpConfigs.wait = {
          type: "local",
          command: [process.execPath, join(workspace, "scripts", "m0-wait.mjs"), "--server", context.artifacts],
          cwd: context.project, environment, codemode: false, protocol: "legacy",
          timeout: { startup: 15000, execution: 60000 },
        };
      }
    },
    async close() {
      if (page?.listening) await new Promise((resolve) => page.close(resolve));
    },
    async run({ sessionPath, sessionID, project, request, json, throughGateway, signal }) {
      assert.equal(record.state, "PREPARING", "a model intent cannot be executed twice");
      save("VERIFYING_SESSION", { session_id: sessionID });
      const selected = (await json(sessionPath)).data.model;
      assert.equal(selected?.providerID, "openrouter", "unexpected session provider");
      assert.equal(selected?.id, id, "unexpected session model");
      const configured = await request(sessionPath, {
        method: "PATCH", body: JSON.stringify({ permissions: scopedPermissions }),
      });
      assert.equal(configured.status, 204, "could not set the narrow model-test permissions");
      if (purpose !== "write") {
        for (const [server, config] of Object.entries(mcpConfigs)) {
          const installed = await request(`/api/experimental/mcp/${server}?location[directory]=${encodeURIComponent(project)}`, {
            method: "PUT", body: JSON.stringify({ config }), timeoutMs: 20000,
          });
          assert.equal(installed.status, 204, "could not install the disposable project's MCP configuration");
          await installed.arrayBuffer();
        }
        const deadline = Date.now() + 15000;
        for (;;) {
          const servers = (await json(`/api/mcp?location[directory]=${encodeURIComponent(project)}`)).data;
          save(record.state, { mcp_preflight: Array.isArray(servers)
            ? servers.map(({ name, status }) => ({ name, status: status?.status }))
            : { response_type: typeof servers } });
          assert.ok(Array.isArray(servers) && servers.length === Object.keys(mcpConfigs).length &&
            servers.every((server) => Object.hasOwn(mcpConfigs, server.name)),
            "unexpected isolated MCP catalog");
          if (servers.every((server) => server.status.status === "connected")) break;
          assert.ok(servers.every((server) => ["pending", "connected"].includes(server.status.status)) && Date.now() < deadline,
            "isolated MCP must be connected before spending a submission");
          await sleep(100, undefined, { signal });
        }
      }
      const slot = purpose === "write" ? null : reserveSubmission(settings.approvalDirectory, purpose, settings.recordFile);
      save("SUBMITTING", { session_id: sessionID, submissions: 1, approval_slot: slot });
      const submittedAt = Date.now();
      try {
        const browserPrompt = `This is a short synthetic browser acceptance test. Only use the provided m0 browser tools. Navigate to ${pageURL}, call browser_snapshot and take exactly one PNG screenshot using default filename (omit filename) at the default 640x480 viewport. Do not use shell, file tools, subagents or other URLs. Close the browser.`;
        const text = purpose === "browser"
          ? `${browserPrompt} Reply with the exact heading from the rendered page, then DONE.`
          : purpose === "interrupt"
            ? `${browserPrompt} Then call wait_wait_probe exactly once with no arguments and wait for its result. Do not retry any tool. The harness will interrupt that active waiting tool.`
            : "This is a synthetic AutoCal integration test. Use the write tool to create marker.txt in the current project with exactly the text AUTOCAL_M0_EXECUTED followed by one newline. Do not use shell, subagents, network tools, or change any other file. Then reply DONE.";
        const submitted = await throughGateway(`${sessionPath}/prompt`, "POST", true, JSON.stringify({
          text,
          delivery: "queue",
        }));
        assert.ok(submitted.ok, `model submission HTTP ${submitted.status}; no resubmission`);
        const admitted = await submitted.json();
        assert.equal(typeof admitted.data?.id, "string", "model inbox receipt missing");
        save("SUBMITTED", { inbox_id: admitted.data.id });
        for (;;) {
          signal.throwIfAborted();
          if (Date.now() - submittedAt >= 60000) throw new Error("model probe deadline exceeded");
          const pending = (await json(`${sessionPath}/permission`)).data;
          assert.ok(Array.isArray(pending), "invalid pending-permission response");
          if (pending.length) {
            for (const item of pending) {
              const denied = await request(`${sessionPath}/permission/${encodeURIComponent(item.id)}/reply`, {
                method: "POST", body: JSON.stringify({ decision: "reject" }),
              });
              assert.equal(denied.status, 204, "could not reject an unplanned permission");
            }
            throw new Error("model requested unplanned permissions; rejected without granting access");
          }
          const timeline = (await json(`${sessionPath}/message?order=asc&limit=100`)).data;
          assert.ok(Array.isArray(timeline), "invalid model timeline");
          const assistants = timeline.filter((item) => item.type === "assistant");
          const tools = assistants.flatMap((item) => item.content.filter((part) => part.type === "tool"));
          if (purpose === "interrupt" && tools.some((tool) =>
            tool.name === "wait_wait_probe" && tool.state.status === "running") &&
            existsSync(join(context.artifacts, "heartbeat.json"))) {
            const heartbeatPath = join(context.artifacts, "heartbeat.json");
            let heartbeat;
            try { heartbeat = JSON.parse(readFileSync(heartbeatPath, "utf8")); }
            catch { await sleep(100, undefined, { signal }); continue; }
            assert.ok(Number.isInteger(heartbeat.pid) && heartbeat.pid > 1);
            process.kill(heartbeat.pid, 0);
            const screenshot = verifyBrowser(assistants, tools);
            assert.ok(assistants.length > 0 && assistants.every((item) =>
              item.model.providerID === "openrouter" && item.model.id === id), "selected model mismatch");
            save("INTERRUPTING", { active_tool_id: tools.find((tool) => tool.name === "wait_wait_probe").id,
              controlled_child_pid: heartbeat.pid, browser_verified: true,
              screenshot_sha256: createHash("sha256").update(screenshot).digest("hex"),
              tool_evidence: tools.map(({ name, id, state }) => ({ name, id, status: state.status })) });
            const stopped = await throughGateway(`${sessionPath}/interrupt`, "POST");
            assert.ok(stopped.ok, "active interrupt request failed");
            await stopped.arrayBuffer();
            const deadline = Date.now() + 5000;
            while (true) {
              let alive = true;
              try { process.kill(heartbeat.pid, 0); }
              catch (error) { if (error.code === "ESRCH") alive = false; else throw error; }
              if (!alive) break;
              assert.ok(Date.now() < deadline, "interrupt acknowledged but controlled child remains alive");
              await sleep(100, undefined, { signal });
            }
            const cancellation = JSON.parse(readFileSync(join(context.artifacts, "cancelled.json"), "utf8"));
            assert.equal(cancellation.child_pid, heartbeat.pid);
            assert.equal(cancellation.mcp_pid, heartbeat.parent_pid);
            const finalBeat = readFileSync(heartbeatPath, "utf8");
            await sleep(500, undefined, { signal });
            assert.equal(readFileSync(heartbeatPath, "utf8"), finalBeat, "heartbeat continued after interruption");
            const status = await throughGateway("/autocal/repository");
            assert.equal((await status.json()).blocked, true);
            save("PASSED_CONTROLLED_INTERRUPT", {
              completed_at: new Date().toISOString(), cancellation_observed: true,
              controlled_child_stopped: true, arbitrary_descendants_stopped: false,
              lease_released: false, cost_verified: false,
            });
            return;
          }
          if (assistants.some((item) => item.error || item.retry) || tools.some((tool) => tool.state.status === "error")) {
            throw new Error("model or tool reported an error/retry; no resubmission");
          }
          const idle = timeline.findLast((item) => item.type === "idle" && item.time.created >= submittedAt);
          const active = (await json("/api/session/active")).data;
          if (idle && !Object.hasOwn(active, sessionID)) {
            save(record.state, { tool_evidence: tools.map(({ name, id, state }) => ({ name, id, status: state.status })) });
            assert.notEqual(purpose, "interrupt", "controlled task finished without an active interruption");
            assert.equal(idle.outcome, "succeeded", "model session did not succeed");
            assert.ok(assistants.length > 0 && assistants.every((item) =>
              item.model.providerID === "openrouter" && item.model.id === id && Number.isFinite(item.time.completed)),
            "completed assistant evidence or selected model mismatch");
            const writes = tools.filter((tool) =>
              ["write", "edit", "patch"].includes(tool.name) && tool.state.status === "completed");
            let contents;
            if (purpose === "browser") {
              contents = verifyBrowser(assistants, tools);
            } else {
              assert.ok(writes.length > 0, "no completed write-tool evidence");
              contents = readFileSync(join(project, "marker.txt"));
              assert.equal(contents.toString("utf8"), marker, "model output did not match the acceptance marker");
            }
            const info = (await json(sessionPath)).data;
            save(purpose === "browser" ? "PASSED_MODEL_BROWSER" : "PASSED_MODEL_WRITE", {
              completed_at: new Date().toISOString(),
              tool_ids: (purpose === "browser" ? tools : writes).map((tool) => tool.id),
              marker_sha256: createHash("sha256").update(contents).digest("hex"),
              tokens: info.tokens ?? null,
              reported_cost_usd: typeof info.cost === "number" && info.cost > 0 ? info.cost : null,
              cost_verified: false,
            });
            return;
          }
          await sleep(250, undefined, { signal });
        }
      } catch (error) {
        save("NEEDS_REVIEW", { failed_at: new Date().toISOString() });
        try {
          const interrupted = await throughGateway(`${sessionPath}/interrupt`, "POST");
          assert.ok(interrupted.ok, "model interrupt failed; lease retained");
          await interrupted.arrayBuffer();
        } catch {
          console.error("M0 model interrupt could not be confirmed; owned server shutdown will follow, lease remains blocked");
        }
        throw error;
      }
    },
    async recovered({ sessionPath, sessionID, project, json }) {
      const restored = (await json(sessionPath)).data;
      assert.equal(restored.id, sessionID);
      assert.equal(restored.location.directory, project);
      const timeline = (await json(`${sessionPath}/message?order=asc&limit=100`)).data;
      const ids = timeline.filter((item) => item.type === "assistant")
        .flatMap((item) => item.content.filter((part) => part.type === "tool").map((tool) => tool.id));
      const expected = record.tool_evidence?.map((tool) => tool.id) ?? record.tool_ids;
      assert.ok(expected?.length && expected.every((id) => ids.includes(id)), "restart lost original-session tool evidence");
      save(record.state, { original_session_recovered_after_executor_restart: true,
        continuation_prompt_submitted: false });
    },
    failed() { save(record.submissions ? "NEEDS_REVIEW" : "FAILED_PREFLIGHT", { failed_at: new Date().toISOString() }); },
    stopped(details = {}) { save(record.state, { server_processes_stopped: true, ...details }); },
  };
}
