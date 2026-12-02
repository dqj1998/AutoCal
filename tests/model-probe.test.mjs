import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { prepareModelTest, readBrowserScreenshot } from "../scripts/m0-model.mjs";

function fixture(t) {
  const root = mkdtempSync(join(process.cwd(), ".autocal-model-test-"));
  t.after(() => rmSync(root, { recursive: true }));
  const config = join(root, "config");
  const data = join(root, "data");
  const project = join(root, "project");
  for (const directory of [config, data, project]) mkdirSync(directory);
  const settings = {
    model: "openrouter/deepseek/deepseek-v4.1-flash-1017",
    configFile: join(root, "original-config.json"),
    authFile: join(root, "original-auth.json"),
    recordFile: join(root, "result.json"),
  };
  writeFileSync(settings.configFile, JSON.stringify({
    model: "other/private", plugin: ["not-for-this-test"], mcp: { private: {} },
    provider: { unrelated: { options: { apiKey: "unrelated-fixture-key" } } },
  }));
  writeFileSync(settings.authFile, JSON.stringify({
    openrouter: { type: "api", key: "synthetic-openrouter-key" },
    unrelated: { type: "api", key: "unrelated-fixture-key" },
  }));
  const path = join(root, "settings.json");
  writeFileSync(path, JSON.stringify(settings));
  const model = prepareModelTest(path, config, data);
  return { model, path, config, data, project, settings,
    record: () => JSON.parse(readFileSync(settings.recordFile, "utf8")) };
}

test("isolated model profile excludes unrelated credentials/plugins and refuses a reused intent record", (t) => {
  const f = fixture(t);
  const config = JSON.parse(readFileSync(join(f.config, "opencode.json"), "utf8"));
  const auth = JSON.parse(readFileSync(join(f.data, "auth.json"), "utf8"));
  assert.deepEqual(Object.keys(config.provider), ["openrouter"]);
  assert.equal(config.plugin, undefined);
  assert.equal(config.mcp, undefined);
  assert.deepEqual(auth, { openrouter: { type: "api", key: "synthetic-openrouter-key" } });
  assert.throws(() => prepareModelTest(f.path, f.config, f.data), { code: "EEXIST" });
  assert.equal(f.record().submissions, 0);
  assert.ok(!JSON.stringify(f.record()).includes("synthetic-openrouter-key"));
  assert.throws(() => prepareModelTest(f.path, f.config, f.data, { project: f.project }),
    /current model CLI requires purpose/);
});

function executor(f, { lost = false, contents = "AUTOCAL_M0_EXECUTED\n" } = {}) {
  let submissions = 0;
  let interrupts = 0;
  return {
    counts: () => ({ submissions, interrupts }),
    arguments: {
      sessionPath: "/api/session/ses-test", sessionID: "ses-test", project: f.project,
      signal: new AbortController().signal,
      request: async (path, options) => {
        assert.equal(path, "/api/session/ses-test");
        assert.deepEqual(JSON.parse(options.body).permissions.map((rule) => [rule.action, rule.resource, rule.effect]), [
          ["*", "*", "deny"], ["edit", "marker.txt", "allow"], ["read", "marker.txt", "allow"],
        ]);
        return new Response(null, { status: 204 });
      },
      json: async (path) => {
        if (path.endsWith("/permission")) return { data: [] };
        if (path.includes("/message?")) return { data: [
          { type: "assistant", model: f.model.model, time: { completed: Date.now() },
            content: [{ type: "tool", id: "tool-test", name: "write", state: { status: "completed" } }] },
          { type: "idle", outcome: "succeeded", time: { created: Date.now() } },
        ] };
        if (path === "/api/session/active") return { data: {} };
        assert.equal(path, "/api/session/ses-test");
        return { data: { model: f.model.model, cost: 0 } };
      },
      throughGateway: async (path) => {
        if (path.endsWith("/interrupt")) {
          interrupts++;
          return new Response(null, { status: 204 });
        }
        assert.equal(path, "/api/session/ses-test/prompt");
        submissions++;
        assert.equal(f.record().state, "SUBMITTING");
        if (lost) throw new Error("synthetic lost response");
        writeFileSync(join(f.project, "marker.txt"), contents);
        return Response.json({ data: { id: "msg-test" } });
      },
    },
  };
}

test("ambiguous delivery records uncertainty and interrupts without resubmitting", async (t) => {
  const f = fixture(t);
  const fake = executor(f, { lost: true });
  await assert.rejects(f.model.run(fake.arguments), /synthetic lost response/);
  assert.deepEqual(fake.counts(), { submissions: 1, interrupts: 1 });
  assert.equal(f.record().state, "NEEDS_REVIEW");
});

test("a completed tool and successful session do not substitute for the exact artifact", async (t) => {
  const f = fixture(t);
  const fake = executor(f, { contents: "wrong marker" });
  await assert.rejects(f.model.run(fake.arguments), /acceptance marker/);
  assert.equal(f.record().state, "NEEDS_REVIEW");
});

test("verified output records model evidence without claiming zero billing or stopped processes", async (t) => {
  const f = fixture(t);
  const fake = executor(f);
  await f.model.run(fake.arguments);
  assert.equal(f.record().state, "PASSED_MODEL_WRITE");
  assert.equal(f.record().reported_cost_usd, null);
  assert.equal(f.record().server_processes_stopped, false);
  await assert.rejects(f.model.run(fake.arguments), /cannot be executed twice/);
  assert.deepEqual(fake.counts(), { submissions: 1, interrupts: 0 });
});

test("screenshot evidence uses the default generated artifact name, never a workspace fallback", (t) => {
  const f = fixture(t);
  const artifacts = join(f.project, "artifacts");
  mkdirSync(artifacts);
  const header = Buffer.alloc(24);
  Buffer.from("89504e470d0a1a0a", "hex").copy(header);
  header.writeUInt32BE(640, 16);
  header.writeUInt32BE(480, 20);
  writeFileSync(join(f.project, "browser.png"), header);
  assert.throws(() => readBrowserScreenshot(artifacts), /exactly one screenshot/);
  const screenshot = join(artifacts, "page-2026-12-01T00-00-00.png");
  writeFileSync(screenshot, header);
  assert.equal(readBrowserScreenshot(artifacts).screenshot, screenshot);
  writeFileSync(join(artifacts, "second.png"), header);
  assert.throws(() => readBrowserScreenshot(artifacts), /exactly one screenshot/);
});
