import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes, createHash } from "node:crypto";
import { once } from "node:events";
import { existsSync, mkdirSync, readFileSync, writeFileSync, unlinkSync, statSync, linkSync, realpathSync } from "node:fs";
import { createServer } from "node:net";
import { DatabaseSync } from "node:sqlite";
import { basename, resolve, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

// This supervisor owns the bounded switch and rollback, never an installed backend.
assert.equal(process.argv[2], "--execute-approved");
assert.equal(process.getuid(), 501);
process.umask(0o077);
const workspace = resolve(import.meta.dirname, "../..");
const attemptDirectory = process.argv[3];
assert.ok(process.argv.length === 3 || (process.argv.length === 5 && attemptDirectory === "--attempt-directory"));
const root = attemptDirectory ? resolve(workspace, process.argv[4]) : join(workspace, "target/m0-live-bot");
if (attemptDirectory) {
  assert.ok(root.startsWith(join(workspace, "target") + "/"));
  assert.match(root.slice(join(workspace, "target").length), /^\/m0-live-bot-[a-zA-Z0-9-]+$/);
  assert.equal(realpathSync(root), root);
  assert.equal(statSync(root).mode & 0o777, 0o700);
  assert.equal(statSync(root).uid, process.getuid());
}
const allowance = join(workspace, "target/m0-continuation");
const latestReceipt = join(allowance, "telegram-result.json");
const priorReceipt = join(allowance, `telegram-result-before-${basename(root)}.json`);
if (attemptDirectory && existsSync(latestReceipt)) {
  assert.ok(!existsSync(priorReceipt), "prior receipt archive already exists");
}
const node = "/Users/example/.nvm/versions/node/v22.14.0/bin/node";
const executable = "/Users/example/.opencode/bin/opencode";
const plist = "/Users/example/Library/LaunchAgents/com.grinev.opencode-telegram-bot.plist";
const label = "gui/501/com.grinev.opencode-telegram-bot";
const project = join(root, "project");
const runtime = join(root, "runtime");
const botEntry = join(workspace, "opencode-telegram-bot-m0/dist/autocal/start.js");
const modelID = "deepseek/deepseek-v4.1-flash-1017";
const model = `openrouter/${modelID}`;
const source = JSON.parse(readFileSync(join(root, "authorized-fields.json")));
const nonce = randomBytes(12).toString("hex");
const token = randomBytes(32).toString("hex");
const password = randomBytes(32).toString("hex");
const coordinatorPath = join(root, "coordinator.json");
const botPath = join(root, "bot.json");
const state = {
  result: "PREPARING", model, submissions: 0, started_at: new Date().toISOString(),
  original_backend_unchanged: false, rollback_verified: false,
};
let coordinator, poller, session, baselineRun, rollbackTimer, rollbackPromise;
let bootedOut = false, switchedAt, botOutput = "", interrupted = false;
let step = "preparation";
const save = () => writeFileSync(join(root, "result.json"), JSON.stringify(state, null, 2) + "\n", { mode: 0o600 });
const check = (condition, name) => { if (!condition) throw new Error(name); };
const alive = (child) => child && child.exitCode === null && child.signalCode === null;
function command(program, args) {
  const result = spawnSync(program, args, { encoding: "utf8", timeout: 15_000 });
  check(!result.error, "command could not execute");
  return result;
}
function originalJob() {
  const result = command("/bin/launchctl", ["print", label]);
  return result.status === 0 ? Number(result.stdout.match(/^\s*pid = (\d+)$/m)?.[1]) : null;
}
function processExists(pid) {
  try { process.kill(pid, 0); return true; } catch (error) {
    if (error.code === "ESRCH") return false;
    throw error;
  }
}
function processIdentity(pid) {
  const result = command("/bin/ps", ["-p", String(pid), "-o", "pid=,lstart=,comm="]);
  check(result.status === 0, "process identity unavailable");
  return result.stdout.trim();
}
async function telegram(method, body) {
  const response = await fetch(`https://api.telegram.org/bot${source.TELEGRAM_BOT_TOKEN}/${method}`, {
    method: "POST", headers: { "content-type": "application/json" },
    body: JSON.stringify(body), redirect: "error", signal: AbortSignal.timeout(10_000),
  });
  const value = await response.json();
  check(response.ok && value.ok, `Telegram ${method} failed`);
  return value.result;
}
const send = (text) => telegram("sendMessage", { chat_id: Number(source.TELEGRAM_ALLOWED_USER_ID), text });
async function backend() {
  const base = new URL(source.OPENCODE_API_URL);
  check(["localhost", "127.0.0.1", "[::1]"].includes(base.hostname), "original backend must be local");
  const values = [];
  for (const route of ["/api/info", "/api/session/active"]) {
    const response = await fetch(new URL(route, base), {
      headers: { authorization: `Basic ${Buffer.from(`${source.OPENCODE_SERVER_USERNAME || "opencode"}:${source.OPENCODE_SERVER_PASSWORD}`).toString("base64")}` },
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    check(response.ok, "original backend health failed");
    values.push(await response.json());
  }
  check(values[0].version === "2.4.3", "original backend version changed");
  check(Object.keys(values[1].data ?? values[1]).length === 0, "original backend is busy");
  return { pid: values[0].pid, version: values[0].version };
}
async function request(route, { direct = false, auth = true, ...options } = {}) {
  return fetch(`http://127.0.0.1:${direct ? 48972 : 48971}${route}`, {
    ...options, redirect: "error", signal: AbortSignal.timeout(20_000),
    headers: { "content-type": "application/json", "x-autocal-project": "demo",
      ...(auth ? { authorization: direct ? `Basic ${Buffer.from(`opencode:${password}`).toString("base64")}` : `Bearer ${token}` } : {}) },
  });
}
async function json(route, options) {
  const response = await request(route, options);
  check(response.ok, `test API failed: ${route.split("?")[0]} HTTP ${response.status}`);
  return response.json();
}
async function until(test, ms, description) {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    if (await test()) return;
    await sleep(100);
  }
  throw new Error(description);
}
async function ready() {
  await until(async () => {
    check(alive(coordinator), "coordinator exited");
    try {
      const response = await request("/autocal/readiness");
      if (!response.ok) return false;
      const data = await response.json();
      return data.protocol === "autocal-m0-supervised-v1" && data.ready && data.supervised_continuation;
    } catch (error) {
      if (error.cause?.code === "ECONNREFUSED") return false;
      throw error;
    }
  }, 20_000, "gateway readiness deadline");
}
async function startCoordinator() {
  coordinator = spawn(join(workspace, "AutoCal/target/debug/autocal"), ["m0", "coordinator", coordinatorPath],
    { cwd: root, env: { PATH: "/usr/bin:/bin", HOME: join(root, "bot-home") }, stdio: "ignore" });
  await once(coordinator, "spawn");
  await ready();
}
async function stopChild(child, ms) {
  if (!alive(child)) return;
  child.kill("SIGTERM");
  await until(() => !alive(child), ms, "owned process did not exit; state retained");
}
function journalStopped() {
  const database = new DatabaseSync(join(root, "gate/gate.sqlite"), { readOnly: true });
  try {
    const rows = database.prepare("SELECT generation,phase,pid,identities,quiescent,evidence FROM supervisor_generations").all();
    check(rows.length > 0 && rows.every((r) => r.phase === "STOPPED" && r.quiescent === 1), "durable stop evidence absent");
    const processes = command("/bin/ps", ["-axo", "pid=,pgid="]).stdout.trim().split("\n").map((line) => line.trim().split(/\s+/).map(Number));
    for (const row of rows) {
      const known = JSON.parse(row.identities);
      check(processes.every(([pid, group]) => !Object.hasOwn(known, pid) && group !== row.pid), "owned descendant or group survived");
      const evidence = JSON.parse(row.evidence);
      check(evidence.child_reaped && evidence.owned_group_absent && evidence.observed_descendants_absent, "stop evidence mismatch");
    }
    check(database.prepare("SELECT count(*) n FROM repository_leases").get().n === 0, "lease remains");
    return rows.map(({ generation, pid, phase, evidence }) => ({ generation, pid, phase, evidence: JSON.parse(evidence) }));
  } finally { database.close(); }
}
async function stopCoordinator() {
  await stopChild(coordinator, 25_000);
  check(coordinator.exitCode === 0, "coordinator shutdown failed");
  state.stop_evidence = journalStopped();
}
async function release() {
  let result;
  await until(async () => {
    result = await json("/autocal/repository");
    return !result.blocked;
  }, 20_000, "supervisor release deadline");
  await ready();
  return result;
}
const botEnvironment = {
  PATH: "/usr/bin:/bin", HOME: join(root, "bot-home"), OPENCODE_TELEGRAM_HOME: join(root, "bot-home"),
  XDG_CONFIG_HOME: join(root, "bot-home/config"), XDG_DATA_HOME: join(root, "bot-home/data"),
  XDG_CACHE_HOME: join(root, "bot-home/cache"), XDG_STATE_HOME: join(root, "bot-home/state"),
  TMPDIR: join(root, "bot-home/tmp"), LOG_LEVEL: "info",
};
async function rollback() {
  if (rollbackPromise) return rollbackPromise;
  rollbackPromise = (async () => {
    clearTimeout(rollbackTimer);
    state.rollback_started_at = new Date().toISOString();
    await stopChild(poller, 20_000);
    check(!poller || !processExists(poller.pid), "test poller still present");
    check(!existsSync(join(root, "bot-state/polling.lock")), "polling lock retained");
    state.test_poller_exited = true;
    if (alive(coordinator) && session) {
      try {
        const repository = await json("/autocal/repository");
        if (repository.blocked) {
          await json(`/api/session/${session}/interrupt`, { method: "POST" });
          await release();
        }
      } catch {
        state.task_stop_check = "unverified; retained for supervisor shutdown";
      }
    }
    if (bootedOut) {
      check(readFileSync(plist).equals(readFileSync(join(root, "backup/bot.plist"))), "installed plist changed");
      check(originalJob() === null, "unexpected original job already loaded");
      check(command("/bin/launchctl", ["bootstrap", "gui/501", plist]).status === 0, "original job restore failed");
      await until(() => Number.isSafeInteger(originalJob()) && originalJob() > 1, 15_000, "original PID unavailable");
      state.restored_bot_pid = originalJob();
      check(state.restored_bot_pid !== state.original_bot_pid, "original poller PID did not rotate");
      state.downtime_ms = Date.now() - switchedAt;
      state.restored_at = new Date().toISOString();
      await until(() => processIdentity(state.restored_bot_pid).includes("node"), 10_000, "restored program identity unexpected");
      state.original_backend_unchanged = JSON.stringify(await backend()) === JSON.stringify(state.original_backend);
      check(state.original_backend_unchanged, "original backend identity changed");
      state.rollback_verified = true;
      bootedOut = false;
      try {
        await send("临时 M0 测试已结束，现用 Bot 已恢复。请现在发送 /status，确认收到现用 Bot 的回复，并在原对话告知结果。无需重复测试文本。");
        state.restoration_notice_sent = true;
      } catch {
        state.restoration_notice_sent = false;
      }
    }
    if (coordinator) await stopCoordinator();
    state.owned_resources_stopped = true;
  })();
  return rollbackPromise;
}
for (const signal of ["SIGINT", "SIGTERM"]) process.once(signal, () => {
  interrupted = true;
  void rollback().catch(() => { state.rollback_error = "signal rollback unverified; preserve state"; save(); });
});

try {
  check(!existsSync(join(allowance, "submission-3.json")), "third task already reserved");
  state.original_bot_pid = originalJob();
  check(state.original_bot_pid > 1, "original Bot not running");
  const originalIdentity = processIdentity(state.original_bot_pid);
  check(originalIdentity.includes("node"), "original program identity unexpected");
  state.original_backend = await backend();
  const identity = await telegram("getMe", {});
  check(identity.is_bot, "Telegram identity mismatch");
  state.bot_identity = { id: identity.id, username: identity.username };
  check(!(await telegram("getWebhookInfo", {})).url, "existing webhook blocks switch");
  for (const port of [48971, 48972]) {
    const server = createServer().listen(port, "127.0.0.1");
    await once(server, "listening");
    await new Promise((resolve) => server.close(resolve));
  }
  for (const dir of ["backup", "project", "runtime", "runtime/config", "runtime/config/opencode", "bot-state",
    "bot-home", "bot-home/config", "bot-home/data", "bot-home/cache", "bot-home/state", "bot-home/tmp"]) {
    mkdirSync(join(root, dir), { mode: 0o700 });
  }
  const plistBytes = readFileSync(plist);
  writeFileSync(join(root, "backup/bot.plist"), plistBytes, { mode: 0o600, flag: "wx" });
  state.plist = { sha256: createHash("sha256").update(plistBytes).digest("hex"), uid: statSync(plist).uid, mode: statSync(plist).mode & 0o777 };
  check(command("/usr/bin/git", ["-c", "init.defaultBranch=main", "init", "--quiet", project]).status === 0, "fixture git init failed");
  const selectedConfig = JSON.parse(readFileSync("/Users/example/.config/opencode/opencode.json"));
  const selectedAuth = JSON.parse(readFileSync("/Users/example/.local/share/opencode/auth.json")).openrouter;
  check(selectedAuth?.type === "api" && !!selectedAuth.key, "selected provider API credential unavailable");
  const provider = selectedConfig.provider?.openrouter;
  check(!provider?.npm || provider.npm === "@openrouter/ai-sdk-provider", "custom provider adapter blocked");
  check(!provider?.options?.baseURL || provider.options.baseURL === "https://openrouter.ai/api/v1", "custom provider origin blocked");
  const profile = {
    model, small_model: model, enabled_providers: ["openrouter"],
    provider: { openrouter: {
      options: { apiKey: selectedAuth.key },
      models: { [modelID]: { name: modelID, limit: { context: 1048576, output: 1024 } } },
    } },
    permissions: [{ action: "*", resource: "*", effect: "deny" }],
  };
  writeFileSync(join(runtime, "config/opencode/opencode.json"), JSON.stringify(profile), { mode: 0o600 });
  writeFileSync(coordinatorPath, JSON.stringify({
    execution_mode: "trusted-account", listen: "127.0.0.1:48971", token,
    state_directory: join(root, "gate"),
    projects: { demo: { directory: project, executor_url: "http://127.0.0.1:48972", executor_password: password,
      supervisor: { executable, runtime_directory: runtime, mcp_servers: [] } } },
  }), { mode: 0o600 });
  step = "no-inference-baseline";
  await startCoordinator();
  check((await request("/autocal/readiness", { auth: false })).status === 401, "gateway auth not enforced");
  check((await request("/api/info", { direct: true, auth: false })).status === 401, "executor auth not enforced");
  check((await request("/unapproved-route")).status === 501, "unknown gateway route accepted");
  const created = await json("/api/session", { direct: true, method: "POST", body: JSON.stringify({
    title: "AutoCal live retained continuation", location: { directory: project },
    model: { providerID: "openrouter", id: modelID }, permissions: [{ action: "*", resource: "*", effect: "deny" }],
  }) });
  session = created.data.id;
  state.session_id = session;
  const path = `/api/session/${session}`;
  const firstPid = (await json("/api/info", { direct: true })).pid;
  const shell = request(`${path}/shell`, { direct: true, method: "POST", body: JSON.stringify({
    command: `printf '${nonce}\\n' > nonce.txt; printf '%s\\n' "$$" > baseline-shell.pid; trap 'wait; exit 0' TERM; /bin/sh -c 'while :; do echo beat >> heartbeat; sleep 0.1; done' & wait`,
  }) });
  await until(() => existsSync(join(project, "heartbeat")), 5000, "baseline child did not start");
  await sleep(300);
  await json(`${path}/interrupt`, { method: "POST" });
  check((await shell).ok, "baseline shell failed");
  const baseline = await release();
  baselineRun = baseline.last_completed.run_id;
  check(baseline.last_completed.session === session && baseline.last_completed.stop_requested, "baseline stop mismatch");
  const heartbeat = readFileSync(join(project, "heartbeat"), "utf8");
  await sleep(300);
  check(readFileSync(join(project, "heartbeat"), "utf8") === heartbeat, "heartbeat survived stop");
  check((await json("/api/info", { direct: true })).pid !== firstPid, "executor generation did not rotate");
  check(readFileSync(join(project, "nonce.txt"), "utf8") === `${nonce}\n`, "baseline nonce changed");
  await stopCoordinator();
  await startCoordinator();
  check((await json(path)).data.id === session, "original session missing after restart");
  const baselineMessages = (await json(`${path}/message`)).data;
  check(baselineMessages.some((m) => m.type === "shell"), "original shell history missing");
  check(!baselineMessages.some((m) => m.type === "assistant"), "unexpected baseline inference");
  state.baseline = { no_inference: true, heartbeat_stopped: true, generation_rotated: true, coordinator_restarted: true,
    original_history_preserved: true, message_ids: baselineMessages.map((m) => m.id), stop_receipt: baseline.last_completed };
  const permissions = [
    { action: "*", resource: "*", effect: "deny" },
    { action: "read", resource: "nonce.txt", effect: "allow" },
    { action: "edit", resource: "result.txt", effect: "allow" },
  ];
  check((await request(path, { direct: true, method: "PATCH", body: JSON.stringify({ permissions }) })).status === 204, "narrow permissions failed");
  const text = `M0续聊 ${nonce}：请在当前原会话中用 read 读取 nonce.txt，用 write 创建 result.txt，内容为读到的原文（含换行）。只允许这两个文件，不用 shell、子代理或联网工具。完成后简短回复 DONE。`;
  writeFileSync(join(root, "bot-state/selection.json"), JSON.stringify({ project: "demo", session }), { mode: 0o600 });
  writeFileSync(botPath, JSON.stringify({
    coordinatorUrl: "http://127.0.0.1:48971", coordinatorToken: token, projects: ["demo"], locale: "zh",
    readOnly: false, botToken: source.TELEGRAM_BOT_TOKEN, allowedUserId: Number(source.TELEGRAM_ALLOWED_USER_ID),
    stateDirectory: join(root, "bot-state"), submissionPermit: { project: "demo", session, text, approvalDirectory: allowance },
  }), { mode: 0o600 });
  step = "bot-preflight";
  const preflight = spawnSync(node, [botEntry, "--preflight-only", botPath], {
    cwd: root, env: botEnvironment, encoding: "utf8", timeout: 20_000,
  });
  check(preflight.status === 0, "Bot no-polling preflight failed");
  check(!existsSync(join(allowance, "submission-3.json")), "preflight spent allowance");
  state.preflight_passed = true;
  state.result = "READY_TO_SWITCH";
  save();
  console.log("Preflight passed: retained same-session no-inference baseline, private one-shot Bot, rollback armed.");
  step = "live-switch";
  check(!interrupted, "interrupted before switch");
  check(originalJob() === state.original_bot_pid && processIdentity(state.original_bot_pid) === originalIdentity, "original identity changed");
  check(JSON.stringify(await backend()) === JSON.stringify(state.original_backend), "original backend changed");
  check(readFileSync(plist).equals(plistBytes), "original plist changed");
  switchedAt = Date.now();
  // Arm before the only downtime operation. Any deadline or exception rolls back.
  rollbackTimer = setTimeout(() => {
    interrupted = true;
    state.deadline_reached = true;
    void rollback().catch(() => { state.rollback_error = "deadline rollback unverified; preserve state"; save(); });
  }, 240_000);
  check(command("/bin/launchctl", ["bootout", label]).status === 0, "original job bootout failed");
  bootedOut = true;
  state.switch_started_at = new Date(switchedAt).toISOString();
  await until(() => originalJob() === null && !processExists(state.original_bot_pid), 15_000, "original poller did not exit");
  check(JSON.stringify(await backend()) === JSON.stringify(state.original_backend), "original backend affected by switch");
  poller = spawn(node, [botEntry, "--live-test-approved", botPath], {
    cwd: root, env: botEnvironment, stdio: ["ignore", "pipe", "pipe"],
  });
  for (const stream of [poller.stdout, poller.stderr]) stream.on("data", (chunk) => {
    botOutput = (botOutput + chunk.toString()).slice(-8000);
  });
  await once(poller, "spawn");
  state.test_poller_pid = poller.pid;
  await until(() => {
    check(alive(poller), "test poller exited before readiness");
    return botOutput.includes("Supervised continuation ready");
  }, 15_000, "test poller readiness deadline");
  step = "awaiting-user";
  await send("临时 M0 Bot 已就绪，已接回原测试会话。下一条消息是唯一测试任务，请在 2 分钟内直接复制【下一条消息的全部文字】并发送一次。不要复制本条说明，不要重复发送。完成或超时会自动恢复现用 Bot。");
  const instruction = await send(text);
  state.instruction_message_id = instruction.message_id;
  state.result = "AWAITING_TELEGRAM_USER";
  save();
  console.log("Test Bot ready; unique one-shot continuation instruction sent to the authorized Telegram private chat.");
  const userDeadline = Date.now() + 120_000;
  while (!existsSync(join(allowance, "submission-3.json")) && Date.now() < userDeadline && !interrupted) {
    check(alive(poller), "test poller exited while awaiting user");
    await sleep(250);
  }
  if (!existsSync(join(allowance, "submission-3.json"))) {
    state.result = "NO_USER_SUBMISSION";
  } else {
    step = "live-task-verification";
    state.submissions = 1;
    const intent = JSON.parse(readFileSync(join(allowance, "submission-3.json")));
    check(intent.session_id === session && intent.prompt_sha256 === createHash("sha256").update(text).digest("hex"), "one-shot intent mismatch");
    state.intent_at = intent.intent_at;
    let completed;
    await until(async () => {
      check(!interrupted && alive(poller), "live poller stopped");
      const repository = await json("/autocal/repository");
      if (!repository.blocked && repository.last_completed?.run_id !== baselineRun) {
        completed = repository.last_completed;
        return completed?.session === session;
      }
      return false;
    }, Math.min(90_000, switchedAt + 220_000 - Date.now()), "live model terminal evidence deadline");
    await ready();
    const messages = (await json(`${path}/message`)).data;
    const assistants = messages.filter((m) => m.type === "assistant");
    const tools = assistants.flatMap((m) => m.content.filter((p) => p.type === "tool"));
    check(assistants.length > 0 && assistants.every((m) => m.model.providerID === "openrouter" && m.model.id === modelID && Number.isFinite(m.time.completed)), "model identity/completion mismatch");
    check(messages.some((m) => m.type === "idle" && m.outcome === "succeeded" && m.time.created >= Date.parse(intent.intent_at)), "successful terminal evidence missing");
    check(tools.some((t) => t.name === "read" && t.state.status === "completed") &&
      tools.some((t) => ["write", "edit", "patch"].includes(t.name) && t.state.status === "completed"), "actual read/write tool evidence missing");
    check(!tools.some((t) => t.state.status === "error"), "tool error");
    check(readFileSync(join(project, "result.txt"), "utf8") === `${nonce}\n`, "synthetic result mismatch");
    check(readFileSync(join(project, "nonce.txt"), "utf8") === `${nonce}\n`, "original nonce changed");
    check(state.baseline.message_ids.every((id) => messages.some((m) => m.id === id)), "original history replaced");
    state.live = { same_original_session: true, actual_model: model, tool_evidence: tools.map((t) => ({ id: t.id, name: t.name, status: t.state.status })),
      stop_receipt: completed, result_sha256: createHash("sha256").update(readFileSync(join(project, "result.txt"))).digest("hex") };
    await stopCoordinator();
    await startCoordinator();
    check((await json(path)).data.id === session, "live original session lost after restart");
    const after = (await json(`${path}/message`)).data;
    check(messages.every((m) => after.some((n) => n.id === m.id)), "live history lost after restart");
    check(!(await json("/autocal/repository")).blocked, "repository blocked after restart");
    state.live.coordinator_restart_original_history = true;
    state.result = "PASSED";
    await send("M0 同一原会话的唯一续聊任务已完成，已验证实际读写、原历史及停止/释放证据。现在恢复现用 Bot，请勿重复提交。");
  }
} catch (error) {
  state.result = "FAILED";
  state.failed_step = step;
  // Only explicit local check messages are safe; never print transport/config details.
  state.failure = error instanceof Error && !/https?:|token|password|key|auth/i.test(error.message)
    ? error.message.slice(0, 180) : "check failed; sensitive details withheld";
} finally {
  try { await rollback(); } catch { state.rollback_error = "rollback or owned teardown unverified; state retained"; }
  state.submissions = existsSync(join(allowance, "submission-3.json")) ? 1 : 0;
  if (state.owned_resources_stopped && !alive(poller) && !alive(coordinator)) {
    for (const file of [botPath, coordinatorPath, join(root, "authorized-fields.json"), join(runtime, "config/opencode/opencode.json")]) {
      if (existsSync(file)) unlinkSync(file);
    }
    state.staged_credentials_removed = true;
  }
  state.finished_at = new Date().toISOString();
  save();
  if (attemptDirectory && existsSync(latestReceipt)) {
    linkSync(latestReceipt, priorReceipt);
    unlinkSync(latestReceipt);
  }
  writeFileSync(latestReceipt, JSON.stringify(state, null, 2) + "\n", { mode: 0o600, flag: "wx" });
  console.log(JSON.stringify(state, null, 2));
  if (state.result === "FAILED" || state.rollback_error) process.exitCode = 1;
}
