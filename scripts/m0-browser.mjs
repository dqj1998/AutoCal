import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { once } from "node:events";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { ListRootsRequestSchema } from "@modelcontextprotocol/sdk/types.js";

async function probe() {
  assert.equal(
    process.platform,
    "darwin",
    "browser isolation probe requires macOS",
  );
  const workspace = fileURLToPath(new URL("../", import.meta.url));
  const modules = join(workspace, "node_modules");
  const browsers = join(workspace, "target", "m0-browsers");
  const trustedAccount = process.argv[2] === "--trusted-account";
  assert.ok(
    process.argv.length === 2 ||
      (process.argv.length === 3 &&
        (process.argv[2] === "--install" || trustedAccount)),
    "Usage: node scripts/m0-browser.mjs [--install | --trusted-account]",
  );
  if (trustedAccount) {
    assert.ok(
      process.getuid() !== 0 && process.getuid() === process.geteuid(),
      "--trusted-account refuses root or a changed effective UID",
    );
    console.log(
      "TRUSTED ACCOUNT: no OS-enforced project or credential isolation; Chromium sandbox remains enabled",
    );
  }
  if (process.argv[2] === "--install") {
    const installed = spawnSync(
      process.execPath,
      [join(modules, "playwright", "cli.js"), "install", "chromium"],
      {
        env: { ...process.env, PLAYWRIGHT_BROWSERS_PATH: browsers },
        stdio: "inherit",
        cwd: workspace,
      },
    );
    if (installed.error) throw installed.error;
    assert.equal(
      installed.status,
      0,
      `browser installation failed (signal: ${installed.signal})`,
    );
    return;
  }
  process.env.PLAYWRIGHT_BROWSERS_PATH = browsers;
  const { chromium } = await import("playwright");
  const executable = chromium.executablePath();
  assert.ok(
    existsSync(executable),
    "Browser missing; run npm run m0:browser:install",
  );
  const root = realpathSync(mkdtempSync(join(tmpdir(), "acb-")));
  const project = join(root, "project");
  const artifacts = join(root, "artifacts");
  const runtime = join(root, "runtime");
  const scheduler = join(root, "scheduler");
  const client = new Client(
    { name: "autocal-m0", version: "0.1.0" },
    {
      capabilities: { roots: { listChanged: false } },
    },
  );
  const server = createServer((_request, response) => {
    response.writeHead(200, { "Content-Type": "text/html" });
    response.end(
      "<!doctype html><title>AutoCal M0</title><h1>AutoCal synthetic browser probe</h1>",
    );
  });
  let listening = false;
  let connected = false;
  let diagnostics = "";
  const controller = new AbortController();
  const interrupt = () =>
    controller.abort(new Error("browser probe interrupted"));
  process.on("SIGINT", interrupt);
  process.on("SIGTERM", interrupt);
  try {
    for (const directory of [
      project,
      artifacts,
      runtime,
      scheduler,
      join(runtime, "home"),
      join(runtime, "tmp"),
    ]) {
      mkdirSync(directory);
    }
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    listening = true;
    const port = server.address().port;
    const profile = join(root, "browser.sb");
    const config = join(runtime, "mcp.json");
    writeFileSync(
      config,
      JSON.stringify({ browser: { browserName: "chromium" } }),
    );
    writeFileSync(
      profile,
      readFileSync(
        new URL("../sandbox/m0-filesystem.sb", import.meta.url),
        "utf8",
      ) +
        `\n(allow file-read* (subpath ${JSON.stringify(modules)}) (subpath ${JSON.stringify(browsers)}))\n` +
        '(allow mach-register (global-name-prefix "org.chromium.Chromium.MachPortRendezvousServer."))\n' +
        '(allow network-bind network-inbound network-outbound (subpath (param "RUNTIME")))\n' +
        `(allow network-outbound (remote ip "localhost:${port}"))\n`,
    );
    const boundaryArgs = trustedAccount
      ? []
      : [
          "-D",
          `PROJECT=${project}`,
          "-D",
          `ARTIFACTS=${artifacts}`,
          "-D",
          `RUNTIME=${runtime}`,
          "-D",
          `EXECUTABLE=${process.execPath}`,
          "-f",
          profile,
          process.execPath,
        ];
    const transport = new StdioClientTransport({
      command: trustedAccount ? process.execPath : "/usr/bin/sandbox-exec",
      args: [
        ...boundaryArgs,
        join(modules, "@playwright", "mcp", "cli.js"),
        "--headless",
        "--isolated",
        "--sandbox",
        "--block-service-workers",
        "--config",
        config,
        "--output-dir",
        artifacts,
        "--viewport-size",
        "640x480",
        "--allowed-origins",
        `http://127.0.0.1:${port}`,
        "--timeout-navigation",
        "10000",
        "--timeout-action",
        "5000",
      ],
      cwd: project,
      env: {
        PATH: "/usr/bin:/bin",
        HOME: join(runtime, "home"),
        TMPDIR: join(runtime, "tmp"),
        PWTEST_SOCKETS_DIR: runtime,
        PLAYWRIGHT_BROWSERS_PATH: browsers,
        DEBUG: "pw:browser",
      },
      stderr: "pipe",
    });
    transport.stderr?.on("data", (chunk) => {
      diagnostics = (diagnostics + chunk.toString()).slice(-65536);
    });
    client.setRequestHandler(ListRootsRequestSchema, () => ({
      roots: [project, artifacts].map((path) => ({
        uri: pathToFileURL(path).href,
      })),
    }));
    await client.connect(transport, {
      timeout: 15000,
      signal: controller.signal,
    });
    connected = true;
    async function tool(name, args) {
      const result = await client.callTool(
        { name, arguments: args },
        undefined,
        {
          timeout: 20000,
          signal: controller.signal,
        },
      );
      if (result.isError) {
        const text = result.content
          .filter((item) => item.type === "text")
          .map((item) => item.text)
          .join("\n");
        const startup = diagnostics
          .split("\n")
          .filter((line) =>
            /launched.*pid=|FATAL|bootstrap_check_in|sandbox_init|Operation not permitted/.test(
              line,
            ),
          )
          .slice(-12)
          .join("\n");
        throw new Error(`${name}: ${text.slice(0, 1500)}\n${startup}`);
      }
      return result;
    }
    await tool("browser_navigate", { url: `http://127.0.0.1:${port}/` });
    const snapshot = await tool("browser_snapshot", {});
    assert.ok(
      snapshot.content.some(
        (item) =>
          item.type === "text" &&
          item.text.includes("AutoCal synthetic browser probe"),
      ),
      "browser did not render the synthetic page",
    );
    await tool("browser_take_screenshot", { type: "png" });
    const screenshots = readdirSync(artifacts).filter((name) =>
      name.endsWith(".png"),
    );
    assert.equal(
      screenshots.length,
      1,
      "expected exactly one screenshot in this run's artifact directory",
    );
    const image = readFileSync(join(artifacts, screenshots[0]));
    assert.deepEqual(
      image.subarray(0, 8),
      Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    );
    assert.equal(image.readUInt32BE(16), 640);
    assert.equal(image.readUInt32BE(20), 480);
    const outside = join(scheduler, "forbidden.png");
    const denied = await client.callTool(
      {
        name: "browser_take_screenshot",
        arguments: { type: "png", filename: outside },
      },
      undefined,
      { timeout: 10000, signal: controller.signal },
    );
    assert.equal(
      denied.isError,
      true,
      "MCP did not reject an out-of-run screenshot path",
    );
    assert.equal(
      existsSync(outside),
      false,
      "MCP wrote an unauthorized screenshot",
    );
  } finally {
    try {
      try {
        if (connected) {
          const closed = await client.callTool(
            { name: "browser_close", arguments: {} },
            undefined,
            { timeout: 5000 },
          );
          assert.notEqual(
            closed.isError,
            true,
            "MCP failed to close its browser",
          );
        }
      } finally {
        await client.close();
      }
    } finally {
      try {
        if (listening) {
          server.closeAllConnections();
          await new Promise((resolve, reject) =>
            server.close((error) => (error ? reject(error) : resolve())),
          );
        }
      } finally {
        process.off("SIGINT", interrupt);
        process.off("SIGTERM", interrupt);
        rmSync(root, { recursive: true });
      }
    }
  }
  assert.ok(connected, "MCP transport was not connected");
  console.log(
    `PASS: ${trustedAccount ? "trusted-account" : "outer-sandbox"} Playwright MCP, Chromium sandbox enabled, synthetic DOM and per-run 640x480 PNG`,
  );
  if (trustedAccount) {
    console.log(
      "NOT PROVIDED: OS-enforced cross-project, credential or other-run isolation",
    );
  }
  console.log(
    "NOT VERIFIED: model-driven browser use or integration with the live Bot",
  );
}

try {
  await probe();
} catch (error) {
  console.error(`M0 browser probe FAILED: ${error.message}`);
  process.exitCode = 1;
}
