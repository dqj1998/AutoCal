import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import test from "node:test";

const script = new URL("../scripts/m0-browser.mjs", import.meta.url);
const macOS = { skip: process.platform !== "darwin" };

test(
  "the abandoned identity flag is rejected instead of enabling trusted execution",
  macOS,
  () => {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(script), "--identity"],
      {
        encoding: "utf8",
        timeout: 10000,
        env: { PATH: "/usr/bin:/bin" },
      },
    );
    if (result.error) throw result.error;
    assert.equal(result.status, 1);
    assert.match(result.stderr, /Usage:.*--trusted-account/);
    assert.doesNotMatch(result.stdout, /TRUSTED ACCOUNT|PASS:/);
  },
);

for (const [label, uid, euid] of [
  ["root", 0, 0],
  ["changed effective UID", 501, 502],
]) {
  test(`trusted execution refuses ${label} before launching MCP`, macOS, () => {
    const result = spawnSync(
      process.execPath,
      [
        "--input-type=module",
        "-e",
        `
      process.getuid = () => ${uid};
      process.geteuid = () => ${euid};
      process.argv = [process.execPath, ${JSON.stringify(fileURLToPath(script))}, "--trusted-account"];
      await import(${JSON.stringify(script.href)});
    `,
      ],
      {
        encoding: "utf8",
        timeout: 10000,
        env: { PATH: "/usr/bin:/bin" },
      },
    );
    if (result.error) throw result.error;
    assert.equal(result.status, 1);
    assert.match(result.stderr, /refuses root or a changed effective UID/);
    assert.doesNotMatch(result.stdout, /TRUSTED ACCOUNT|PASS:/);
  });
}
