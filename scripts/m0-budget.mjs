import assert from "node:assert/strict";
import { closeSync, fsyncSync, lstatSync, openSync, readFileSync, writeFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";

export const approvedModel = "openrouter/deepseek/deepseek-v4.1-flash-1017";

export function reserveSubmission(directory, purpose, recordFile) {
  assert.ok(isAbsolute(directory), "absolute approval directory required");
  const stat = lstatSync(directory);
  assert.ok(stat.isDirectory() && stat.uid === process.getuid() && (stat.mode & 0o077) === 0,
    "approval directory must be private, owned and not a symlink");
  const approval = JSON.parse(readFileSync(join(directory, "approval.json"), "utf8"));
  assert.equal(approval.model, approvedModel);
  assert.equal(approval.additional_tasks, 3);
  assert.equal(approval.reserved_for_telegram, 1);
  assert.ok(["browser", "interrupt"].includes(purpose), "only offline acceptance purposes enabled");
  // An exclusive, immutable slot is the intent. Ambiguous or failed submissions still consume it.
  for (let slot = 1; slot <= 2; slot++) {
    let file;
    try { file = openSync(join(directory, `submission-${slot}.json`), "wx", 0o600); }
    catch (error) {
      if (error.code === "EEXIST") continue;
      throw error;
    }
    try {
      writeFileSync(file, JSON.stringify({
        slot, purpose, record_file: recordFile, model: approvedModel,
        intent_at: new Date().toISOString(), delivery: "unknown-until-receipt",
      }) + "\n");
      fsyncSync(file);
    } finally { closeSync(file); }
    const parent = openSync(directory, "r");
    try { fsyncSync(parent); } finally { closeSync(parent); }
    return slot;
  }
  throw new Error("offline model allowance exhausted; third task reserved for separately approved Telegram");
}
