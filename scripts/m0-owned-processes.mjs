import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { setTimeout as sleep } from "node:timers/promises";

function processes() {
  const result = spawnSync("/bin/ps", ["-axo", "pid=,ppid=,lstart="], { encoding: "utf8", timeout: 5000 });
  assert.equal(result.status, 0, "could not inspect owned process identities");
  return new Map(result.stdout.trim().split("\n").map((line) => {
    const [, pid, parent, start] = line.match(/^\s*(\d+)\s+(\d+)\s+(.+)$/) ?? [];
    assert.ok(pid && parent && start, "invalid process identity");
    return [Number(pid), { parent: Number(parent), start }];
  }));
}

// Best-effort ownership tracking for controlled fixtures, not a containment or unlock protocol.
export function trackOwnedProcesses() {
  const owned = new Map();
  let fault;
  function scan() {
    const live = processes();
    let changed = true;
    while (changed) {
      changed = false;
      for (const [pid, entry] of live) {
        const parent = owned.get(entry.parent);
        if (!owned.has(pid) && parent && live.get(entry.parent)?.start === parent) {
          owned.set(pid, entry.start);
          changed = true;
        }
      }
    }
    return live;
  }
  const timer = setInterval(() => { try { scan(); } catch (error) { fault = error; } }, 100);
  return {
    add(pid) {
      const entry = processes().get(pid);
      assert.ok(entry, "owned server PID missing");
      owned.set(pid, entry.start);
      scan();
    },
    async cleanup() {
      clearInterval(timer);
      if (fault) throw fault;
      let live = scan();
      const remaining = () => [...owned].filter(([pid, start]) => live.get(pid)?.start === start);
      const forced = remaining().map(([pid]) => pid);
      for (const signal of ["SIGTERM", "SIGKILL"]) {
        for (const [pid] of remaining()) {
          try { process.kill(pid, signal); }
          catch (error) { if (error.code !== "ESRCH") throw error; }
        }
        const deadline = Date.now() + 3000;
        do {
          await sleep(100);
          live = processes();
        } while (remaining().length && Date.now() < deadline);
        if (!remaining().length) break;
      }
      assert.equal(remaining().length, 0, "known owned processes remain; preserve private runtime");
      return { tracked_process_count: owned.size, cleanup_signalled_pids: forced,
        known_owned_processes_stopped: true, arbitrary_descendants_stopped: false };
    },
  };
}
