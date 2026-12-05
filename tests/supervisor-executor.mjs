// Synthetic HTTP executor. It never loads provider credentials or performs inference.
import { createServer } from "node:http";
import { spawn } from "node:child_process";
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { randomUUID } from "node:crypto";
import { once } from "node:events";

const file = join(process.env.XDG_DATA_HOME, "synthetic.json");
const state = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : { messages: [] };
const save = () => writeFileSync(file, JSON.stringify(state));
const session = {
  id: "ses_fixture", projectID: "project_fixture", location: { directory: process.cwd() },
  time: { created: 1, updated: 2 }, cost: 0,
  tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
};
let child;
let complete;
async function stop() {
  clearTimeout(complete);
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = once(child, "exit");
    child.kill("SIGTERM");
    await exited;
  }
  child = undefined;
}
const server = createServer(async (request, response) => {
  let body = "";
  for await (const chunk of request) body += chunk;
  const url = new URL(request.url, "http://127.0.0.1");
  const reply = (data) => { response.writeHead(200, { "content-type": "application/json" }); response.end(JSON.stringify(data)); };
  if (request.headers.authorization !== `Basic ${Buffer.from(`opencode:${process.env.OPENCODE_SERVER_PASSWORD}`).toString("base64")}`) {
    response.writeHead(401); response.end(); return;
  }
  if (url.pathname === "/api/info") return reply({ version: "2.4.3", pid: process.pid });
  if (url.pathname === "/fixture/exit") {
    await stop();
    reply({ fixture_exit: true });
    server.close(() => process.exit(0));
    return;
  }
  if (url.pathname === "/api/session/active") return reply({ data: child || existsSync("ambiguous") ? { ses_fixture: {} } : {} });
  if (url.pathname === "/api/session") return reply({ data: [session] });
  if (url.pathname === "/api/session/ses_fixture") return reply({ data: session });
  if (url.pathname.startsWith("/api/session/ses_fixture/message/")) {
    const message = state.messages.find((item) => item.id === decodeURIComponent(url.pathname.split("/").at(-1)));
    return message ? reply({ data: message }) : reply({}, 404);
  }
  if (url.pathname.endsWith("/message")) return reply({ data: url.searchParams.get("order") === "desc" ? [...state.messages].reverse() : state.messages });
  if (url.pathname.endsWith("/inbox") || url.pathname.endsWith("/permission") || url.pathname === "/api/shell" || url.pathname === "/api/mcp") return reply({ data: [] });
  if (url.pathname.endsWith("/interrupt")) { await stop(); return reply({ interrupted: true }); }
  if (url.pathname.endsWith("/prompt")) {
    const { text } = JSON.parse(body);
    const id = `msg_${randomUUID().replaceAll("-", "")}`;
    if (text !== "idle-only") state.messages.push({ type: "user", id, time: { created: Date.now() } });
    child = spawn("/bin/sh", ["-c", "trap 'kill \"$nested\"; wait; exit 0' TERM; /bin/sh -c 'trap \"exit 0\" TERM; while :; do echo beat >> heartbeat; sleep 0.05; done' & nested=$!; wait"], { stdio: "ignore" });
    await once(child, "spawn");
    if (text === "complete") {
      complete = setTimeout(async () => {
        await stop();
        state.messages.push({ type: "idle", outcome: "succeeded", time: { created: Date.now() } });
        save();
      }, 350);
    } else if (text === "idle-only") {
      state.messages.push({ type: "idle", outcome: "succeeded", time: { created: Date.now() } });
    }
    save();
    return reply({ data: { id } });
  }
  response.writeHead(404); response.end();
});
server.listen(Number(process.argv[process.argv.indexOf("--port") + 1]), "127.0.0.1");
process.on("SIGTERM", async () => { await stop(); server.close(() => process.exit(0)); });
