import assert from "node:assert/strict";
import { test } from "node:test";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { createHash } from "node:crypto";
import {restoreDefaultUpdates} from "../scripts/a9-filter-restore.mjs";
import { mkdirSync, mkdtempSync, writeFileSync, readFileSync, chmodSync, rmSync, existsSync, utimesSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { createServer } from "node:net";
import { createServer as createHTTPServer } from "node:http";
import { DatabaseSync } from "node:sqlite";

const root = fileURLToPath(new URL("../", import.meta.url));
test("A9 filter restoration requires both pollers stopped and never acknowledges returned updates",async()=>{
  const calls=[];
  const api=async(method,body)=>{calls.push({method,body});return[{update_id:123,message:{text:"must remain pending"}}];};
  await assert.rejects(restoreDefaultUpdates(api,{originalStopped:false,testStopped:true}));
  assert.equal(calls.length,0);
  const result=await restoreDefaultUpdates(api,{originalStopped:true,testStopped:true});
  assert.deepEqual(calls,[{method:"getUpdates",body:{timeout:0,limit:1,allowed_updates:[]}}]);
  assert.equal(result.updates_acknowledged,0);assert.equal(result.returned_unacknowledged,1);
});
async function port() {
  const server = createServer(); server.listen(0, "127.0.0.1"); await once(server, "listening");
  const value = server.address().port; await new Promise((resolve) => server.close(resolve)); return value;
}
async function wait(check, timeout = 20_000) {
  const start = Date.now();
  while (Date.now() - start < timeout) {
    const value = await check(); if (value) return value;
    await sleep(100);
  }
  assert.fail("condition timed out");
}
function privateJSON(path, value) { writeFileSync(path, JSON.stringify(value), { mode: 0o600 }); }
async function fixture() {
  mkdirSync(join(root, "target"), { recursive: true });
  const directory = mkdtempSync(join(root, "target/service-")); chmodSync(directory, 0o700);
  const repo = join(directory, "repo"); mkdirSync(repo);
  const git = (...args) => { const r = spawnSync("/usr/bin/git", ["-C", repo, ...args], { encoding: "utf8" }); assert.equal(r.status, 0, r.stderr); };
  git("init", "--quiet"); git("config", "user.email", "fixture@example.com"); git("config", "user.name", "Fixture");
  writeFileSync(join(repo, "tracked"), "baseline\n"); git("add", "tracked"); git("commit", "--quiet", "-m", "baseline");
  const executor = join(directory, "executor.mjs");
  writeFileSync(executor, `#!${process.execPath}\nimport ${JSON.stringify(new URL("./service-executor.mjs", import.meta.url).href)};\n`, { mode: 0o700 });
  const listen = await port(); const backend = await port();
  const config = {
    execution_mode: "trusted-account", calendar_id: "tasks@example.com", claimant: "fixture",
    state_directory: join(directory, "state"), allowed_writers: ["writer@example.com"],
    service: { listen: `127.0.0.1:${listen}`, token: "fixture-gateway-authentication-token-123456", scan_seconds: 1, progress_seconds: 1, retention_days: 30,
      telegram: { token_file: join(directory, "MUST_NOT_READ_TELEGRAM_TOKEN"), recipient: "12345" } },
    projects: { demo: {
      directory: repo, verification_version: "v1", covered_instructions: [
        "Synthetic verification\nfixture success", "Synthetic verification\nfixture slow", "Second verification\nfixture success",
      ],
      verification: [{ program: "/usr/bin/true", args: [], directory: repo, expected_exit: 0, artifacts: [] }],
      executor: { url: `http://127.0.0.1:${backend}`, password: "synthetic-only",
        model: { providerID: "fixture", id: "deterministic" }, permissions: [{ action: "*", resource: "*", effect: "deny" }],
        supervisor: { executable: executor, runtime_directory: join(directory, "runtime"), mcp_servers: [] } }
    } },
  };
  privateJSON(join(directory, "config.json"), config);
  const event = (id, description) => ({ id, etag: '"v1"', status: "confirmed", summary: "[demo] Synthetic verification",
    description, start: { dateTime: new Date(Date.now() - 1000).toISOString() },
    organizer: { email: config.calendar_id, self: true }, creator: { email: "writer@example.com" } });
  const calendar = { access: [{ role: "owner", scope: { type: "user", value: "writer@example.com" } }], events: [] };
  const setEvents = (events) => { calendar.events = events; privateJSON(join(directory, "calendar.json"), calendar); };
  setEvents([]);
  let child; let log = "";
  const start = async (env = {}) => {
    child = spawn(join(root, "target/debug/autocal"), ["serve-fixture", join(directory, "config.json"), directory], { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, ...env } });
    child.stdout.on("data", (chunk) => log += chunk); child.stderr.on("data", (chunk) => log += chunk);
    await wait(async () => {
      assert.equal(child.exitCode, null, log);
      try { return (await request("/autocal/readiness")).ok; } catch { return false; }
    });
  };
  const stop = async () => {
    if (child && child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit"); child.kill("SIGTERM"); await exited;
      assert.equal(child.exitCode, 0, log);
    }
  };
  const request = (path, options = {}) => fetch(`http://127.0.0.1:${listen}${path}`, {
    ...options, headers: { authorization: `Bearer ${config.service.token}`, "x-autocal-project": "demo", "content-type": "application/json" },
  });
  const query = (sql) => {
    const database = new DatabaseSync(join(config.state_directory, "gate.sqlite"), { readOnly: true });
    try { return database.prepare(sql).all(); } finally { database.close(); }
  };
  return { directory, repo, config, event, setEvents, start, stop, request, query, log: () => log,
    close: async () => { await stop(); rmSync(directory, { recursive: true, force: true }); } };
}

test("registered idle projects stay dormant; only the event's project launches and stops", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    const other = join(f.directory, "other");
    const cloned = spawnSync("/usr/bin/git", ["clone", "--quiet", "--local", f.repo, other]);
    assert.equal(cloned.status, 0);
    const settings = structuredClone(f.config.projects.demo);
    settings.directory = other;
    settings.verification[0].directory = other;
    settings.executor.url = `http://127.0.0.1:${await port()}`;
    settings.executor.supervisor.runtime_directory = join(f.directory, "other-runtime");
    f.config.projects.other = settings;
    privateJSON(join(f.directory, "config.json"), f.config);
    await f.start();
    const ready = await (await f.request("/autocal/readiness")).json();
    assert.equal(ready.executor_running, false);
    assert.equal(ready.executor_version, null);
    assert.equal(f.query("SELECT COUNT(*) AS n FROM supervisor_generations")[0].n, 0);
    f.setEvents([f.event("targeted", "fixture success")]);
    await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL").length === 1);
    const generations = f.query("SELECT repository,phase FROM supervisor_generations");
    assert.ok(generations.length > 0);
    assert.ok(generations.every(row => row.repository === f.repo && row.phase === "STOPPED"));
    assert.equal((await (await f.request("/autocal/readiness")).json()).executor_running, false);
  } finally { await f.close(); }
});

test("Calendar claim → shared supervisor → actual controlled check → durable independent delivery → same-session continuation", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.setEvents([f.event("first", "fixture success")]); await f.start();
    const result = await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result);
    const parsed = JSON.parse(result);
    assert.equal(parsed.status, "SUCCEEDED", f.log());
    assert.equal(parsed.checks[0].exit, 0); assert.match(parsed.checks[0].tool_call_id, /^msg_/);
    assert.equal(parsed.stop_verified, true);
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase!='DELIVERED'").length === 0);
    const event = JSON.parse(readFileSync(join(f.directory, "calendar.json"))).events[0];
    assert.match(event.description, /^fixture success\n/);
    assert.equal(event.extendedProperties.private["autocal.state"], "SUCCEEDED");
    const delivery = JSON.parse(readFileSync(join(f.directory, "telegram", `${parsed.run_id}-0.json`)));
    assert.match(delivery.payload.text, new RegExp(parsed.session_id));
    assert.match(delivery.payload.text, /\/projects demo/);
    assert.equal(f.query("SELECT run_id FROM completed_runs")[0].run_id, parsed.run_id);
    await f.stop(); await f.start();
    assert.equal((await (await f.request(`/api/session/${parsed.session_id}`)).json()).data.id, parsed.session_id);
    writeFileSync(join(f.repo, "manual-dirty-file"), "must preserve");
    if (process.env.AUTOCAL_M0_BOT_CONTROLLER) {
      const { AutoCalController } = await import(pathToFileURL(process.env.AUTOCAL_M0_BOT_CONTROLLER));
      const controller = new AutoCalController({
        coordinatorUrl: `http://${f.config.service.listen}`, coordinatorToken: f.config.service.token,
        projects: ["demo"], locale: "en", readOnly: false,
      }, { project: "demo" }, async () => {});
      await controller.preflight();
      assert.match(await controller.handle(`/sessions ${parsed.session_id}`), new RegExp(parsed.session_id));
      assert.match(await controller.handle("manual continuation"), /^Submission acknowledged/);
    } else {
      assert.equal((await f.request(`/api/session/${parsed.session_id}/prompt`, { method: "POST", body: JSON.stringify({ text: "manual continuation" }) })).status, 200);
    }
    await wait(async () => !(await (await f.request("/autocal/repository")).json()).blocked);
    const persisted = JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json")));
    assert.equal(persisted.prompts, 2, "one automatic task plus one manual continuation, never a replay");
    assert.equal(persisted.shells, 1);
    const manual=persisted.sessions[0].messages.filter(message=>message.type==="user").at(-1).text;
    assert.match(manual,/AutoCal handoff evidence/);
    assert.match(manual,/"status":"SUCCEEDED"/);
    assert.match(manual,/"exit":0/);
    assert.match(manual,/User message:\nmanual continuation$/);
    assert.ok(!manual.includes(parsed.checks[0].command),"raw shell commands are not forwarded as handoff evidence");
    assert.equal(f.query("SELECT result FROM scheduled_runs")[0].result, result, "manual continuation cannot rewrite automatic result");
    const cli = spawnSync(join(root, "target/debug/autocal"), ["runs", "show", parsed.run_id, "--config", join(f.directory, "config.json")], { encoding: "utf8" });
    assert.equal(cli.status, 0, cli.stderr);
    assert.equal(JSON.parse(cli.stdout).deliveries.length, 2);
    assert.ok(!cli.stdout.includes("synthetic-only"), "inspection must not expose executor secrets");
  } finally { await f.close(); }
});

test("a shell still running after idle reopens the same session and waits for it to finish", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.config.projects.demo.covered_instructions.push("Synthetic verification\nfixture leftover shell");
    privateJSON(join(f.directory, "config.json"), f.config);
    f.setEvents([f.event("leftover", "fixture leftover shell")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "SUCCEEDED", f.log());
    const evidence = JSON.parse(f.query("SELECT evidence FROM scheduled_runs")[0].evidence);
    assert.equal(evidence.leftover_shells, undefined, "shell finished before it was treated as abandoned");
    assert.equal(evidence.background_continuations.length, 1);
    assert.match(evidence.background_continuations[0].prompt_id, /^msg_/);
    const persisted = JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json")));
    assert.equal(persisted.shellDeletes, 0, "the resumed session waited for the shell; it was not killed");
    assert.equal(persisted.prompts, 2, "one task prompt plus one automatic continuation");
    const users = persisted.sessions[0].messages.filter(message => message.type === "user");
    assert.match(users[0].text, /Never emit a final reply while a long command is still running/);
    assert.match(users[1].text, /^AutoCal continuation for /);
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase != 'DELIVERED'").length === 0);
    const telegram = JSON.parse(readFileSync(join(f.directory, "telegram", `${result.run_id}-0.json`)));
    assert.match(telegram.payload.text, /SUCCEEDED/);
    assert.equal(f.query("SELECT run_id FROM completed_runs")[0].run_id, result.run_id);
  } finally { await f.close(); }
});

test("a stubborn shell left after bounded continuations is terminated so the run still completes", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.config.projects.demo.covered_instructions.push("Synthetic verification\nfixture stubborn shell");
    privateJSON(join(f.directory, "config.json"), f.config);
    f.setEvents([f.event("stubborn", "fixture stubborn shell")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "SUCCEEDED", f.log());
    const evidence = JSON.parse(f.query("SELECT evidence FROM scheduled_runs")[0].evidence);
    assert.equal(evidence.leftover_shells.length, 1);
    assert.match(evidence.leftover_shells[0].command, /sleep 3600/);
    assert.equal(evidence.background_continuations.length, 3, "bounded automatic continuation attempts");
    const persisted = JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json")));
    assert.equal(persisted.prompts, 4, "initial prompt plus three bounded continuations");
    assert.equal(persisted.shellDeletes, 1, "the abandoned shell must be terminated exactly once");
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase != 'DELIVERED'").length === 0);
    const telegram = JSON.parse(readFileSync(join(f.directory, "telegram", `${result.run_id}-0.json`)));
    assert.match(telegram.payload.text, /SUCCEEDED/);
    assert.equal(f.query("SELECT run_id FROM completed_runs")[0].run_id, result.run_id);
  } finally { await f.close(); }
});

test("a failed graceful quiesce still force-stops the owned executor and releases the lease", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.config.projects.demo.covered_instructions.push("Synthetic verification\nfixture quiesce failure");
    privateJSON(join(f.directory, "config.json"), f.config);
    f.setEvents([f.event("quiesce-failure", "fixture quiesce failure")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "SUCCEEDED", f.log());
    assert.equal(result.stop_verified, true);
    assert.equal(f.query("SELECT * FROM repository_leases").length, 0, "forced stop must release the repository lease");
    assert.equal(f.query("SELECT * FROM coordinator_runs").length, 0);
    assert.equal(f.query("SELECT phase FROM supervisor_generations")[0].phase, "STOPPED");
    assert.match(f.query("SELECT evidence FROM supervisor_generations")[0].evidence, /forced_release_after_quiesce_failure/);
    const serviceLog = readFileSync(join(f.config.state_directory, "service.jsonl"), "utf8");
    assert.match(serviceLog, /lease_forced_release_after_stop_failure/);
    assert.equal(f.query("SELECT run_id FROM completed_runs")[0].run_id, result.run_id);
  } finally { await f.close(); }
});

test("A9 fences discovery, one automatic role and one exact original-session human role across restart", {timeout:60_000}, async()=>{
  const f=await fixture();
  const hash=(text)=>createHash("sha256").update(text).digest("hex");
  const nonce="a".repeat(32), text="exact user continuation";
  const allowance=join(f.directory,"allowance");mkdirSync(allowance,{mode:0o700});
  const model="openrouter/deepseek/deepseek-v4.1-flash-1017";
  try {
    f.config.projects.demo.executor.model={providerID:"openrouter",id:"deepseek/deepseek-v4.1-flash-1017"};
    f.config.acceptance_window={approval_directory:allowance,nonce,event_ids:["first","rejected"],execution_event:"first",project:"demo"};
    privateJSON(join(allowance,"approval.json"),{
      protocol:"autocal-a9-bounded-v1",additional_tasks:2,maximum_new_events:2,
      roles:["automatic","human-continuation"],model,nonce,event_ids:["first","rejected"],
      execution_event:"first",project:"demo",calendar_id:f.config.calendar_id,project_directory:f.repo,
      instruction_sha256:hash("Synthetic verification\nfixture success"),human_prompt_sha256:hash(text),expires_at_ms:Date.now()+120_000,
    });
    privateJSON(join(f.directory,"config.json"),f.config);
    const first=f.event("first","fixture success"),rejected=f.event("rejected","not executable");
    for (const event of [first,rejected]) event.extendedProperties={private:{"autocal.a9_nonce":nonce}};
    rejected.summary="[unregistered] Rejection only";
    f.setEvents([first,rejected,f.event("unrelated","fixture success")]);
    await f.start();
    const result=JSON.parse(await wait(()=>f.query("SELECT s.result FROM scheduled_runs s JOIN event_instances e ON e.run_id=s.run_id WHERE e.event_id='first' AND s.result IS NOT NULL")[0]?.result));
    assert.equal(result.status,"SUCCEEDED",f.log());
    await wait(()=>f.query("SELECT * FROM delivery_outbox WHERE phase NOT IN ('DELIVERED','NOT_CLAIMED')").length===0);
    assert.equal(f.query("SELECT * FROM scheduled_runs WHERE session IS NOT NULL").length,1);
    assert.equal(f.query("SELECT * FROM acceptance_exclusions WHERE event_id='unrelated'").length,1);
    assert.equal(f.query("SELECT * FROM event_instances WHERE event_id='unrelated'").length,0);
    assert.equal(f.query("SELECT phase FROM event_instances WHERE event_id='rejected'")[0].phase,"REJECTED");
    const automatic=JSON.parse(readFileSync(join(allowance,"automatic.json")));
    assert.equal(automatic.session_id,result.session_id);
    const prompt=()=>f.request(`/api/session/${result.session_id}/prompt`,{method:"POST",body:JSON.stringify({text})});
    assert.equal((await prompt()).status,403,"no Bot reservation means no human submission");
    privateJSON(join(allowance,"human.json"),{role:"human-continuation",model,nonce,project:"demo",session_id:result.session_id,prompt_sha256:hash(text)});
    assert.equal((await prompt()).status,200);
    await wait(async()=>!(await (await f.request("/autocal/repository")).json()).blocked);
    await f.stop();
    const immutable=f.query("SELECT run_id,result FROM scheduled_runs ORDER BY run_id");
    const outboxes=f.query("SELECT * FROM delivery_outbox ORDER BY run_id,channel,part");
    f.config.service.manual_only=true;
    privateJSON(join(f.directory,"config.json"),f.config);
    f.setEvents([f.event("must-not-scan","fixture success")]);
    await f.start();
    await sleep(1200);
    assert.deepEqual(f.query("SELECT run_id,result FROM scheduled_runs ORDER BY run_id"),immutable);
    assert.deepEqual(f.query("SELECT * FROM delivery_outbox ORDER BY run_id,channel,part"),outboxes);
    assert.equal(f.query("SELECT * FROM acceptance_exclusions WHERE event_id='must-not-scan'").length,0);
    assert.equal((await prompt()).status,403,"restarting cannot admit a third task");
    assert.equal(JSON.parse(readFileSync(join(f.directory,"runtime/data/synthetic-service.json"))).prompts,2);
  }finally{await f.close();}
});

test("configured check failure is FAILED; missing required image is UNVERIFIED", { timeout: 60_000 }, async () => {
  for (const [program, artifacts, expected] of [
    ["/usr/bin/false", [], "FAILED"],
    ["/usr/bin/true", [{ kind: "png", minimum: 1 }], "UNVERIFIED"],
  ]) {
    const f = await fixture();
    try {
      Object.assign(f.config.projects.demo.verification[0], { program, artifacts });
      privateJSON(join(f.directory, "config.json"), f.config);
      f.setEvents([f.event("check", "fixture success")]); await f.start();
      const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
      assert.equal(result.status, expected); assert.equal(result.stop_verified, true);
    } finally { await f.close(); }
  }
});

test("registered screenshot is decoded, frozen and delivered separately from the summary", { timeout: 40_000 }, async () => {
  const f = await fixture();
  try {
    f.config.projects.demo.covered_instructions.push("Synthetic verification\nfixture image");
    f.config.projects.demo.verification[0].artifacts = [{ kind: "png", minimum: 1 }];
    privateJSON(join(f.directory, "config.json"), f.config);
    f.setEvents([f.event("image", "fixture image")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "SUCCEEDED"); assert.equal(result.artifacts.length, 1);
    assert.equal(result.artifacts[0].width, 2); assert.equal(result.artifacts[0].height, 1);
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase!='DELIVERED'").length === 0);
    const photo = JSON.parse(readFileSync(join(f.directory, "telegram", `${result.run_id}-1.json`)));
    assert.equal(photo.method, "sendPhoto");
    assert.equal(photo.payload.images[0].sha256, result.artifacts[0].sha256);
    const frozen = join(f.config.state_directory, "artifacts", result.run_id, "frozen", "000.png");
    const bytes = readFileSync(frozen);
    writeFileSync(join(f.config.state_directory, "artifacts", result.run_id, "incoming", "screen.png"), "later continuation changed incoming");
    assert.deepEqual(readFileSync(frozen), bytes);
    assert.deepEqual(f.query("SELECT channel,part FROM delivery_outbox ORDER BY channel,part").map((r) => [r.channel, r.part]),
      [["calendar", 0], ["telegram", 0], ["telegram", 1]]);
  } finally { await f.close(); }
});

test("Calendar status is visible from CLAIMED, updated while executing, and final within Google limit", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.setEvents([f.event("progress", "fixture slow")]); await f.start();
    const readEvent = () => JSON.parse(readFileSync(join(f.directory, "calendar.json"))).events[0];
    await wait(() => readEvent().description.includes("AutoCal CLAIMED"), 10_000);
    await wait(() => readEvent().description.includes("AutoCal EXECUTING"), 10_000);
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result, 15_000));
    assert.equal(result.status, "SUCCEEDED", f.log());
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase NOT IN ('DELIVERED','NOT_CLAIMED')").length === 0);
    const event = readEvent();
    assert.match(event.description, /^fixture slow\n/);
    assert.match(event.description, /AutoCal SUCCEEDED/);
    assert.match(event.description, /Reason: configured_requirements_verified/);
    assert.ok([...event.description].length <= 8192);
    assert.equal(event.extendedProperties.private["autocal.state"], "SUCCEEDED");
  } finally { await f.close(); }
});

test("two different repositories execute in parallel while the same repository stays serialized", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    const other = join(f.directory, "other");
    const cloned = spawnSync("/usr/bin/git", ["clone", "--quiet", "--local", f.repo, other]);
    assert.equal(cloned.status, 0);
    const settings = structuredClone(f.config.projects.demo);
    settings.directory = other;
    settings.verification[0].directory = other;
    settings.executor.url = `http://127.0.0.1:${await port()}`;
    settings.executor.supervisor.runtime_directory = join(f.directory, "other-runtime");
    f.config.projects.other = settings;
    privateJSON(join(f.directory, "config.json"), f.config);
    const first = f.event("parallel-a", "fixture slow");
    const second = f.event("parallel-b", "fixture slow");
    second.summary = "[other] Synthetic verification";
    f.setEvents([first, second]); await f.start();
    await wait(() => {
      const active = f.query("SELECT event_id FROM event_instances WHERE phase='EXECUTING'");
      return new Set(active.map((row) => row.event_id)).size === 2;
    }, 10_000);
    const results = await wait(() => {
      const rows = f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL");
      return rows.length === 2 ? rows.map((row) => JSON.parse(row.result)) : null;
    }, 15_000);
    assert.deepEqual(results.map((r) => r.status).sort(), ["SUCCEEDED", "SUCCEEDED"]);
    assert.equal(new Set(results.map((r) => r.project)).size, 2);
  } finally { await f.close(); }
});

test("three parallel repositories receive three distinct reserved browser selectors", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    const projects = { demo: f.config.projects.demo };
    for (const name of ["other", "third"]) {
      const directory = join(f.directory, name);
      const cloned = spawnSync("/usr/bin/git", ["clone", "--quiet", "--local", f.repo, directory]);
      assert.equal(cloned.status, 0);
      const settings = structuredClone(f.config.projects.demo);
      settings.directory = directory;
      settings.verification[0].directory = directory;
      settings.executor.url = `http://127.0.0.1:${await port()}`;
      settings.executor.supervisor.runtime_directory = join(f.directory, `${name}-runtime`);
      projects[name] = settings;
    }
    f.config.projects = projects;
    f.config.browser_slots = ["Profile 1", "Profile 2", "Profile 3"];
    privateJSON(join(f.directory, "config.json"), f.config);
    f.setEvents(["demo", "other", "third"].map((name, index) => {
      const event = f.event(`browser-${index}`, "fixture slow");
      if (name !== "demo") event.summary = `[${name}] Synthetic verification`;
      return event;
    }));
    await f.start();
    await wait(() => new Set(f.query("SELECT event_id FROM event_instances WHERE phase='EXECUTING'").map((r) => r.event_id)).size === 3, 10_000);
    const results = await wait(() => {
      const rows = f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL");
      return rows.length === 3 ? rows.map((row) => JSON.parse(row.result)) : null;
    }, 15_000);
    assert.deepEqual(results.map((r) => r.status), ["SUCCEEDED", "SUCCEEDED", "SUCCEEDED"]);
    const selected = new Set();
    for (const settings of Object.values(projects)) {
      const state = JSON.parse(readFileSync(join(settings.executor.supervisor.runtime_directory, "data/synthetic-service.json")));
      const prompt = state.sessions[0].messages.find((message) => message.type === "user").text;
      const match = prompt.match(/BrowserSkill browser selector for this run: `([^`]+)`/);
      assert.ok(match, prompt);
      assert.ok(f.config.browser_slots.includes(match[1]));
      assert.ok(prompt.includes(`--browser "${match[1]}"`));
      selected.add(match[1]);
    }
    assert.equal(selected.size, 3);
  } finally { await f.close(); }
});

test("discovery continues during execution and two alias-routed tasks retain separate original sessions", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.config.projects.alias = structuredClone(f.config.projects.demo);
    privateJSON(join(f.directory, "config.json"), f.config);
    f.setEvents([f.event("first", "fixture slow")]); await f.start();
    await wait(() => f.query("SELECT phase FROM event_instances WHERE event_id='first'")[0]?.phase === "EXECUTING");
    const calendar = JSON.parse(readFileSync(join(f.directory, "calendar.json")));
    const second = f.event("second", "fixture success"); second.summary = "[alias] Second verification";
    calendar.events.push(second);
    privateJSON(join(f.directory, "calendar.json"), calendar);
    await wait(() => f.query("SELECT event_id FROM event_instances WHERE event_id='second'").length === 1, 1500);
    const results = await wait(() => {
      const rows = f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL");
      return rows.length === 2 ? rows.map((r) => JSON.parse(r.result)) : null;
    });
    assert.deepEqual(results.map((r) => r.status), ["SUCCEEDED", "SUCCEEDED"]);
    assert.notEqual(results[0].session_id, results[1].session_id);
    assert.equal(results[1].project, "alias");
    const state = JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json")));
    assert.equal(state.prompts, 2); assert.equal(state.shells, 2);
  } finally { await f.close(); }
});

test("real locked OpenCode executes the entire automatic path against a local deterministic provider", {
  timeout: 90_000, skip: !process.env.AUTOCAL_REAL_OPENCODE,
}, async () => {
  const f = await fixture();
  const model = "autocal-offline-fullchain";
  let requests = 0;
  let handoffRequest;
  const provider = createHTTPServer(async (request, response) => {
    let text = ""; for await (const chunk of request) text += chunk;
    assert.equal(request.url, "/api/v1/chat/completions");
    assert.equal(JSON.parse(text).model, model);
    if(text.includes("AutoCal handoff evidence"))handoffRequest=JSON.parse(text);
    requests++;
    response.writeHead(200, { "content-type": "text/event-stream" });
    for (const [delta, finish] of [[{ role: "assistant", content: "Deterministic local fixture finished; run registered verification independently." }, null], [{}, "stop"]]) {
      response.write(`data: ${JSON.stringify({ id: "synthetic", object: "chat.completion.chunk", created: 1, model,
        choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`);
    }
    response.end("data: [DONE]\n\n");
  });
  provider.listen(0, "127.0.0.1"); await once(provider, "listening");
  try {
    f.config.projects.demo.executor.supervisor.executable = process.env.AUTOCAL_REAL_OPENCODE;
    f.config.projects.demo.verification[0].program="/usr/bin/printf";
    f.config.projects.demo.verification[0].args=["autocal-independent-shell-marker\\n"];
    f.config.projects.demo.executor.model = { providerID: "openrouter", id: model };
    privateJSON(join(f.directory, "config.json"), f.config);
    for (const name of ["runtime", "runtime/config", "runtime/config/opencode"]) mkdirSync(join(f.directory, name), { mode: 0o700 });
    privateJSON(join(f.directory, "runtime/config/opencode/opencode.json"), {
      model: `openrouter/${model}`, small_model: `openrouter/${model}`, enabled_providers: ["openrouter"],
      provider: { openrouter: { options: { apiKey: "synthetic-no-credential", baseURL: `http://127.0.0.1:${provider.address().port}/api/v1` },
        models: { [model]: { name: model, limit: { context: 1048576, output: 1024 } } } } },
      permissions: [{ action: "*", resource: "*", effect: "deny" }],
    });
    f.setEvents([f.event("real-local", "fixture success")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result, 50_000));
    assert.equal(result.status, "SUCCEEDED", `${JSON.stringify(result)}\n${f.log()}`);
    assert.equal(result.checks[0].exit, 0); assert.match(result.checks[0].tool_call_id, /^msg_/);
    assert.equal(result.stop_verified, true); assert.ok(requests > 0);
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase!='DELIVERED'").length === 0);
    await f.stop(); await f.start();
    assert.equal((await (await f.request(`/api/session/${result.session_id}`)).json()).data.id, result.session_id);
    assert.equal(f.query("SELECT COUNT(*) AS count FROM scheduled_runs")[0].count, 1);
    const unchanged=f.query("SELECT result FROM scheduled_runs")[0].result;
    assert.equal((await f.request(`/api/session/${result.session_id}/prompt`,{
      method:"POST",body:JSON.stringify({text:"Which registered checks actually ran?"}),
    })).status,200);
    await wait(()=>handoffRequest);
    const visible=JSON.stringify(handoffRequest.messages);
    assert.ok(visible.includes("AutoCal handoff evidence")&&visible.includes("SUCCEEDED"));
    assert.ok(visible.includes(result.checks[0].tool_call_id),"actual provider request receives verified external shell evidence");
    assert.ok(!visible.includes("autocal-independent-shell-marker"),"shell-only output is not model-visible conversation context");
    await wait(()=>f.query("SELECT count(*) n FROM completed_runs")[0].n===2,30_000);
    assert.equal(f.query("SELECT result FROM scheduled_runs")[0].result,unchanged);
  } finally {
    await f.close();
    provider.closeAllConnections();
    await new Promise((resolve) => provider.close(resolve));
  }
});

test("dirty automatic admission auto-commits leftover changes, preserves files, and runs the task", { timeout: 40_000 }, async () => {
  const f = await fixture();
  try {
    const before = spawnSync("/usr/bin/git", ["-C", f.repo, "rev-parse", "HEAD"], { encoding: "utf8" }).stdout.trim();
    writeFileSync(join(f.repo, "untracked"), "preserve");
    f.setEvents([f.event("dirty", "fixture success")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "SUCCEEDED", JSON.stringify(result));
    assert.notEqual(result.session_id, null);
    assert.equal(readFileSync(join(f.repo, "untracked"), "utf8"), "preserve");
    const after = spawnSync("/usr/bin/git", ["-C", f.repo, "rev-parse", "HEAD"], { encoding: "utf8" }).stdout.trim();
    assert.notEqual(after, before);
    assert.equal(spawnSync("/usr/bin/git", ["-C", f.repo, "status", "--porcelain"], { encoding: "utf8" }).stdout, "");
    const evidence = JSON.parse(f.query("SELECT evidence FROM scheduled_runs WHERE result IS NOT NULL")[0].evidence);
    assert.equal(evidence.auto_commit, after);
    assert.equal(result.git.before, after);
  } finally { await f.close(); }
});

test("free text outside exact configured coverage is UNVERIFIED, not model-declared success", { timeout: 40_000 }, async () => {
  const f = await fixture();
  try {
    const event = f.event("uncovered", "fixture success");
    event.summary = "[demo] Also guarantee an uncheckable visual requirement";
    f.setEvents([event]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "UNVERIFIED"); assert.equal(result.checks.length, 1); assert.equal(result.stop_verified, true);
  } finally { await f.close(); }
});

test("low-disk maintenance removes stale terminal workspaces, artifacts, and tmp/cache but keeps fresh files", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    f.setEvents([f.event("cleanup", "fixture success")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "SUCCEEDED", f.log());
    await wait(() => f.query("SELECT * FROM delivery_outbox WHERE phase NOT IN ('DELIVERED','DISABLED','NOT_CLAIMED')").length === 0);
    await f.stop();
    const database = new DatabaseSync(join(f.config.state_directory, "gate.sqlite"));
    try {
      database.prepare("UPDATE scheduled_runs SET updated_ms=? WHERE run_id=?")
        .run(Date.now() - 40 * 86_400_000, result.run_id);
      // Older terminal rows whose workspaces are already gone must not starve
      // the real stale workspace beyond the LIMIT 128 cleanup window.
      const insertDummy = database.prepare(
        "INSERT INTO scheduled_runs(run_id,evidence,result,created_ms,updated_ms) VALUES(?,'{}','{\\\"status\\\":\\\"REJECTED\\\"}',?,?)",
      );
      const older = Date.now() - 50 * 86_400_000;
      for (let i = 0; i < 130; i += 1) {
        insertDummy.run(i.toString(16).padStart(32, "0"), older, older);
      }
    } finally { database.close(); }
    const staleWorkspace = join(f.config.state_directory, "workspaces", result.run_id);
    const staleArtifacts = join(f.config.state_directory, "artifacts", result.run_id);
    mkdirSync(staleWorkspace, { recursive: true });
    mkdirSync(staleArtifacts, { recursive: true });
    writeFileSync(join(staleWorkspace, "intermediate.txt"), "stale workspace copy");
    writeFileSync(join(staleArtifacts, "old-screenshot.png"), "stale artifact");
    const runtimeTmp = join(f.directory, "runtime", "tmp");
    mkdirSync(runtimeTmp, { recursive: true });
    const oldTmp = join(runtimeTmp, "stale.tmp");
    const freshTmp = join(runtimeTmp, "fresh.tmp");
    writeFileSync(oldTmp, "old temp");
    writeFileSync(freshTmp, "fresh temp");
    const past = new Date(Date.now() - 10 * 86_400_000);
    utimesSync(oldTmp, past, past);
    await f.start({
      AUTOCAL_FIXTURE_DISK_LOW_WATER_BYTES: String(Number.MAX_SAFE_INTEGER),
      AUTOCAL_FIXTURE_DISK_TARGET_BYTES: String(Number.MAX_SAFE_INTEGER),
      AUTOCAL_FIXTURE_DISK_MAINTENANCE_INTERVAL_MS: "50",
    });
    await wait(() => !existsSync(staleWorkspace) && !existsSync(staleArtifacts) && !existsSync(oldTmp), 15_000);
    assert.ok(existsSync(freshTmp), "fresh temp file must remain");
    const serviceLog = readFileSync(join(f.config.state_directory, "service.jsonl"), "utf8");
    const cleanups = serviceLog.trim().split("\n").map((line) => JSON.parse(line))
      .filter((entry) => entry.event === "disk_cleanup");
    assert.ok(cleanups.length > 0, serviceLog);
    const reports = cleanups.map((entry) => JSON.parse(entry.detail));
    const sum = (field) => reports.reduce((total, report) => total + report[field], 0);
    assert.equal(sum("workspace_directories_removed"), 1);
    assert.equal(sum("artifact_directories_removed"), 1);
    assert.equal(sum("tmp_entries_removed"), 1);
  } finally { await f.close(); }
});

test("interrupted PREPARING/DISPATCHING windows recover without duplicate sessions or prompts", { timeout: 90_000 }, async () => {
  for (const stage of [
    "after_session_created",
    "after_session_persisted",
    "after_prompt_accepted",
    "after_dispatching_save",
  ]) {
    const f = await fixture();
    try {
      f.setEvents([f.event(`recover-${stage}`, "fixture success")]);
      await f.start({ AUTOCAL_FIXTURE_FAULT_STAGE: stage });
      const result = JSON.parse(await wait(
        () => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result,
        30_000,
      ));
      assert.equal(result.status, "SUCCEEDED", `${stage}\n${f.log()}`);
      assert.equal(result.stop_verified, true);
      const persisted = JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json")));
      assert.equal(persisted.prompts, 1, `${stage}: exactly one prompt submission`);
      assert.equal(persisted.sessions.length, 1, `${stage}: no duplicate session`);
      assert.equal(f.query("SELECT phase FROM event_instances")[0].phase, "SUCCEEDED");
      const serviceLog = readFileSync(join(f.config.state_directory, "service.jsonl"), "utf8");
      assert.match(serviceLog, /admission_candidate_failed/);
      assert.match(serviceLog, /fixture fault after /);
    } finally { await f.close(); }
  }
});

test("persistent PREPARING and DISPATCHING recovery failures hit bounded timeouts", { timeout: 60_000 }, async () => {
  const preparing = await fixture();
  try {
    preparing.setEvents([preparing.event("stuck-preparing", "fixture success")]);
    await preparing.start({
      AUTOCAL_FIXTURE_FAULT_STAGE: "after_session_persisted,recovery_preparing_blocked:always",
      AUTOCAL_FIXTURE_RECOVERY_TIMEOUT_MS: "1200",
    });
    const result = JSON.parse(await wait(
      () => preparing.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result,
      15_000,
    ));
    assert.equal(result.status, "FAILED", preparing.log());
    assert.equal(result.reason, "preparation_recovery_timeout");
    assert.equal(result.stop_verified, true);
    assert.equal(preparing.query("SELECT * FROM repository_leases").length, 0);
    assert.match(readFileSync(join(preparing.config.state_directory, "service.jsonl"), "utf8"), /preparation_recovery_timeout/);
  } finally { await preparing.close(); }

  const dispatching = await fixture();
  try {
    dispatching.setEvents([dispatching.event("stuck-dispatching", "fixture success")]);
    await dispatching.start({
      AUTOCAL_FIXTURE_FAULT_STAGE: "after_dispatching_save,recovery_dispatching_blocked:always",
      AUTOCAL_FIXTURE_RECOVERY_TIMEOUT_MS: "1200",
    });
    const result = JSON.parse(await wait(
      () => dispatching.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result,
      15_000,
    ));
    assert.equal(result.status, "NEEDS_REVIEW", dispatching.log());
    assert.equal(result.reason, "submission_delivery_unknown_no_retry");
    assert.equal(result.stop_verified, true);
    assert.equal(dispatching.query("SELECT phase FROM event_instances")[0].phase, "NEEDS_REVIEW");
    assert.equal(dispatching.query("SELECT * FROM repository_leases").length, 0);
    assert.ok(dispatching.query("SELECT phase FROM supervisor_generations").every((row) => row.phase === "STOPPED"));
    const persisted = JSON.parse(readFileSync(join(dispatching.directory, "runtime/data/synthetic-service.json")));
    assert.equal(persisted.prompts ?? 0, 0, "undelivered DISPATCHING must not invent a prompt");
    assert.match(readFileSync(join(dispatching.config.state_directory, "service.jsonl"), "utf8"), /dispatch_recovery_timeout/);
  } finally { await dispatching.close(); }
});

test("delivery-lost prompt is never resent, retires the generation/lease, and has visible NEEDS_REVIEW", { timeout: 40_000 }, async () => {
  const f = await fixture();
  try {
    f.setEvents([f.event("unknown", "fixture lost response")]); await f.start();
    const result = JSON.parse(await wait(() => f.query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL")[0]?.result));
    assert.equal(result.status, "NEEDS_REVIEW");
    assert.equal(result.reason, "submission_delivery_unknown_no_retry");
    assert.equal(result.stop_verified, true);
    assert.equal(f.query("SELECT * FROM repository_leases").length, 0);
    assert.ok(f.query("SELECT phase FROM supervisor_generations").every((row) => row.phase === "STOPPED"));
    assert.equal((await (await f.request("/autocal/repository")).json()).blocked, false);
    assert.equal(JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json"))).prompts, 1);
    await sleep(1200);
    assert.equal(JSON.parse(readFileSync(join(f.directory, "runtime/data/synthetic-service.json"))).prompts, 1, "lost prompt is never replayed");
    f.setEvents([f.event("after-unknown", "fixture success")]);
    const next = JSON.parse(await wait(() => {
      const rows = f.query("SELECT result FROM scheduled_runs WHERE run_id != '" + result.run_id + "' ORDER BY rowid DESC LIMIT 1");
      return rows[0]?.result;
    }));
    assert.equal(next.status, "SUCCEEDED", f.log());
  } finally { await f.close(); }
});

test("service periodically backs up future events read-only and CLI restore only recreates missing events", { timeout: 60_000 }, async () => {
  const f = await fixture();
  try {
    const start = Date.now() + 3_600_000;
    const future = f.event("future-1", "fixture success");
    future.summary = "[demo] Future appointment";
    future.start = { dateTime: new Date(start).toISOString(), timeZone: "Asia/Tokyo" };
    future.end = { dateTime: new Date(start + 3_600_000).toISOString(), timeZone: "Asia/Tokyo" };
    future.location = "Room 9";
    delete future.description;
    f.setEvents([future]);
    await f.start();
    const latest = join(f.config.state_directory, "calendar-backups", "latest.json");
    const snapshot = await wait(() => {
      if (!existsSync(latest)) return null;
      const parsed = JSON.parse(readFileSync(latest));
      return parsed.event_count === 1 ? parsed : null;
    });
    assert.equal(snapshot.events[0].id, "future-1");
    assert.equal(snapshot.events[0].location, "Room 9");
    const untouched = JSON.parse(readFileSync(join(f.directory, "calendar.json"))).events[0];
    assert.deepEqual(untouched.extendedProperties ?? undefined, undefined, "backup must not write Calendar");
    await f.stop();

    // Simulate Calendar data loss, then explicitly restore via the CLI.
    f.setEvents([]);
    const binary = join(root, "target/debug/autocal");
    const configPath = join(f.directory, "config.json");
    const plan = spawnSync(binary, ["backup", "restore", "plan", "--config", configPath, "--fixture", f.directory], { encoding: "utf8" });
    assert.equal(plan.status, 0, plan.stderr);
    const planned = JSON.parse(plan.stdout);
    assert.equal(planned.missing_count, 1);
    assert.equal(planned.snapshot_is_stale, false);
    const apply = spawnSync(binary, ["backup", "restore", "apply", "--config", configPath, "--fixture", f.directory,
      "--operator", "fixture", "--reason", "simulated loss", "--evidence", "calendar emptied",
      "--confirm-calendar", f.config.calendar_id, "--confirm-missing", "1"], { encoding: "utf8" });
    assert.equal(apply.status, 0, apply.stderr);
    assert.equal(JSON.parse(apply.stdout).status, "COMPLETE");
    const calendar = JSON.parse(readFileSync(join(f.directory, "calendar.json")));
    assert.equal(calendar.events.length, 1);
    const restored = calendar.events[0];
    assert.match(restored.id, /^autocalrestore/);
    assert.equal(restored.summary, "[demo] Future appointment");
    assert.equal(restored.location, "Room 9");
    assert.equal(restored.end.dateTime, future.end.dateTime);
    assert.ok(restored.extendedProperties.private["autocal.restore_id"]);
    const replay = spawnSync(binary, ["backup", "restore", "plan", "--config", configPath, "--fixture", f.directory], { encoding: "utf8" });
    assert.equal(replay.status, 0, replay.stderr);
    const replayed = JSON.parse(replay.stdout);
    assert.equal(replayed.missing_count, 0);
    assert.equal(replayed.already_restored, 1);
  } finally { await f.close(); }
});
