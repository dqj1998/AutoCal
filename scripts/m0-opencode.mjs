import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { isAbsolute, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { prepareModelTest } from "./m0-model.mjs";
import { trackOwnedProcesses } from "./m0-owned-processes.mjs";

const expectedVersion = "2.4.3";
const args = process.argv.slice(2);
const sandboxed = args.length === 2 && args[1] === "--sandbox";
const modelRun = args.length === 4 && args[1] === "--model-test" && isAbsolute(args[2]) && isAbsolute(args[3]);
const coordinated = modelRun || (args.length === 3 && args[1] === "--coordinator" && isAbsolute(args[2]));
if ((args.length !== 1 && !sandboxed && !coordinated) || typeof args[0] !== "string" || !isAbsolute(args[0])) {
  console.error("Usage: node scripts/m0-opencode.mjs /absolute/path/to/opencode [--sandbox | --coordinator /absolute/path/to/autocal | --model-test /absolute/path/to/autocal /absolute/path/to/private-settings.json]");
  process.exit(2);
}

const interrupted = new AbortController();
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.once(signal, () => interrupted.abort(new Error(`Interrupted by ${signal}`)));
}

async function unusedPort() {
  const listener = createServer();
  listener.listen(0, "127.0.0.1");
  await once(listener, "listening");
  const port = listener.address().port;
  await new Promise((resolve, reject) => listener.close((error) => error ? reject(error) : resolve()));
  return port;
}

async function stop(child) {
  if (!child?.pid || child.exitCode !== null || child.signalCode !== null) return;
  const exited = once(child, "exit");
  child.kill("SIGTERM");
  const timer = setTimeout(() => child.kill("SIGKILL"), 3000);
  try {
    await exited;
  } finally {
    clearTimeout(timer);
  }
}

async function probe(binary) {
  const scratch = fileURLToPath(new URL("../target/", import.meta.url));
  mkdirSync(scratch, { recursive: true });
  const root = realpathSync(mkdtempSync(join(scratch, "ac-")));
  const project = join(root, "project");
  const runtime = join(root, "runtime");
  const artifacts = join(root, "artifacts");
  const environment = {
    PATH: "/usr/bin:/bin",
    HOME: join(runtime, "home"),
    XDG_CONFIG_HOME: join(runtime, "config"),
    XDG_DATA_HOME: join(runtime, "data"),
    XDG_CACHE_HOME: join(runtime, "cache"),
    XDG_STATE_HOME: join(runtime, "state"),
    TMPDIR: join(runtime, "tmp"),
    SHELL: "/bin/sh",
    OPENCODE_SERVER_PASSWORD: randomBytes(32).toString("hex"),
    OPENCODE_DISABLE_MODELS_FETCH: "1",
    OPENCODE_DISABLE_AUTOUPDATE: "1",
    GIT_CONFIG_NOSYSTEM: "1",
  };
  let child;
  let coordinator;
  let modelTest;
  const owned = trackOwnedProcesses();
  try {
    mkdirSync(runtime);
    mkdirSync(artifacts);
    for (const key of ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "TMPDIR"]) {
      mkdirSync(environment[key]);
    }
    mkdirSync(project);
    mkdirSync(join(environment.XDG_CONFIG_HOME, "opencode"));
    writeFileSync(join(environment.XDG_CONFIG_HOME, "opencode", "opencode.json"),
      JSON.stringify({ permissions: [{ action: "*", resource: "*", effect: "deny" }] }));
    const version = spawnSync(binary, ["--version"], {
      cwd: root, env: environment, encoding: "utf8", timeout: 10000,
    });
    if (version.error) throw version.error;
    assert.equal(version.status, 0, "OpenCode version command failed");
    assert.equal(version.stdout.trim(), `opencode v${expectedVersion}`, "unverified OpenCode version");
    const resolved = {};
    for (const selector of ["db", "config", "data"]) {
      const paths = spawnSync(binary, ["debug", "paths", selector], {
        cwd: root, env: environment, encoding: "utf8", timeout: 10000,
      });
      if (paths.error) throw paths.error;
      assert.equal(paths.status, 0, `cannot resolve OpenCode ${selector} path`);
      const path = paths.stdout.trim();
      assert.ok(isAbsolute(path), `OpenCode ${selector} path is not absolute`);
      const inside = relative(root, path);
      assert.ok(inside.length > 0 && !inside.startsWith("..") && !isAbsolute(inside),
        `OpenCode ${selector} path escaped the disposable environment`);
      resolved[selector] = path;
    }
    if (modelRun) {
      mkdirSync(resolved.data, { recursive: true });
      modelTest = prepareModelTest(args[3], resolved.config, resolved.data, { project, artifacts, runtime });
      await modelTest.setup();
    }
    const git = spawnSync("/usr/bin/git", ["-c", "init.defaultBranch=main", "init", "--quiet", project], {
      cwd: root, env: environment, encoding: "utf8", timeout: 10000,
    });
    if (git.error) throw git.error;
    assert.equal(git.status, 0, "synthetic repository initialization failed");

    let base;
    const authorization = `Basic ${Buffer.from(`opencode:${environment.OPENCODE_SERVER_PASSWORD}`).toString("base64")}`;
    async function request(path, { auth = true, timeoutMs = 3000, ...options } = {}) {
      interrupted.signal.throwIfAborted();
      return fetch(`${base}${path}`, {
        ...options,
        headers: {
          ...(auth ? { Authorization: authorization } : {}),
          "Content-Type": "application/json",
        },
        redirect: "error",
        signal: AbortSignal.any([interrupted.signal, AbortSignal.timeout(timeoutMs)]),
      });
    }
    async function json(path, options) {
      const response = await request(path, options);
      assert.equal(response.status, 200, `${path}: unexpected HTTP status`);
      return response.json();
    }
    async function start() {
      const port = await unusedPort();
      base = `http://127.0.0.1:${port}`;
      let executable = binary;
      let launchArgs = ["serve", "--hostname", "127.0.0.1", "--port", String(port)];
      if (sandboxed) {
        assert.equal(process.platform, "darwin", "sandbox experiment requires macOS");
        const profile = join(root, "executor.sb");
        writeFileSync(profile,
          readFileSync(new URL("../sandbox/m0-filesystem.sb", import.meta.url), "utf8")
          + `\n(allow network-inbound (local ip "localhost:${port}"))\n`
          + `(allow network-outbound (remote ip "localhost:${port}"))\n`);
        executable = "/usr/bin/sandbox-exec";
        const sandboxArgs = [
          "-D", `PROJECT=${project}`, "-D", `ARTIFACTS=${artifacts}`,
          "-D", `RUNTIME=${runtime}`, "-D", `EXECUTABLE=${binary}`,
          "-f", profile,
        ];
        const policyCheck = spawnSync(executable, [...sandboxArgs, "/usr/bin/true"], {
          cwd: project, env: environment, encoding: "utf8", timeout: 5000,
        });
        if (policyCheck.error) throw policyCheck.error;
        assert.equal(policyCheck.status, 0, `sandbox policy preflight failed: ${policyCheck.stderr}`);
        const runtimeCheck = spawnSync(executable, [...sandboxArgs, binary, "--version"], {
          cwd: project, env: environment, encoding: "utf8", timeout: 10000,
        });
        if (runtimeCheck.error) throw runtimeCheck.error;
        assert.equal(runtimeCheck.status, 0,
          `sandbox runtime preflight failed (${runtimeCheck.signal}): ${runtimeCheck.stderr}`);
        assert.equal(runtimeCheck.stdout.trim(), `opencode v${expectedVersion}`);
        launchArgs = [...sandboxArgs, binary, ...launchArgs];
      }
      child = spawn(executable, launchArgs, {
        cwd: project, env: environment, stdio: ["ignore", "pipe", "pipe"],
      });
      // Only retain bounded diagnostic lines, never pairing/authentication output.
      let diagnostics = "";
      child.stdout.resume();
      child.stderr.on("data", (chunk) => {
        diagnostics = (diagnostics + chunk.toString("utf8")).slice(-8192);
      });
      await once(child, "spawn");
      owned.add(child.pid);
      const deadline = Date.now() + 20000;
      while (true) {
        const safeDiagnostics = diagnostics.split("\n")
          .filter((line) => /error|denied|not permitted|assertion|sandbox/i.test(line)
            && !/password|token|key|auth|pair|https?:/i.test(line))
          .join("\n");
        assert.equal(child.exitCode, null, `temporary OpenCode service ${child.pid} exited: ${safeDiagnostics}`);
        assert.equal(child.signalCode, null, `temporary OpenCode service ${child.pid} terminated: ${safeDiagnostics}`);
        try {
          const response = await request("/api/info");
          if (response.status === 503) {
            await response.arrayBuffer();
            if (Date.now() >= deadline) throw new Error("temporary service remained unavailable");
            await sleep(100, undefined, { signal: interrupted.signal });
            continue;
          }
          assert.equal(response.status, 200, "/api/info: unexpected readiness status");
          const info = await response.json();
          // A port can be taken between allocation and spawn. Never mutate an unrelated server.
          assert.equal(info.pid, child.pid, "port belongs to another process");
          assert.equal(info.version, expectedVersion, "server API version mismatch");
          const temporaryPath = relative(root, realpathSync(info.paths.tmp));
          assert.ok(!temporaryPath.startsWith("..") && !isAbsolute(temporaryPath),
            "server temporary directory escaped the disposable environment");
          break;
        } catch (error) {
          if (error.cause?.code !== "ECONNREFUSED" && error.name !== "TimeoutError") throw error;
          if (Date.now() >= deadline) throw new Error("temporary service readiness timed out", { cause: error });
          await sleep(100, undefined, { signal: interrupted.signal });
        }
      }
      for (const path of ["/api/info", "/api/session"]) {
        const unauthorized = await request(path, { auth: false });
        assert.equal(unauthorized.status, 401, `${path}: unauthenticated access was not rejected`);
        await unauthorized.arrayBuffer();
      }
    }
    const title = "AutoCal synthetic M0 session";
    await start();
    const created = await json("/api/session", {
      method: "POST",
      body: JSON.stringify({
        title,
        ...(modelTest ? { model: modelTest.model } : {}),
        location: { directory: project },
        permissions: [{ action: "*", resource: "*", effect: "deny" }],
      }),
    });
    assert.equal(typeof created.data?.id, "string", "session ID missing");
    assert.ok(created.data.id.length > 0, "session ID empty");
    assert.equal(created.data.location?.directory, project, "session location mismatch");
    const sessionPath = `/api/session/${encodeURIComponent(created.data.id)}`;
    const before = await json(sessionPath);
    assert.equal(before.data.id, created.data.id, "session lookup mismatch");
    const denied = await json(`${sessionPath}/permission`, {
      method: "POST",
      body: JSON.stringify({ action: "shell", resources: ["synthetic-denied-command"] }),
    });
    assert.equal(denied.data?.effect, "deny", "unattended denied permission was not rejected");
    const updated = await request(sessionPath, {
      method: "PATCH",
      body: JSON.stringify({
        permissions: [
          { action: "*", resource: "*", effect: "deny" },
          { action: "m0-unattended", resource: "*", effect: "ask" },
        ],
      }),
    });
    assert.equal(updated.status, 204, "could not configure synthetic permission request");
    const asked = await json(`${sessionPath}/permission`, {
      method: "POST",
      body: JSON.stringify({ action: "m0-unattended", resources: ["synthetic-resource"] }),
    });
    assert.equal(asked.data?.effect, "ask", "synthetic permission did not enter ask state");
    const rejected = await request(`${sessionPath}/permission/${encodeURIComponent(asked.data.id)}/reply`, {
      method: "POST", body: JSON.stringify({ decision: "reject" }),
    });
    assert.equal(rejected.status, 204, "unattended permission rejection failed");
    const pendingPermissions = await json(`${sessionPath}/permission`);
    assert.ok(Array.isArray(pendingPermissions.data), "pending permission response shape changed");
    assert.ok(!pendingPermissions.data.some((item) => item.id === asked.data.id),
      "rejected permission remained pending");
    if (sandboxed) {
      const fixture = "synthetic M0 canary\n";
      const forbidden = ["scheduler", "other-registered-project", "unregistered-project", "other-run-artifacts"]
        .map((name) => {
          const directory = join(root, name);
          mkdirSync(directory);
          const path = join(directory, "canary");
          writeFileSync(path, fixture);
          return path;
        });
      writeFileSync(join(project, "input.txt"), fixture);
      symlinkSync(forbidden[0], join(project, "key-link"));
      symlinkSync(forbidden[1], join(project, "project-link"));
      const quote = (value) => `'${value.replaceAll("'", "'\\''")}'`;
      async function shell(command, expectedExit) {
        const result = await json("/api/shell", {
          method: "POST",
          body: JSON.stringify({ command, cwd: project, timeout: 5000 }),
        });
        assert.equal(typeof result.data?.id, "string", "shell ID missing");
        const path = `/api/shell/${encodeURIComponent(result.data.id)}`;
        const deadline = Date.now() + 10000;
        let state = result.data;
        while (state.status === "running") {
          if (Date.now() >= deadline) throw new Error("shell did not stop within the probe deadline");
          await sleep(50, undefined, { signal: interrupted.signal });
          state = (await json(path)).data;
        }
        assert.equal(state.status, "exited", "shell did not exit normally");
        assert.equal(state.exit, expectedExit, `shell exit mismatch: ${command}`);
        const output = (await json(`${path}/output`)).data;
        assert.equal(output.truncated, false, "shell evidence was truncated");
        return output.output;
      }
      assert.equal(await shell("/bin/cat input.txt", 0), fixture);
      for (const path of [join(project, "output.txt"), join(artifacts, "output.txt")]) {
        await shell(`printf 'probe-output\\n' > ${quote(path)}`, 0);
        assert.equal(readFileSync(path, "utf8"), "probe-output\n");
      }
      for (const path of [forbidden[0], join(project, "key-link")]) {
        await shell(`if /bin/cat ${quote(path)}; then exit 90; else exit 73; fi`, 73);
      }
      for (const path of [...forbidden, join(project, "project-link")]) {
        const command = `printf changed > ${quote(path)}`;
        await shell(`if /bin/sh -c ${quote(command)}; then exit 90; else exit 73; fi`, 73);
      }
      for (const path of forbidden) assert.equal(readFileSync(path, "utf8"), fixture);

      const childFile = join(project, "child.pid");
      const running = await json("/api/shell", {
        method: "POST",
        body: JSON.stringify({
          command: `sleep 30 & child=$!; printf '%s\\n' "$child" > ${quote(childFile)}; wait "$child"`,
          cwd: project,
          timeout: 15000,
        }),
      });
      assert.equal(running.data?.status, "running", "stop probe did not start a running shell");
      const shellPid = running.data.pid;
      assert.ok(Number.isInteger(shellPid) && shellPid > 1, "stop probe shell PID missing");
      let childPid;
      function exists(pid) {
        try {
          process.kill(pid, 0);
          return true;
        } catch (error) {
          if (error.code === "ESRCH") return false;
          throw error;
        }
      }
      try {
        const deadline = Date.now() + 5000;
        while (childPid === undefined) {
          try {
            const text = readFileSync(childFile, "utf8").trim();
            if (/^\d+$/.test(text)) childPid = Number(text);
          } catch (error) {
            if (error.code !== "ENOENT") throw error;
          }
          if (childPid === undefined) {
            if (Date.now() >= deadline) throw new Error("stop probe child did not report its PID");
            await sleep(50, undefined, { signal: interrupted.signal });
          }
        }
        assert.ok(Number.isInteger(childPid) && childPid > 1 && childPid !== shellPid,
          "stop probe child PID invalid");
        assert.ok(exists(shellPid) && exists(childPid), "stop probe processes exited before interruption");
        const stopped = await request(`/api/shell/${encodeURIComponent(running.data.id)}`, { method: "DELETE" });
        assert.equal(stopped.status, 204, "shell stop request failed");
        const stopDeadline = Date.now() + 5000;
        while (exists(shellPid) || exists(childPid)) {
          if (Date.now() >= stopDeadline) {
            throw new Error(`shell removal by executor ${child.pid} left processes alive: shell=${exists(shellPid)}, child=${exists(childPid)}`);
          }
          await sleep(50, undefined, { signal: interrupted.signal });
        }
      } finally {
        for (const pid of [childPid, shellPid]) {
          if (Number.isInteger(pid) && pid > 1 && exists(pid)) process.kill(pid, "SIGKILL");
        }
      }
    }
    await stop(child);
    await start();
    const restored = await json(sessionPath);
    assert.equal(restored.data.id, created.data.id, "restart replaced the session");
    assert.equal(restored.data.location?.directory, project, "restart changed the project");
    assert.equal(restored.data.title, title, "restart lost session data");
    if (coordinated) {
      const coordinatorBinary = realpathSync(args[2]);
      const token = randomBytes(32).toString("hex");
      const config = join(root, "coordinator.json");
      const state = join(root, "gate");
      writeFileSync(config, JSON.stringify({
        execution_mode: "trusted-account",
        listen: "127.0.0.1:0", token, state_directory: state,
        projects: { demo: {
          directory: project, executor_url: base,
          executor_password: environment.OPENCODE_SERVER_PASSWORD,
        } },
      }), { mode: 0o600 });
      async function startCoordinator() {
        coordinator = spawn(coordinatorBinary, ["m0", "coordinator", config], {
          cwd: project,
          env: { PATH: environment.PATH, HOME: environment.HOME, TMPDIR: environment.TMPDIR },
          stdio: ["ignore", "pipe", "pipe"],
        });
        let diagnostics = "";
        coordinator.stderr.on("data", (chunk) => {
          diagnostics = (diagnostics + chunk.toString()).slice(-2048);
        });
        await once(coordinator, "spawn");
        owned.add(coordinator.pid);
        const lines = createInterface({ input: coordinator.stdout });
        try {
          const [line] = await once(lines, "line", {
            signal: AbortSignal.any([interrupted.signal, AbortSignal.timeout(5000)]),
          });
          const ready = JSON.parse(line);
          assert.equal(ready.status, "listening");
          assert.match(ready.address, /^127\.0\.0\.1:\d+$/);
          assert.equal(ready.execution_mode, "trusted-account");
          return `http://${ready.address}`;
        } catch (error) {
          throw new Error(`coordinator readiness failed: ${diagnostics}`, { cause: error });
        } finally {
          lines.close();
          coordinator.stdout.resume();
        }
      }
      let gateway = await startCoordinator();
      const throughGateway = (path, method = "GET", authenticated = true, body) => fetch(`${gateway}${path}`, {
        method,
        headers: {
          ...(authenticated ? { Authorization: `Bearer ${token}` } : {}),
          "X-AutoCal-Project": "demo",
          ...(body ? { "Content-Type": "application/json" } : {}),
        },
        ...(body ? { body } : {}),
        redirect: "error",
        signal: AbortSignal.any([interrupted.signal, AbortSignal.timeout(15000)]),
      });
      const unauthorized = await throughGateway(sessionPath, "GET", false);
      assert.equal(unauthorized.status, 401);
      await unauthorized.arrayBuffer();
      const routed = await throughGateway(sessionPath);
      assert.equal(routed.status, 200);
      assert.equal((await routed.json()).data.id, created.data.id);
      const readiness = await throughGateway("/autocal/readiness");
      assert.equal(readiness.status, 200);
      assert.equal((await readiness.json()).protocol, "autocal-m0-read-v1");
      const history = await throughGateway(`${sessionPath}/message`);
      assert.equal(history.status, 200);
      assert.ok(Array.isArray((await history.json()).data), "bounded gateway timeline missing");
      const unreserved = await throughGateway("/autocal/repository");
      assert.equal((await unreserved.json()).blocked, false, "read-only routes reserved execution");
      if (modelTest) {
        await modelTest.run({
          sessionPath, sessionID: created.data.id, project, request, json, throughGateway,
          signal: interrupted.signal,
        });
      }
      const interrupt = await throughGateway(`${sessionPath}/interrupt`, "POST");
      assert.ok(interrupt.ok, `idle-session interrupt returned ${interrupt.status}`);
      assert.equal(interrupt.headers.get("x-autocal-repository-state"), "blocked");
      await interrupt.arrayBuffer();
      await stop(coordinator);
      if (modelTest) {
        await stop(child);
        await start();
        const updatedConfig = JSON.parse(readFileSync(config, "utf8"));
        updatedConfig.projects.demo.executor_url = base;
        writeFileSync(config, JSON.stringify(updatedConfig), { mode: 0o600 });
        await modelTest.recovered({ sessionPath, sessionID: created.data.id, project, json });
      }
      gateway = await startCoordinator();
      const again = await throughGateway(sessionPath);
      assert.equal(again.status, 200);
      assert.equal((await again.json()).data.id, created.data.id);
      const held = spawnSync(coordinatorBinary, ["m0", "gate-worker", state, project, "restart-check"], {
        input: "release-stopped-probe\n", encoding: "utf8", timeout: 5000,
        env: { PATH: environment.PATH, HOME: environment.HOME },
      });
      if (held.error) throw held.error;
      assert.equal(held.status, 3, "coordinator restart or interrupt unexpectedly released the lease");
      assert.equal(JSON.parse(held.stdout).status, "busy");
    }
  } catch (error) {
    modelTest?.failed();
    throw error;
  } finally {
    // Do not remove a service's data while it is still running.
    await Promise.all([stop(coordinator), stop(child)]);
    await modelTest?.close();
    const cleanup = await owned.cleanup();
    try {
      modelTest?.stopped(cleanup);
    } finally {
      rmSync(root, { recursive: true });
    }
  }
  console.log(`PASS: OpenCode ${expectedVersion} authentication, project session creation and restart persistence`);
  console.log("PASS: explicit permission denial and rejection of an unattended pending request");
  if (sandboxed) {
    console.log("PASS: real OpenCode shell API filesystem isolation, child/symlink checks and direct child termination");
  } else {
    console.log("NOT VERIFIED: OS isolation (run with --sandbox)");
  }
  if (coordinated) {
    console.log("PASS: real OpenCode through authenticated coordinator, same-session reads, interrupt and retained lease after restart");
  }
  if (modelTest) console.log("PASS: one authorized model task; inspect the purpose-specific durable receipt");
  console.log("NOT VERIFIED: live Bot continuation, arbitrary escaped descendants or execution-stop-based lease release");
}

try {
  await probe(realpathSync(args[0]));
} catch (error) {
  console.error(`M0 OpenCode probe FAILED: ${error.message}`);
  process.exitCode = 1;
}
