// Deterministic supervised executor; no provider SDK, credentials or network inference.
import { createServer } from "node:http";
import { spawn } from "node:child_process";
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { deflateSync } from "node:zlib";

function fixturePNG() {
  const chunk = (name, data) => {
    const body = Buffer.concat([Buffer.from(name), data]);
    let crc = 0xffffffff;
    for (const byte of body) {
      crc ^= byte;
      for (let bit = 0; bit < 8; bit++) crc = (crc >>> 1) ^ ((crc & 1) ? 0xedb88320 : 0);
    }
    const length = Buffer.alloc(4); length.writeUInt32BE(data.length);
    const checksum = Buffer.alloc(4); checksum.writeUInt32BE((crc ^ 0xffffffff) >>> 0);
    return Buffer.concat([length, body, checksum]);
  };
  const header = Buffer.alloc(13); header.writeUInt32BE(2, 0); header.writeUInt32BE(1, 4); header[8] = 8; header[9] = 6;
  return Buffer.concat([Buffer.from([137,80,78,71,13,10,26,10]), chunk("IHDR", header),
    chunk("IDAT", deflateSync(Buffer.from([0,255,0,0,255,0,255,0,255]))), chunk("IEND", Buffer.alloc(0))]);
}

if (process.argv.includes("--version")) { console.log("2.4.3"); process.exit(0); }
const file = join(process.env.XDG_DATA_HOME, "synthetic-service.json");
const state = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : { sessions: [], prompts: 0, shells: 0, shellDeletes: 0 };
const save = () => writeFileSync(file, JSON.stringify(state));
const children = new Set();
const timers = new Set();
const active = {};
const leftovers = new Map();
const id = (prefix) => prefix + randomUUID().replaceAll("-", "");
async function stop() {
  for (const timer of timers) clearTimeout(timer);
  for (const child of children) {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit"); child.kill("SIGTERM"); await exited;
    }
  }
  children.clear();
  for (const key of Object.keys(active)) delete active[key];
}
const server = createServer(async (request, response) => {
  let body = "";
  for await (const chunk of request) body += chunk;
  const url = new URL(request.url, "http://127.0.0.1");
  const reply = (data, status = 200) => { response.writeHead(status, { "content-type": "application/json" }); response.end(JSON.stringify(data)); };
  if (request.headers.authorization !== `Basic ${Buffer.from(`opencode:${process.env.OPENCODE_SERVER_PASSWORD}`).toString("base64")}`) return reply({}, 401);
  if (url.pathname === "/api/info") return reply({ version: "2.4.3", pid: process.pid });
  if (url.pathname === "/api/session/active") return reply({ data: active });
  if (url.pathname === "/api/session") {
    if (request.method === "POST") {
      const input = JSON.parse(body);
      const session = {
        id: id("ses_"), projectID: "project_fixture", location: input.location, title: input.title,
        time: { created: Date.now(), updated: Date.now() }, cost: 0,
        tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } }, messages: [],
      };
      state.sessions.push(session); save(); return reply({ data: session });
    }
    return reply({ data: state.sessions.map(({ messages, ...session }) => session) });
  }
  if (url.pathname === "/api/shell") return reply({ data: [...leftovers.values()] });
  if (url.pathname.startsWith("/api/shell/") && request.method === "DELETE") {
    const shellID = decodeURIComponent(url.pathname.slice("/api/shell/".length));
    if (!leftovers.delete(shellID)) return reply({}, 404);
    state.shellDeletes = (state.shellDeletes ?? 0) + 1; save();
    return reply({}, 204);
  }
  if (url.pathname === "/api/mcp") return reply({ data: [] });
  const session = state.sessions.find((session) => url.pathname.startsWith(`/api/session/${session.id}`));
  if (!session) return reply({}, 404);
  if (url.pathname.endsWith("/message")) return reply({ data: [...session.messages].reverse() });
  if (url.pathname.endsWith("/permission") || url.pathname.endsWith("/inbox")) return reply({ data: [] });
  if (url.pathname.endsWith("/interrupt")) {
    const quiesceFailure = session.messages.some((message) =>
      message.type === "user" && message.text.includes("fixture quiesce failure"));
    if (quiesceFailure) return reply({ error: "synthetic interrupt failure" }, 500);
    await stop(); return reply({ interrupted: true });
  }
  if (url.pathname.endsWith("/prompt")) {
    state.prompts++;
    const text = JSON.parse(body).text;
    const continuation = text.startsWith("AutoCal continuation for ");
    const message = { id: id("msg_"), type: "user", text, time: { created: Date.now() } };
    session.messages.push(message);
    active[session.id] = {};
    if (text.includes("fixture lost response")) {
      save(); request.socket.destroy(); return;
    }
    const timer = setTimeout(() => {
      timers.delete(timer);
      if (text.includes("fixture image")) {
        const directory = text.match(/This run's artifact directory: (.+)\n/)?.[1];
        if (!directory) throw new Error("Missing registered artifact directory");
        writeFileSync(join(directory, "screen.png"), fixturePNG());
        writeFileSync(join(directory, "artifacts.json"), JSON.stringify(["screen.png"]));
      }
      delete active[session.id];
      if (continuation) {
        for (const [key, value] of leftovers) {
          if (value.metadata?.sessionID === session.id && !value.metadata?.stubborn) leftovers.delete(key);
        }
      } else if (text.includes("fixture leftover shell") || text.includes("fixture stubborn shell")) {
        const shellId = id("sh_");
        leftovers.set(shellId, { id: shellId, status: "running", command: "sleep 3600",
          metadata: { sessionID: session.id, stubborn: text.includes("fixture stubborn shell") },
          time: { started: Date.now() }, pid: 99999 });
      }
      session.messages.push({ id: id("msg_"), type: "idle", outcome: "succeeded", time: { created: Date.now() } });
      save();
    }, text.includes("fixture slow") ? 1800 : 150);
    timers.add(timer);
    save(); return reply({ data: { id: message.id } });
  }
  if (url.pathname.endsWith("/shell")) {
    state.shells++;
    const command = JSON.parse(body).command;
    const message = { id: id("msg_"), type: "shell", command, time: { created: Date.now() }, status: "running" };
    session.messages.push(message); active[session.id] = {};
    const child = spawn("/bin/sh", ["-c", command], { stdio: "ignore" });
    children.add(child); save();
    child.on("exit", (code) => {
      children.delete(child); delete active[session.id];
      Object.assign(message, { status: "exited", exit: code ?? -1 });
      message.time.completed = Date.now(); save();
    });
    response.writeHead(204); response.end(); return;
  }
  return reply({ data: session });
});
server.listen(Number(process.argv[process.argv.indexOf("--port") + 1]), "127.0.0.1");
process.on("SIGTERM", async () => { await stop(); server.close(() => process.exit(0)); });
