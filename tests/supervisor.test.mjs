import assert from "node:assert/strict";
import { test } from "node:test";
import { chmodSync, mkdirSync, writeFileSync, readFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { supervisedFixture } from "../scripts/m0-supervised-harness.mjs";
import { randomUUID } from "node:crypto";
import { spawnSync } from "node:child_process";

async function syntheticFixture() {
  const target = fileURLToPath(new URL("../target/", import.meta.url));
  mkdirSync(target, { recursive: true });
  const executable = join(target, `synthetic-executor-${randomUUID()}.mjs`);
  writeFileSync(executable, `#!${process.execPath}\nimport ${JSON.stringify(new URL("./supervisor-executor.mjs", import.meta.url).href)};\n`);
  chmodSync(executable, 0o700);
  const fixture = await supervisedFixture(executable);
  return { fixture, executable };
}

test("actual writable Bot controller and automatic entry share owned lifecycle exclusion", {
  timeout: 45_000,
  skip: !process.env.AUTOCAL_M0_BOT_CONTROLLER,
}, async () => {
  const { AutoCalController } = await import(pathToFileURL(process.env.AUTOCAL_M0_BOT_CONTROLLER));
  const { fixture, executable } = await syntheticFixture();
  const session = "/api/session/ses_fixture";
  try {
    await fixture.start();
    const config = JSON.parse(readFileSync(join(fixture.root, "coordinator.json"), "utf8"));
    const bot = new AutoCalController({
      coordinatorUrl: `http://${config.listen}`,
      coordinatorToken: config.token,
      projects: ["demo"],
      locale: "en",
      readOnly: false,
    }, { project: "demo", session: "ses_fixture" }, async () => {});
    await bot.preflight();
    const [automatic, manual] = await Promise.all([
      fixture.request(`${session}/prompt`, { method: "POST", body: JSON.stringify({ text: "wait" }) }),
      bot.handle("wait"),
    ]);
    assert.equal(Number(automatic.ok) + Number(manual.startsWith("Submission acknowledged")), 1);
    assert.equal(fixture.journal().leases, 1);
    assert.match(await bot.handle("second attempt"), /rejected|unknown/i);
    assert.equal((await fixture.request(`${session}/prompt`, {
      method: "POST", body: JSON.stringify({ text: "duplicate" }),
    })).status, 409);
    await bot.handle("/abort");
    await fixture.released();
    assert.match(await bot.handle("wait"), /^Submission acknowledged/);
    assert.equal((await fixture.request(`${session}/prompt`, {
      method: "POST", body: JSON.stringify({ text: "automatic while manual owns" }),
    })).status, 409);
    await bot.handle("/abort");
    await fixture.released();
    await fixture.stop();
    await assert.rejects(() => bot.handle("gateway unavailable"));
    await fixture.start();
    await bot.preflight();
    assert.equal((await fixture.json(session)).data.id, "ses_fixture");
  } finally {
    await fixture.close();
    unlinkSync(executable);
  }
});

test("supervised completion, actual descendants, acknowledgement refusal, restart and same session", { timeout: 90_000 }, async () => {
  const { fixture, executable } = await syntheticFixture();
  const session = "/api/session/ses_fixture";
  try {
    await fixture.start();
    const pid = (await fixture.json("/api/info", { direct: true })).pid;
    await fixture.json(`${session}/prompt`, { method: "POST", body: JSON.stringify({ text: "complete" }) });
    await fixture.released();
    assert.notEqual((await fixture.json("/api/info", { direct: true })).pid, pid);
    assert.equal((await fixture.json(session)).data.id, "ses_fixture");
    const heartbeat = readFileSync(join(fixture.project, "heartbeat"), "utf8");
    await sleep(150);
    assert.equal(readFileSync(join(fixture.project, "heartbeat"), "utf8"), heartbeat);
    await fixture.stop();
    await fixture.start();
    assert.ok((await fixture.json(`${session}/message`)).data.some((message) => message.type === "idle"));
    await fixture.json(`${session}/prompt`, { method: "POST", body: JSON.stringify({ text: "idle-only" }) });
    await sleep(500);
    assert.equal((await fixture.json("/autocal/repository")).blocked, true, "idle without this submission cannot release");
    writeFileSync(join(fixture.project, "ambiguous"), "active-state");
    await fixture.json(`${session}/interrupt`, { method: "POST" });
    await sleep(500);
    assert.equal((await fixture.json("/autocal/repository")).blocked, true, "interrupt ACK alone cannot release");
    unlinkSync(join(fixture.project, "ambiguous"));
    await fixture.released();
    await fixture.json(`${session}/prompt`, { method: "POST", body: JSON.stringify({ text: "wait" }) });
    await sleep(250);
    const blocked = await fixture.request(`${session}/prompt`, { method: "POST", body: JSON.stringify({ text: "duplicate" }) });
    assert.equal(blocked.status, 409);
    await fixture.json(`${session}/interrupt`, { method: "POST" });
    await fixture.released();
    await fixture.stop();
  } finally {
    await fixture.close();
    unlinkSync(executable);
  }
});

test("actual coordinator crash never adopts a surviving executor or replays unknown work", { timeout: 30_000 }, async () => {
  const { fixture, executable } = await syntheticFixture();
  let executor;
  try {
    await fixture.start();
    executor = (await fixture.json("/api/info", { direct: true })).pid;
    await fixture.json("/api/session/ses_fixture/prompt", { method: "POST", body: JSON.stringify({ text: "wait" }) });
    await sleep(200);
    await fixture.crash();
    await fixture.start(true);
    assert.equal((await fixture.json("/api/info", { direct: true })).pid, executor);
    assert.equal(fixture.journal().leases, 1);
    await fixture.json("/fixture/exit", { direct: true });
    for (let i = 0; i < 50; i++) {
      try { process.kill(executor, 0); } catch (error) { if (error.code === "ESRCH") break; throw error; }
      await sleep(50);
    }
    assert.throws(() => process.kill(executor, 0), { code: "ESRCH" });
    executor = undefined;
    await fixture.start(true);
    assert.equal(fixture.journal().leases, 1, "absence without durable quiescence cannot release");
  } finally {
    if (executor) await fixture.request("/fixture/exit", { direct: true }).catch(() => {});
    await fixture.close();
    unlinkSync(executable);
  }
});

test("actual crash during quiescent STOPPING recovers exact run and original session", { timeout: 30_000 }, async () => {
  const { fixture, executable } = await syntheticFixture();
  let succeeded = false;
  try {
    await fixture.start();
    const executor = (await fixture.json("/api/info", { direct: true })).pid;
    await fixture.json("/api/session/ses_fixture/prompt", { method: "POST", body: JSON.stringify({ text: "wait" }) });
    await sleep(200);
    await fixture.json("/api/session/ses_fixture/interrupt", { method: "POST" });
    let stopping;
    for (let i = 0; i < 150; i++) {
      stopping = fixture.journal().generations.at(-1);
      if (stopping.phase === "STOPPING") break;
      await sleep(10);
    }
    assert.equal(stopping.phase, "STOPPING");
    assert.equal(stopping.quiescent, 1);
    assert.equal(typeof stopping.run_id, "string");
    let exited = false;
    for (let i = 0; i < 80; i++) {
      const state = spawnSync("/bin/ps", ["-p", String(executor), "-o", "stat="], { encoding: "utf8" });
      if (state.status === 0 && state.stdout.trim().startsWith("Z")) { exited = true; break; }
      await sleep(5);
    }
    assert.ok(exited, "must crash after actual owned exit, not merely after stop intent");
    await fixture.crash();
    await sleep(150);
    await fixture.start();
    assert.equal(fixture.journal().leases, 0);
    assert.equal(fixture.journal().generations[0].phase, "STOPPED");
    assert.equal((await fixture.json("/api/session/ses_fixture")).data.id, "ses_fixture");
    await fixture.json("/api/session/ses_fixture/prompt", { method: "POST", body: JSON.stringify({ text: "complete" }) });
    await fixture.released();
    succeeded = true;
  } finally {
    if (!succeeded) await fixture.request("/fixture/exit", { direct: true }).catch(() => {});
    await fixture.close();
    unlinkSync(executable);
  }
});
