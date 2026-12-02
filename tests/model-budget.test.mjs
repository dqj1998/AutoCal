import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { reserveSubmission, approvedModel } from "../scripts/m0-budget.mjs";

test("durable additional-task intents count failed delivery and preserve the Telegram reservation", (t) => {
  const root = mkdtempSync(join(process.cwd(), ".autocal-budget-test-"));
  t.after(() => rmSync(root, { recursive: true }));
  writeFileSync(join(root, "approval.json"), JSON.stringify({
    model: approvedModel, additional_tasks: 3, reserved_for_telegram: 1,
  }));
  assert.equal(reserveSubmission(root, "browser", "/synthetic/browser.json"), 1);
  const first = readFileSync(join(root, "submission-1.json"), "utf8");
  assert.equal(reserveSubmission(root, "interrupt", "/synthetic/interrupt.json"), 2);
  assert.throws(() => reserveSubmission(root, "browser", "/synthetic/retry.json"), /exhausted/);
  assert.throws(() => reserveSubmission(root, "telegram", "/synthetic/live.json"), /offline acceptance/);
  assert.equal(readFileSync(join(root, "submission-1.json"), "utf8"), first);
});
