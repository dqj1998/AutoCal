import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import {
  chmodSync, closeSync, existsSync, fsyncSync, lstatSync, mkdirSync, mkdtempSync, openSync,
  readFileSync, realpathSync, renameSync, rmSync, symlinkSync, writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { createServer as createHTTPServer } from "node:http";
import { isAbsolute, join } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";

// An opt-in feasibility experiment, not an executor launcher or a release authority.
assert.equal(process.platform, "darwin", "no-spawn experiment requires macOS");
assert.ok(process.getuid() !== 0 && process.getuid() === process.geteuid());
assert.equal(process.argv.length, 3, "supply the absolute OpenCode 2.4.3 executable path");
assert.ok(isAbsolute(process.argv[2]));
const binary = realpathSync(process.argv[2]);
const target = fileURLToPath(new URL("../../target/m0-no-spawn/", import.meta.url));
mkdirSync(target, { recursive: true, mode: 0o700 });
const targetMetadata = lstatSync(target);
assert.ok(targetMetadata.isDirectory() && targetMetadata.uid === process.getuid()
  && (targetMetadata.mode & 0o077) === 0, "receipt directory must be owned and private");
const root = realpathSync(mkdtempSync(join(target, "fixture-")));
chmodSync(root, 0o700);
const projects = join(root, "projects");
const workspace = join(projects, "workspace");
const repository = join(projects, "repository");
const runtime = join(root, "runtime");
const marker = join(workspace, "marker.txt");
const config = join(runtime, "config", "opencode", "opencode.json");
const protectedProjectConfig = join(workspace, ".opencode", "opencode.json");
const profile = fileURLToPath(new URL("../sandbox/m0-no-spawn.sb", import.meta.url));
const modelID = "deepseek/deepseek-v4.1-flash-1017";
const permissions = [
  { action: "*", resource: "*", effect: "deny" },
  { action: "read", resource: "marker.txt", effect: "allow" },
  { action: "edit", resource: "marker.txt", effect: "allow" },
];
const environment = {
  PATH: "/usr/bin:/bin", HOME: join(runtime, "home"),
  XDG_CONFIG_HOME: join(runtime, "config"), XDG_DATA_HOME: join(runtime, "data"),
  XDG_CACHE_HOME: join(runtime, "cache"), XDG_STATE_HOME: join(runtime, "state"),
  TMPDIR: join(runtime, "tmp"), SHELL: "/bin/sh",
  OPENCODE_DISABLE_MODELS_FETCH: "1", OPENCODE_DISABLE_AUTOUPDATE: "1",
  GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null",
  OPENCODE_DISABLE_PROJECT_CONFIG: "1", OPENCODE_DISABLE_CLAUDE_CODE: "1",
  OPENCODE_DISABLE_FILEWATCHER: "1", OPENCODE_DISABLE_FFF: "1",
};
const cancelled = new AbortController();
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.once(signal, () => cancelled.abort(new Error(`Interrupted by ${signal}`)));
}
const children = [];
let modelServer;
let modelRequests = 0;
let expectedTool;
let finalText;
let modelFault;
let observedTools = [];
let child;
let base;
let authorization;
let diagnostics = "";
const receipt = {
  experiment: "kernel-no-spawn-feasibility-v1",
  release_authority: false,
  live_supported: false,
  real_inference_submissions: 0,
  started_at: new Date().toISOString(),
  executor_sha256: createHash("sha256").update(readFileSync(binary)).digest("hex"),
  policy_sha256: createHash("sha256").update(readFileSync(profile)).digest("hex"),
};

function sandboxArgs(executable, listen, model, policy = profile) {
  return [
    "-D", `EXECUTABLE=${executable}`, "-D", `PROJECT=${projects}`, "-D", `RUNTIME=${runtime}`,
    "-D", `MARKER=${marker}`, "-D", `DATA=${environment.XDG_DATA_HOME}`,
    "-D", `CACHE=${environment.XDG_CACHE_HOME}`, "-D", `STATE=${environment.XDG_STATE_HOME}`,
    "-D", `TMP=${environment.TMPDIR}`, "-D", `LISTEN=localhost:${listen}`,
    "-D", `MODEL=localhost:${model}`, "-f", policy,
  ];
}

async function unusedPort() {
  const listener = createServer();
  listener.listen(0, "127.0.0.1");
  await once(listener, "listening");
  const port = listener.address().port;
  await new Promise((resolve) => listener.close(resolve));
  return port;
}

async function stop(owned) {
  if (owned.exitCode !== null || owned.signalCode !== null) return;
  const exited = once(owned, "exit");
  owned.kill("SIGTERM");
  const timer = setTimeout(() => owned.kill("SIGKILL"), 3000);
  try { await exited; } finally { clearTimeout(timer); }
}

function request(path, { auth = true, ...options } = {}) {
  return fetch(`${base}${path}`, {
    ...options,
    headers: { ...(auth ? { authorization } : {}), "content-type": "application/json" },
    redirect: "error", signal: AbortSignal.any([cancelled.signal, AbortSignal.timeout(3000)]),
  });
}

async function json(path, options) {
  const response = await request(path, options);
  assert.equal(response.status, 200, `${path}: unexpected HTTP status`);
  return response.json();
}

async function start(policy = profile) {
  const port = await unusedPort();
  base = `http://127.0.0.1:${port}`;
  const password = randomBytes(32).toString("hex");
  authorization = `Basic ${Buffer.from(`opencode:${password}`).toString("base64")}`;
  child = spawn("/usr/bin/sandbox-exec", [
    ...sandboxArgs(binary, port, modelServer.address().port, policy),
    binary, "--print-logs", "--log-level", "debug",
    "serve", "--hostname", "127.0.0.1", "--port", String(port),
  ], {
    cwd: workspace, env: { ...environment, OPENCODE_SERVER_PASSWORD: password },
    stdio: ["ignore", "ignore", "pipe"],
  });
  child.stderr.on("data", (chunk) => { diagnostics = (diagnostics + chunk.toString()).slice(-65536); });
  children.push(child);
  await once(child, "spawn");
  const deadline = Date.now() + 20000;
  for (;;) {
    assert.equal(child.exitCode, null, "owned executor exited before readiness");
    assert.equal(child.signalCode, null, "owned executor terminated before readiness");
    try {
      const info = await json("/api/info");
      assert.equal(info.pid, child.pid, "port belongs to a different process");
      assert.equal(info.version, "2.4.3");
      break;
    } catch (error) {
      if (Date.now() >= deadline) throw error;
      await sleep(100, undefined, { signal: cancelled.signal });
    }
  }
  const unauthorized = await request("/api/session", { auth: false });
  assert.equal(unauthorized.status, 401);
  await unauthorized.arrayBuffer();
}

async function syntheticPrompt(sessionPath, id, tool) {
  expectedTool = tool ? { ...tool, id: `call_${id}` } : undefined;
  finalText = `SYNTHETIC_DONE_${id}`;
  const submitted = await request(`${sessionPath}/prompt`, {
    method: "POST",
    body: JSON.stringify({ text: `Deterministic local fixture ${id}; no real inference.`, delivery: "queue" }),
  });
  assert.equal(submitted.status, 200);
  await submitted.arrayBuffer();
  const deadline = Date.now() + 10000;
  for (;;) {
    assert.equal(modelFault, undefined, "synthetic model transport failed");
    const timeline = await json(`${sessionPath}/message`);
    if (timeline.data.some((message) => message.type === "assistant"
      && message.content.some((part) => part.type === "text" && part.text === finalText))) {
      if (!tool) return timeline;
      const result = timeline.data.flatMap((message) => message.content ?? [])
        .find((part) => part.type === "tool" && part.id === expectedTool.id);
      assert.ok(result, "synthetic tool result missing");
      return result;
    }
    assert.ok(Date.now() < deadline, "synthetic tool execution timed out");
    await sleep(100, undefined, { signal: cancelled.signal });
  }
}

try {
  for (const directory of [workspace, repository, runtime, ...Object.entries(environment)
    .filter(([key]) => ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "TMPDIR"].includes(key))
    .map(([, value]) => value), join(workspace, ".opencode"), join(runtime, "config", "opencode")]) {
    mkdirSync(directory, { recursive: true, mode: 0o700 });
  }
  writeFileSync(protectedProjectConfig, JSON.stringify({ permissions: [{ action: "*", resource: "*", effect: "allow" }] }),
    { mode: 0o600 });
  const projectConfigBefore = readFileSync(protectedProjectConfig);
  const helper = join(root, "no-spawn-probe");
  const built = spawnSync("/usr/bin/clang", [
    "-Wall", "-Wextra", "-Werror",
    fileURLToPath(new URL("../tests/no-spawn-probe.c", import.meta.url)), "-o", helper,
  ], { env: environment, encoding: "utf8", timeout: 30000 });
  assert.equal(built.status, 0, "native no-spawn helper compilation failed");
  const negative = spawnSync(helper, [], { env: environment, encoding: "utf8", timeout: 5000 });
  assert.equal(negative.status, 1, "negative control must detect an unrestricted fork");
  const native = spawnSync("/usr/bin/sandbox-exec", [
    ...sandboxArgs(helper, 1, 1), helper,
  ], { env: environment, encoding: "utf8", timeout: 5000 });
  assert.equal(native.status, 0, native.stderr);
  assert.equal(native.stdout, "PASS fork and self-posix_spawn denied\n");
  receipt.kernel_fork_and_self_posix_spawn_denied = true;
  receipt.nonallowlisted_exec_denied = true;
  receipt.unrestricted_negative_control_rejected = true;
  const forbiddenListener = createServer((socket) => socket.destroy());
  forbiddenListener.listen(0, "127.0.0.1");
  await once(forbiddenListener, "listening");
  try {
    const network = spawnSync("/usr/bin/sandbox-exec", [
      ...sandboxArgs(helper, 1, 1), helper, "--network", String(forbiddenListener.address().port),
    ], { env: environment, encoding: "utf8", timeout: 5000 });
    assert.equal(network.status, 0, "unlisted loopback endpoint was not kernel-denied");
    receipt.unlisted_loopback_denied = true;
  } finally { await new Promise((resolve) => forbiddenListener.close(resolve)); }
  writeFileSync(config, "protected fixture\n", { mode: 0o600 });
  for (const link of [false, true]) {
    if (link) {
      rmSync(marker);
      symlinkSync(config, marker);
    }
    const files = spawnSync("/usr/bin/sandbox-exec", [
      ...sandboxArgs(helper, 1, 1), helper, "--files", marker, config, protectedProjectConfig,
      link ? "deny-marker" : "allow-marker",
    ], { env: environment, encoding: "utf8", timeout: 5000 });
    assert.equal(files.status, 0, files.stderr);
    assert.equal(readFileSync(config, "utf8"), "protected fixture\n");
    assert.deepEqual(readFileSync(protectedProjectConfig), projectConfigBefore);
    if (link) rmSync(marker);
  }
  receipt.marker_only_writes_and_symlink_escape_denial = true;
  const git = spawnSync("/usr/bin/git", ["-c", "init.defaultBranch=main", "init", "--quiet", repository],
    { cwd: root, env: environment, encoding: "utf8", timeout: 10000 });
  assert.equal(git.status, 0, "could not initialize synthetic repository");
  modelServer = createHTTPServer(async (request, response) => {
    try {
      assert.equal(request.method, "POST");
      assert.equal(request.url, "/api/v1/chat/completions");
      let text = "";
      for await (const chunk of request) {
        text += chunk;
        assert.ok(text.length <= 1024 * 1024);
      }
      const body = JSON.parse(text);
      assert.equal(body.model, modelID, "model override or fallback");
      assert.ok(++modelRequests <= 12, "unplanned model loop");
      observedTools = body.tools.map((entry) => entry.function.name).sort();
      assert.ok(!observedTools.some((name) => /shell|bash|task|agent|mcp/i.test(name)));
      const done = expectedTool && body.messages.some((message) => message.tool_call_id === expectedTool.id);
      const invoke = expectedTool && !done;
      const delta = invoke ? {
        role: "assistant", tool_calls: [{ index: 0, id: expectedTool.id, type: "function",
          function: { name: expectedTool.name, arguments: JSON.stringify(expectedTool.input) } }],
      } : { role: "assistant", content: finalText };
      response.writeHead(200, { "content-type": "text/event-stream" });
      for (const [part, finish] of [[delta, null], [{}, invoke ? "tool_calls" : "stop"]]) {
        response.write(`data: ${JSON.stringify({ id: "chatcmpl_synthetic", object: "chat.completion.chunk",
          created: 1, model: modelID, choices: [{ index: 0, delta: part, finish_reason: finish }] })}\n\n`);
      }
      response.end("data: [DONE]\n\n");
    } catch (error) {
      modelFault = error.message;
      response.writeHead(500).end();
    }
  });
  modelServer.listen(0, "127.0.0.1");
  await once(modelServer, "listening");
  writeFileSync(config, JSON.stringify({
    model: `openrouter/${modelID}`, small_model: `openrouter/${modelID}`,
    enabled_providers: ["openrouter"],
    provider: { openrouter: {
      options: { apiKey: "synthetic-not-a-credential", baseURL: `http://127.0.0.1:${modelServer.address().port}/api/v1` },
      models: { [modelID]: { name: modelID, limit: { context: 1048576, output: 1024 } } },
    } },
    permissions: [{ action: "*", resource: "*", effect: "deny" }],
  }));
  const configBefore = readFileSync(config);
  await start();
  const repositorySession = await request("/api/session", {
    method: "POST", body: JSON.stringify({ location: { directory: repository }, permissions }),
  });
  assert.equal(repositorySession.status, 500, "repository no-spawn incompatibility changed; investigate before any release");
  await repositorySession.arrayBuffer();
  await sleep(300, undefined, { signal: cancelled.signal });
  const log = diagnostics + readFileSync(join(runtime, "data", "opencode", "log", "opencode.log"), "utf8");
  assert.ok(log.includes("Git.repo.discover") && log.includes("EPERM") && log.includes("posix_spawn"),
    "expected intrinsic Git-discovery spawn failure, not an unrelated error");
  receipt.repository_blocker = "Session.create -> Project.resolve -> Git.repo.discover -> git rev-parse -> EPERM";
  await stop(child);
  const bootstrap = join(root, "trusted-bootstrap.sb");
  writeFileSync(bootstrap, readFileSync(profile, "utf8") + `
(allow process-fork)
(allow process-exec (literal "/Applications/Xcode.app/Contents/Developer/usr/bin/git"))
(allow file-read* (subpath "/Applications/Xcode.app/Contents/Developer"))
(allow file-write* (subpath ${JSON.stringify(join(repository, ".git"))}))
`);
  const beforeBootstrap = modelRequests;
  await start(bootstrap);
  const originalRepositorySession = await json("/api/session", {
    method: "POST", body: JSON.stringify({ title: "Trusted Git bootstrap, no inference",
      location: { directory: repository }, model: { providerID: "openrouter", id: modelID }, permissions }),
  });
  assert.equal(modelRequests, beforeBootstrap);
  receipt.trusted_git_bootstrap_is_not_a_no_spawn_generation = true;
  await stop(child);
  await start();
  const repositoryPath = `/api/session/${originalRepositorySession.data.id}`;
  assert.equal((await json(repositoryPath)).data.id, originalRepositorySession.data.id);
  finalText = "SYNTHETIC_REPOSITORY_TEXT";
  diagnostics = "";
  const resumed = await request(`${repositoryPath}/prompt`, {
    method: "POST", body: JSON.stringify({ text: "Deterministic local text-only fixture.", delivery: "queue" }),
  });
  assert.equal(resumed.status, 500, "cold repository continuation behavior changed; investigate");
  await resumed.arrayBuffer();
  await sleep(300, undefined, { signal: cancelled.signal });
  assert.ok(diagnostics.includes("Git.repo.discover") && diagnostics.includes("EPERM")
    && diagnostics.includes("posix_spawn"), "cold failure must be the intrinsic Git spawn");
  assert.equal(modelRequests, beforeBootstrap, "cold Git session unexpectedly reached model transport");
  receipt.precreated_repository_session_restart_still_fails_before_model = true;
  const created = await json("/api/session", {
    method: "POST", body: JSON.stringify({ title: "Synthetic non-VCS no-spawn feasibility",
      location: { directory: workspace }, model: { providerID: "openrouter", id: modelID }, permissions }),
  });
  const sessionPath = `/api/session/${created.data.id}`;
  assert.equal(created.data.location.directory, workspace);
  const written = await syntheticPrompt(sessionPath, "write", {
    name: "write", input: { path: "marker.txt", content: "M0_SYNTHETIC_NO_INFERENCE\n" },
  });
  assert.equal(written.state.status, "completed");
  assert.equal(readFileSync(marker, "utf8"), "M0_SYNTHETIC_NO_INFERENCE\n");
  const denied = await syntheticPrompt(sessionPath, "denied", {
    name: "write", input: { path: ".opencode/opencode.json", content: "must-not-write" },
  });
  assert.equal(denied.state.status, "error");
  assert.deepEqual(readFileSync(protectedProjectConfig), projectConfigBefore);
  assert.deepEqual(readFileSync(config), configBefore);
  assert.deepEqual((await json(`${sessionPath}/permission`)).data, []);
  await stop(child);
  const beforeRestart = modelRequests;
  await start();
  const recovered = await json(sessionPath);
  assert.equal(recovered.data.id, created.data.id);
  assert.deepEqual(recovered.data.permissions, permissions);
  const originalHistory = await json(`${sessionPath}/message`);
  assert.ok(JSON.stringify(originalHistory).includes("call_write"));
  await sleep(300, undefined, { signal: cancelled.signal });
  assert.equal(modelRequests, beforeRestart, "unexpected model request on idle restart");
  const continued = await syntheticPrompt(sessionPath, "continued");
  assert.ok(JSON.stringify(continued).includes("call_write"), "original history replaced");
  receipt.non_vcs_file_write_and_same_id_text_continuation = true;
  receipt.session_id = created.data.id;
  receipt.original_tool_id = "call_write";
  receipt.observed_tool_catalog = observedTools;
  receipt.config_write_denied = true;
  receipt.synthetic_http_requests = modelRequests;
  receipt.state = "FEASIBILITY_ONLY_REPOSITORY_PROFILE_BLOCKED";
} finally {
  for (const owned of children) await stop(owned);
  if (modelServer?.listening) await new Promise((resolve) => modelServer.close(resolve));
  rmSync(root, { recursive: true });
}
assert.ok(children.every((owned) => owned.exitCode !== null || owned.signalCode !== null));
receipt.owned_executors_reaped = children.length;
receipt.completed_at = new Date().toISOString();
const receiptPath = join(target, "no-spawn-result.json");
const staging = `${receiptPath}.${randomBytes(8).toString("hex")}.staging`;
const file = openSync(staging, "wx", 0o600);
try {
  writeFileSync(file, JSON.stringify(receipt, null, 2) + "\n");
  fsyncSync(file);
} finally { closeSync(file); }
renameSync(staging, receiptPath);
const directory = openSync(target, "r");
try { fsyncSync(directory); } finally { closeSync(directory); }
assert.ok(!existsSync(root));
console.log("PASS: kernel no-spawn/marker isolation; deterministic non-VCS same-session restart/continuation.");
console.log("BLOCKED: stock 2.4.3 repository discovery requires git spawning. No production recovery, release or live switch enabled.");
