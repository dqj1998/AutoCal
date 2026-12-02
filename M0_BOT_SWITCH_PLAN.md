# Existing Bot temporary continuation switch / rollback — restored

Updated 2026-12-01 after the separately approved corrected live retry **PASSED**.
All windows are closed. The latest result below supersedes historical budget
and acceptance statements in the earlier-window records.

## Corrected live retry — passed and restored

The user supplied a screenshot showing that copying the combined explanation
and task was correctly rejected by the exact-text guard, confirmed `/status`
worked after the second window, and explicitly approved another immediate retry.
The runner sent its explanation and exact task as **two separate messages**.

* Task message **37** matched once; slot 3 was reserved at **21:41:16.099 JST**.
  **All 3/3 additional model-task slots are now consumed; none remain.**
  No resubmission or second model prompt occurred.
* The actual model was `openrouter/deepseek/deepseek-v4.1-flash-1017`.
  Completed `read` and `write` tool evidence and successful terminal outcome
  were verified. `result.txt` exactly matches the preserved `nonce.txt`.
* The live task continued the exact new no-inference baseline session
  `ses_dce60abf4ffesvXwx55BuGPIvi`; baseline history was preserved. After live
  completion, coordinator restart preserved the same ID and all message IDs.
* The supervisor released the exact live run and journaled independently
  verified stops. All five executor generations ended STOPPED with reaped,
  group-absent and observed-descendant-absent evidence; no lease remains.
* Original poller **67589** exited before test poller **70219** started.
  Switch: **21:41:04.056 JST**; original LaunchAgent restored:
  **21:41:27.000 JST**, PID **70668**; downtime **22.944 seconds**.
  Original backend **19830**, version **2.4.3**, remained healthy and unchanged.
* Test poller/executors exited, the original plist remained byte-identical,
  and staged credentials were removed after consumers exited. Restoration
  notice requesting `/status` was sent; the user subsequently confirmed its
  reply was normal and requested continued development.

The persistent latest receipt is `../target/m0-continuation/telegram-result.json`;
attempt evidence is `../target/m0-live-bot-retry3/`. The immediately preceding
receipt is preserved as `telegram-result-before-m0-live-bot-retry3.json`;
`telegram-result-attempt1.json` and all prior fixtures/allowance records remain.
The live continuation gate passed, not all development or remaining M0 gates.

## Earlier approved retry — restored, no live submission

The user confirmed the original Bot's `/status` response and explicitly approved
one more temporary switch while keeping Telegram open. The retry used a fresh
private attempt directory, not the first attempt's session or runtime.

* Retry baseline session: `ses_dce665dc3ffelgYUMGNwl6nKfZ`. Its no-inference
  shell/heartbeat stop, generation rotation, coordinator restart and original
  history checks passed. The one-shot permit targeted **this exact baseline ID**.
* New Telegram instruction message **29** was sent after test poller **65226**
  became ready. No exact matching user submission arrived within 120 seconds.
  Result: **NO_USER_SUBMISSION**, not live-model acceptance.
* Original poller **42470** was stopped at **21:34:50.681 JST** and the unchanged
  LaunchAgent restored at **21:36:55.991 JST**, PID **67589**.
  Downtime: **125.310 seconds**. Original backend **19830**, version **2.4.3**,
  remained healthy, idle and unchanged.
* Test poller exited; all three executor generations have durable STOPPED,
  quiescent/reaped/group-absent/descendant-absent evidence and no repository lease.
  Staged credentials were removed after all consumers exited. Restoration notice
  was sent; the user must confirm the restored Bot's new `/status` response.
* Slots 1/2 are unchanged; **slot 3 remains absent/unconsumed**. No model prompt
  was submitted and no automatic retry is authorized.

Retry evidence is under `../target/m0-live-bot-retry2/`; the latest receipt is
`../target/m0-continuation/telegram-result.json`. The first receipt is preserved
unchanged as `telegram-result-attempt1.json` in that same allowance directory;
the first fixture/runtime and all allowance records were preserved.

The runner accepts `--execute-approved --attempt-directory target/m0-live-bot-NAME`
for a separately authorized fresh attempt. The caller must stage only the five
authorized fields in a mode-600 `authorized-fields.json` inside a mode-700,
owned, nonsymlinked direct child of workspace `target`. The existing receipt is
exclusively archived before publishing the replacement; an existing archive
blocks another run. This option does not grant authorization or reset allowance.
The retry-only runner change passed `node --check`; existing suites were not
repeated during the user's live window.

## First approved window

The first window followed explicit approval of the maintenance window,
temporary switch, original-session test and rollback, with idle confirmation.
The user separately authorized **only local extraction of necessary Bot token,
authorized user and backend connection fields on 161**. No whole `.env` backup,
private-key read, installed configuration/global-model change or unrelated
service interruption was authorized or performed.

### First execution outcome — not live-model acceptance

* Verified the required SSH fingerprint and that local execution was the same
  booted 161 host. The actual executable is `~/.opencode/bin/opencode`, reporting
  **2.4.3**; a literal `opencode2.4.3` executable does not exist.
* No-inference baseline passed in retained session
  `ses_dce899472ffeJ0m44ZdnooENlp`: nonce/shell history survived executor rotation
  and coordinator restart, heartbeat stopped, exact lease released. This is
  **not** evidence of a paid original-session continuation.
* Existing poller **48317** exited before test poller **40076** started.
  The test Bot sent a unique nonce-bearing instruction to the authorized private
  Telegram chat. **No exact matching task arrived in the bounded 120-second
  response window.** No prompt was self-submitted.
* Switch began **20:56:22.741 JST**; original job was restored at
  **20:58:26.521 JST**, **123.780 seconds** later, with PID **42470**.
  Original backend **19830**, version 2.4.3, remained unchanged and idle.
  Installed plist bytes match the mode/owner/hash-recorded backup.
* A restore check initially sampled launchd's `env`→`node` exec transition too
  early. The same restored PID was reverified as Node, the exact remaining
  test coordinator was gracefully stopped, and all three executor generations'
  journaled quiescence/reaping/group/descendant-absence evidence was independently
  checked. No test listener, poller, owned child or repository lease remains.
* Temporary credential files were removed after all consumers exited.
  Redacted receipts/journals, disposable repository/session and plist backup
  remain under `../target/m0-live-bot/`. The authoritative final receipt is
  `../target/m0-continuation/telegram-result.json`. An earlier no-downtime
  preflight merely corrected an expected HTTP refusal from 404 to actual 501;
  its stopped evidence is retained separately, not erased to unlock.
* **Slots 1/2 remain consumed; slot 3 was not created or consumed.**
  Restoration notice was sent to the same private chat, requesting `/status`.
  Actual receipt of the original Bot's `/status` response still requires user
  confirmation; no second poller was started to inspect that response.

The approved window is over. Another live attempt needs a newly agreed window
and idle confirmation; this document does not authorize an unattended retry.
M1 remains blocked on real live-continuation acceptance and remaining M0 gates.

## What is now ready

The independent M0 Bot can explicitly enable `readOnly: false` against the
supervised gateway. Normal Git/build/test/browser subprocesses are supported.
No no-spawn policy, non-VCS replacement, VM or OpenCode fork is required.

The Rust supervisor owns a dedicated executor and private process group, journals
generation/run/lease identity, cancels pending inbox work, interrupts the exact
session, closes owned shells and registered local MCPs, independently checks
quiescence, then verifies child/group/observed-descendant exit. Only its exact
transactional stop evidence releases the lease. A new generation reuses the same
executor database/session. There is no public release endpoint or caller
`stopped` assertion.

Verified with synthetic HTTP and real OpenCode **2.4.3**, without inference:
actual shell/descendant interruption and stable heartbeat; local MCP and sandboxed
Chromium teardown; executor rotation; same-ID shell/text continuation using a
local deterministic HTTP fixture; coordinator restart and original history.
See `target/m0-supervised-result.json` and the current README validation.
These are not live Telegram or paid-model acceptance.

**Trust limits:** nonmalicious account/executor/tool contracts, supported
foreground children and registered local MCP teardown. No proof against arbitrary
adversarial daemon escape. Unknown/escaped/surviving processes, PID reuse,
unregistered MCP, extra sessions, unknown old runtime data, failed quiescence or
failed exit verification block. Never kill unrelated services. Crash recovery
only accepts a previously journaled quiescent STOPPING generation after
independently verifying recorded PIDs/group absent; other crash states remain
quarantined without launching/replaying work or deleting state.

## Budget and meaningful acceptance target

Additional paid allowance remains **2/3 used, 1 reserved**:

1. Previous browser task failed screenshot validation and still consumed one.
2. Previous combined browser / controlled-MCP interrupt task passed.
3. **Not consumed:** one original-session live continuation task.

The old receipts are `../target/m0-continuation/submission-{1,2}.json` and
`interrupt-result.json`. Their original temporary runtimes were removed; do not
recreate those IDs or treat their receipts as release authority.

For the future test, first create a retained disposable repository/session and
perform a **no-inference shell baseline** that writes a nonce, runs a foreground
child heartbeat, and is interrupted through the supervisor. Verify the lease
releases, executor generation changes, original ID/history/nonce persist, and
the original session survives a coordinator restart. Then use **one approved
paid text submission in that exact session** through Telegram to continue from
the baseline (read the nonce and make one narrowly permitted synthetic edit).
This tests actual continuation, not a read-only outage and not an invented
replacement session. No additional inference prompt/retry is included.

Before that single submission, the Bot persists intent with exclusive creation/fsync
using the existing shared three-task budget's immutable `submission-3.json` layout,
recording the exact retained session/project and a hash of the agreed task. This is a new,
explicitly approved execution-preparation step. The completed window validated
the permit but never consumed it. The offline
`reserveSubmission` helper intentionally only enables slots 1–2 and must not be
misrepresented as authorizing Telegram or silently modified to consume slot 3.
An uncertain delivery consumes the reserved
intent and must not be resent. No cost hard cap is claimed. A failed paid attempt
ends the test and rolls back; another attempt needs new approval.

## Observed nonsecret metadata — recheck after execution approval

| Item | Observed value |
|---|---|
| Approved SSH target | `dqj@203.0.113.161`, UID 501, arm64 |
| Required ED25519 fingerprint | `SHA256:jX+od41E6nicnNy2gm5DCJMQI5VJbvNYvkvY4cIQ/lQ` |
| Installed package | `/Users/example/.npm-global/lib/node_modules/@grinev/opencode-telegram-bot`, 0.30.1 |
| LaunchAgent plist | `/Users/example/Library/LaunchAgents/com.grinev.opencode-telegram-bot.plist` |
| Service target | `gui/501/com.grinev.opencode-telegram-bot` |
| Program | `/Users/example/.npm-global/bin/opencode-telegram start` |
| Policy | `RunAtLoad=true`, `KeepAlive=true` |
| Previously observed Bot PID | 48317 — **not a current signal target** |
| Independent Node | `/Users/example/.nvm/versions/node/v22.14.0/bin/node` |
| Independent Bot entry | `/Users/example/HDD/AutoCalPrj/opencode-telegram-bot-m0/dist/autocal/start.js` |
| Disposable executor | `/Users/example/.opencode/bin/opencode`, verified 2.4.3 |

Local/SSH execution may share the same host/filesystem. Do not duplicate services.
Use the authorized SSH identity with strict host-fingerprint verification; never
read its private contents. No temporary known_hosts from earlier tests remains.

## Procedure for a future explicitly approved window

1. Confirm a maintenance window, authorized Telegram user ID and Bot username,
   original Bot inactivity and the original backend's **nonsecret** health URL.
   Unknown original activity blocks switching. Do not stop/change that backend.
2. Privately stage the approved token in a new mode-0600 config. Local extraction
   of only necessary fields requires explicit authority (granted for the
   completed window above). Never request secrets in chat, copy the installed
   `.env`, echo secrets or reuse a token outside that authority.
3. Back up **only** the LaunchAgent plist under
   `target/m0-live-bot/backup/`; record and verify bytes/SHA-256, owner/mode, label,
   process identity and program. Do not back up/read the installed `.env`.
4. Build the independent Bot and coordinator. Use private mode-0700 directories
   under `/Users/example/HDD/AutoCalPrj/target/m0-live-bot/`. Reserve loopback
   coordinator **48971** and executor **48972** only if both are free; never adopt
   an existing listener. Generate separate coordinator Bearer/executor passwords.
5. Configure one project `demo`, a fresh Git fixture, and supervisor executable /
   private runtime / exact local MCP names. The **coordinator** launches the
   executor. Never manually start a second executor on that port. Stage only
   independently approved model configuration in its private config; do not
   import an unmanaged old database or use unavailable MLX/fallback/global defaults.
   The approved paid model is `openrouter/deepseek/deepseek-v4.1-flash-1017`.
6. Pre-create one session through the fixture administrator (not the Bot gateway);
   pin its canonical repository and model. Prepare the no-inference baseline
   described above; retain the database and exact ID. Check unauthenticated 401,
   wrong-version/PID refusal, unknown routes, bounded history, durable stopped
   receipt, unchanged nonce and no surviving owned children.
7. Configure the independent Bot with `projects: ["demo"]`, `locale: "zh"`,
   `readOnly: false`, the approved user ID and exact persisted session selection.
   Set its required `submissionPermit` to the exact project/session, agreed text
   containing a fresh nonce, and the existing shared allowance directory.
   Startup validates the allowance without spending it. Do not copy/reset its
   records or pre-create `submission-3.json`: the Bot consumes it atomically at
   the one matching submission.
   In a clean private HOME/XDG environment, run:

   ```sh
   /Users/example/.nvm/versions/node/v22.14.0/bin/node \
     /Users/example/HDD/AutoCalPrj/opencode-telegram-bot-m0/dist/autocal/start.js \
     --preflight-only /Users/example/HDD/AutoCalPrj/target/m0-live-bot/bot.json
   ```

   Require `autocal-m0-supervised-v1`, `supervised_continuation: true`, original
   ID/project verification and an unblocked repository. This command makes no
   Telegram API calls. Any failure cancels downtime.

## Switch and single live continuation — separate confirmation required

Allow a short agreed window (suggested 5 minutes, not a guaranteed maximum).
On startup failure, polling conflict/409, wrong identity, uncertain task state or
missing responses, stop the test and roll back. Never blindly retry polling.

1. Recheck maintenance approval, original process identity, idle state and backup.
2. Stop only the approved polling LaunchAgent, preventing KeepAlive restart:

   ```sh
   /bin/launchctl bootout gui/501/com.grinev.opencode-telegram-bot
   ```

3. Require the job absent **and the captured original Bot process exited**.
   Confirm the unrelated original executor is still healthy. Uncertainty means
   do not start a second poller.
4. Start exactly one captured independent Bot process in its private environment:

   ```sh
   /Users/example/.nvm/versions/node/v22.14.0/bin/node \
     /Users/example/HDD/AutoCalPrj/opencode-telegram-bot-m0/dist/autocal/start.js \
     --live-test-approved /Users/example/HDD/AutoCalPrj/target/m0-live-bot/bot.json
   ```

   No second LaunchAgent, untracked backgrounding, token rotation, webhook change
   or `setMyCommands`. Check Bot identity and user `/status`. The one-shot permit
   rejects pending/unrelated text without model execution. Still confirm no
   pending original work before switching, so original requests are not lost
   or replaced by refusal replies.
5. Check `/projects`, `/sessions <retained-original-ID>`, `/status` and `/history`.
   Send instructions and the exact task as **two separate Telegram messages**.
   The operator copies the entire second message, not the explanatory notice.
   The screenshot from the second attempt showed a full notice being pasted;
   this correctly failed the exact permit but exposed an avoidable copy UX error.
   Send exactly the agreed short continuation; the Bot durably reserves the last
   budget intent before forwarding it. Concurrent/duplicate updates and restart
   cannot spend another task, even after the repository lease is released.
   Confirm it was admitted once to the same ID. Do not send a competing valid
   prompt: a release race could admit it and exceed the one-task allowance.
   Shared-entry contention is already exercised synthetically; a separate
   two-live-entry acceptance is not claimed by this bounded switch.
6. Verify the intended synthetic file/tool result and original context, matching
   model, supervisor-issued terminal/stop receipt, no owned survivors and exact
   lease release. Restart only the test coordinator under supervision; recheck
   original ID/history and availability without sending another model prompt.
   `/history`/`/status` are read checks, not stop proof by themselves.

## Rollback — also on any failed check

1. Stop the independent Bot via its captured handle. Verify exit and polling-lock
   ownership/release. If uncertain, do not restart the original poller. Do not
   delete a crash-retained polling lock on a PID/idle assumption.
2. Request supervised interruption if a task remains; verify owned lifecycle
   shutdown. If state is unknown, retain the repository lock/journal. This does
   not justify stopping any unrelated OpenCode/MCP/browser/service.
3. Compare the installed plist byte-for-byte to the verified backup. Normally no
   file restore is needed. Unexpected changes require investigation, not overwrite.
4. Restore the original unmodified job:

   ```sh
   /bin/launchctl bootstrap gui/501 \
     /Users/example/Library/LaunchAgents/com.grinev.opencode-telegram-bot.plist
   ```

   Require expected label/new PID, unchanged original backend health, and an
   actual user `/status` reply. An already-loaded job is inspected, not duplicated.
5. Stop only the test coordinator and its owned executor/resources. Remove newly
   staged credentials after consumers exit; preserve redacted receipts, journal
   and backup. Record both poller PID transitions and actual downtime. Never
   delete repository state to force a release.

## Minimal next approval

Confirm execution of this temporary switch/rollback and **one reserved
same-session live continuation**, with maintenance window, authorized Telegram
identity/user, original Bot idle/pending-update confirmation, nonsecret original
backend health URL, and privately staged credentials. No additional architecture
choice about banning subprocesses is needed. This is not permission for M1,
global service/model changes or full normal-Bot migration.
