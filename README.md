# AutoCal

Turn scheduled Google Calendar events into registered local project tasks, with
Telegram reports and continuation in the original OpenCode session.

**Status: M1–M4 local implementation is available, including an executing
opt-in scheduler, OAuth, verification, independent delivery and staging tools.
Real Calendar → model → verification → Calendar/Telegram has passed a bounded
text-only test. A real human same-session follow-up exposed a verification-context
gap; its fix passed the separately authorized live regression on 2026-12-02.
The model correctly identified the three passing tests and independent AutoCal
verification in the original session. The user confirmed the restored Bot's
`/status` reply. No new events or automatic reruns were needed.
Production deployment to the dedicated Apple Silicon Mac is running (2026-12-02),
with a separate Telegram Bot and 61 independently cloned project repositories.
Intel support/acceptance is out of scope by explicit user decision (2026-12-02).
Physical sleep/wake and applicable live acceptance remain unverified.**
See [the development and acceptance plan](./DEVELOPMENT_PLAN.md).

## M1–M4 operations (current implementation)

### Deployed profile (2026-12-02)

The approved 161 deployment uses `~/.config/autocal/production/`. The private
`service.json` and `bot.json` configure two user LaunchAgents:
`com.autocal.scheduler` and `com.autocal.telegram`. The original installed Bot
and its OpenCode backend are unchanged. The new Bot's `/status` and `/projects`
replies were confirmed by the user. Native arm64 installation, authenticated
gateway checks, Google scan persistence and graceful scheduler restart passed.
Login startup is configured, but logout/login and physical sleep were not tested.

The registry covers 61 Git repositories discovered below the approved HDD root,
including nested source repositories but excluding generated dependency/build/cache
directories and internal worktrees. `registry.json` maps stable aliases to source
paths, committed revisions and independent clone paths. Source dirty files,
secrets in ignored files, dependencies and submodule contents are not copied.
Clones have no Git remotes; changes are not pushed, merged back or automatically
refreshed. New repositories require a deliberate registry update.

Use `/projects` in the **new** Bot to obtain the exact alias. Create an event
in the existing AutoCal Calendar with title `[ALIAS] Task title`, a timed start,
and task instructions in its description. Only that registered project is
selected. A title without `[ALIAS]` is a **direct task** when the optional
`direct` block is configured; its whole title becomes the task summary and no
project entry is required. The description is passed to the executor as the
task instructions (the
`<!-- AutoCal:begin -->` report block, when present, is removed). When the
description is empty (or contains only the report block), the title is used as
the task instructions. Calendar
attachments are downloaded before the session is created and their local paths
are appended to the prompt; a missing or unreadable attachment rejects the run
instead of letting the model invent its contents. Attachment downloads require
the `drive.readonly` scope: existing tokens do not have it, so run
`autocal auth login /absolute/private/config.json` once more after upgrading.
Limits are 20 attachments, 50 MiB per file and 100 MiB total.

### Direct tasks and per-run sandboxes

Events without an alias need one optional `direct` block, not a project entry:

```json
{
  "direct": {
    "workspace": "/absolute/git/root/general",
    "executor": { "url": "http://127.0.0.1:49200", "password": "REPLACE", "supervisor": { "executable": "/absolute/opencode", "runtime_directory": "/absolute/private/direct-runtime", "mcp_servers": [] }, "model": { "providerID": "openrouter", "id": "REPLACE" }, "permissions": [{ "action": "*", "resource": "*", "effect": "deny" }, { "action": "*", "resource": "*", "effect": "allow" }] },
    "verification_version": "direct-v1",
    "verification": []
  }
}
```

The direct workspace must be an absolute Git root with at least one commit. It
is registered internally as `autocal-direct` and gets one supervisor like any
project. With the example's empty `verification`, a completed direct run is
reported `UNVERIFIED`, never `SUCCEEDED`.

Every direct run copies the workspace into `<state>/workspaces/<run_id>` and
starts OpenCode with that copy as its session directory. Only tracked files plus
untracked, non-ignored files are copied; `.gitignore`d files (secrets, build
output, dependencies) are never copied. The source workspace is not modified.
The run's session lives in that retained copy, not in the source workspace. The
Bot's `/sessions` attachment accepts only a session whose directory is the
selected project's registered directory, so a per-run sandbox session is
rejected; use a session created in the source workspace for manual
continuation.

A named project can use the same isolation by setting `"sandbox": true`; this
lets its `directory` point at the live source instead of a permanent clone.
Sandboxed runs do not require a clean source worktree because the copy is
isolated, but the task cannot see ignored files until they are committed or
un-ignored. Sandbox directories are retained under `<state>/workspaces` for
evidence; remove old ones with the normal retention cleanup. The same attachment
rule applies to a named project with `"sandbox": true`.

A title starting with `[local]` (case-insensitive, for example `[LOCAL] Fix
tests`) explicitly opts a direct task out of the per-run sandbox: the run uses
the `direct.workspace` live directory. Before an automatic non-sandboxed run
(including `[local]` tasks), any leftover non-ignored worktree changes are
committed first with an `AutoCal auto-commit dirty worktree before run <run>`
message so stale task outputs do not block scheduling; the commit id is kept in
run evidence as `auto_commit`. If staging/committing fails or an in-progress Git
operation is detected, the run is rejected with `dirty_worktree_autocommit_*`
rather than continuing. The `[local]` marker is stripped from the task summary
and the direct block must still be configured. Without the marker, direct
tasks stay sandboxed.

### Browser publishing runs

A project or the `direct` block can opt into a publishing profile. It raises the
run budget, checks the browser bridge before dispatch, and verifies published
URLs instead of git statistics:

```json
{
  "run_budget_seconds": 7200,
  "preflight": [{
    "program": "/absolute/node",
    "args": ["/absolute/browser-doctor.mjs", "--json"],
    "expected_exit": 0,
    "stdout_contains": ["\"state\": \"ready\""]
  }],
  "publish": {
    "result_file": "/Users/example/HDD/autocal-results/{run}/autocal-result.json",
    "expected_status": 200,
    "url_contains": [],
    "page_contains": []
  }
}
```

`result_file` is either workspace relative or absolute with a `{run}`
placeholder. The absolute form keeps the file out of every worktree, so an
untracked result can neither dirty a repository nor be read back as another
run's evidence. `run_budget_seconds` replaces the 15-minute default (range
60–86400). A failing
preflight rejects the run before a session is created and reports the captured
output. The executor is told to use BrowserSkill against the already-running,
logged-in Chrome, and the supervisor exports a stable `BSK_SCOPE` so tabs can be
closed when the run ends. The executor must write the resolved result file
(AutoCal creates its directory before dispatch):

```json
{"finished":true,"published":[],"drafts":[]}
```

`finished: true` declares the task complete with nothing to publish. AutoCal
then records `FINISHED / finished_without_publication`: the run is over, but no
published URL was independently re-opened, so it is not `SUCCEEDED`. When the
run did publish, list every URL and leave `finished` out:

```json
{"published":[{"platform":"medium","url":"https://..."}],"drafts":[]}
```

A bare URL string in `published` (for example `{"published":["https://..."],"drafts":[]}`)
is also accepted; when `platform` is omitted, AutoCal infers it from the URL
host (`unknown` when the host is not recognised). An entry with no URL fails
with `url_missing`.

AutoCal re-opens every URL in the same logged-in browser (the publishing run's
BrowserSkill scope), requires the final URL to still be the published post,
checks the optional `page_contains` strings, and requires `drafts` to be empty.
The document response status is also checked when the browser's network buffer
still holds it. A missing result, a login redirect, an unreachable page, or
leftover drafts is `UNVERIFIED`; only browser-confirmed URLs with no reported
drafts become `SUCCEEDED`. This profile does not replace per-site review of
irreversible public actions.

### Live Calendar status, parallel repositories and browser profiles

AutoCal writes a compact AutoCal report block into the Calendar event
description as soon as a claim is verified (`AutoCal CLAIMED`, task, run,
project and a short status). While a run is active, the scheduler refreshes the
same block every `service.progress_seconds` (default 60) or when the phase
changes, through `PREPARING`, `DISPATCHING`, `EXECUTING`, `VERIFYING` and
`STOPPING`. The `Updated:` line is rendered in Japan Standard Time (`+09:00`). The terminal delivery replaces the block with the final status
summary. When the executor reports a successful turn, AutoCal also reads the
latest assistant text parts from the session and adds a bounded `Result summary:`
block (at most 1200 UTF-16 units, stored as `result_summary` in the run result)
to both the Calendar report and the Telegram message, so verified and
`UNVERIFIED` free-text runs carry their actual conclusion. Every write preserves user text outside the block and caps the whole
description at Google Calendar's 8192-character limit by truncating only the
AutoCal block. `autocal.state` stays `CLAIMED` during execution; live progress
uses `autocal.progress` so existing ownership checks remain unchanged.

Different repositories now execute concurrently: admission only takes the
per-repository lease, and the coordinator reconciles projects independently.
Two aliases pointing at one repository still share the same lease and remain
serialized. Browser publishing runs can also be capped to a fixed set of
logged-in Chrome profiles:

```json
{
  "browser_slots": ["AutoCal 1", "AutoCal 2", "AutoCal 3"],
  "service": { "progress_seconds": 30 }
}
```

When `browser_slots` is non-empty, each scheduled run reserves one free slot
for its lifetime; a fourth run waits as `CLAIMED` until a slot is released, so
at most three browser-using tasks run at once while still using different
repositories. Each run receives its slot selector in the prompt; AutoCal also
exports it as `BSK_BROWSER` when the supervisor launches after slot reservation
and passes it to `bsk open --browser` during independent publish verification.
Prepare two additional profiles with
`scripts/prepare-browser-profiles.py` (dry-run by default, `--execute` after
quitting Chrome), then set each profile's BrowserSkill **Browser name** to the
configured slot string and keep that profile open and connected. BrowserSkill
rejects an unqualified session when multiple browsers are connected.

### Multiple calendars in one AutoCal service

One service can scan and execute events from several Google Calendars while
keeping a single gate database, repository leases, browser slots, outbox and
Telegram delivery:

```json
{
  "calendar_id": "primary@group.calendar.google.com",
  "additional_calendar_ids": [
    "product-b@group.calendar.google.com",
    "product-c@group.calendar.google.com"
  ]
}
```

`calendar_id` remains the primary calendar (also used for the legacy bounded
acceptance flow and as the default backup/restore calendar). Every configured
calendar is validated for writer ACLs and event `organizer.email` before
discovery, and every event is keyed by `(calendar_id, event_id)` in the ledger;
claims, progress and results are written back to the event's own calendar.
Backups keep the primary calendar under the existing backup directory root and
store additional calendars under `calendars/<calendar_id>/`. Restore plans and
applies accept `--calendar <id>` (or derive the calendar from `--snapshot`);
`--confirm-calendar` must match that calendar.

The deployment uses the approved OpenRouter model. Each generic project currently
has only a `git diff --check HEAD` check and **empty task coverage**: successful
execution remains `UNVERIFIED`, not `SUCCEEDED`, until meaningful project-specific
checks and exact coverage are configured. No project test scripts were guessed.

`scripts/prepare-deployment.py --help` documents private preparation inputs.
It accepts a bare token or one environment-variable assignment, verifies the
fixed recipient with a notification, makes independent local clones, and copies
only the selected provider credential into private executor profiles. It never
loads services or invokes a model. An existing destination is refused rather than
overwritten; preserve failed preparation evidence instead of resetting it.
Do not rerun this helper to update a running installation.

```sh
launchctl list com.autocal.scheduler
launchctl list com.autocal.telegram
"$HOME/.config/autocal/production/package/autocal" runs list \
  --config "$HOME/.config/autocal/production/service.json"
# Disable only the independent AutoCal services; retain state and clones:
launchctl bootout "gui/$(id -u)/com.autocal.telegram"
launchctl bootout "gui/$(id -u)/com.autocal.scheduler"
# Start again from the already installed LaunchAgent files:
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.autocal.scheduler.plist"
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.autocal.telegram.plist"
```

Private credentials and deployment state are never committed. The redacted
deployment receipt is `target/deployment-validation.json`. No paid inference or
new Calendar events were used for deployment validation.

### Separately authorized bounded A9 windows

`acceptance_window` is an optional **test scope**, not a production default or
permission grant. It pins two client-chosen event IDs, one executable event,
one project, a nonce and a private approval directory. Other discovered events
are recorded in `acceptance_exclusions` and are never claimed or reported by
that window. The scope is bound to the state database and cannot be changed or
removed on restart. The second approved event is report-only.

The separate `autocal-a9-bounded-v1` approval pins the Calendar, canonical
repository, specified model, task-instruction hash, human-prompt hash and
expiration. Exclusive, fsynced `automatic.json` and `human.json` intents reserve
one task per role before submission. The gateway additionally creates
`human-dispatched.json`; an exact original-session Bot permit is mandatory.
Concurrency, duplicate messages and restart cannot reopen a slot. Ambiguous
delivery consumes the role; the human slot cannot fund an automatic retry.
This does not alter or reset the exhausted M0 allowance.

For a separately authorized continuation of an already completed run,
`service.manual_only: true` starts the same supervised gateway without the
Calendar discovery/delivery worker or automatic admission. It does not read
Calendar events, replay notifications, change prior run results, or relax the
exact human allowance. The ordinary service default remains `false`.

The temporary A9 poller subscribes only to messages. Because Telegram retains
`allowed_updates` when the next poller omits it, the rollback explicitly
restores the original default `[]` (including callback queries), only after
both pollers have exited and before the original job is restored. That one
bounded `getUpdates(timeout: 0)` sends no offset, processes no returned update
and acknowledges nothing. It does not call webhook deletion or request
pending-update deletion. A healthy process or outbound notice does not prove
inbound health: request an actual user `/status` response after restoration.
An explicitly renewed human-only window generates fresh exact copyable text
without changing either role allowance or the original session. Its five-minute
input deadline begins after instruction delivery; a separate 450-second switch
watchdog includes setup, one bounded model response and rollback. Renewal is
refused once the human intent exists, even after an uncertain response.

An additional, explicitly authorized post-fix regression uses a **new**
`autocal-a9-regression-v1` directory, with `additional_tasks: 1`,
`maximum_new_events: 0` and role `human-context-regression`.
`handoff_regression.approval_directory` is permitted only with `manual_only`
and the original acceptance scope. Both Bot and gateway verify hashes of the
old consumed allowance, pin the same run/session/model and exact fresh prompt,
and exclusively persist the new intent/dispatch before forwarding. The old
two-task allowance is never edited or reset; ambiguous new delivery consumes
the single new slot.

Manual service prompts now carry a structured, same-session automatic-result
receipt after exact permit validation. It includes status, verification version,
check indices/program basenames, exit codes and tool IDs—not command arguments,
private directories, source or raw logs. OpenCode shell timeline records alone
are not model-visible conversation context; the actual local-provider regression
checks that the model request receives the receipt while shell-only output does
not appear. This adds no model submission and never changes the original result.

`scripts/a9-live.mjs` is a host-specific, separately approved one-shot acceptance
runner, **not an installation or normal startup command**. It uses real `serve`,
real conditional Calendar writes and independent delivery outboxes, a tiny
synthetic invoice repository with three initially failing Python test cases,
and text-only Telegram reports. It prepares the original session before any
poller switch, sends instructions in a separate copyable message, arms rollback
before stopping the original poller, and retains private receipts. It never
deletes the permanent Calendar or its test events. Never recreate its state
directory to retry a paid task. Physical sleep and permanent
deployment require their own gates.

The earlier M0/M1 sections below are historical evidence and diagnostic commands.
`m1` remains intentionally non-executing; **`serve` is the executing path**.
No installed Bot, existing OpenCode backend, AgentCal data or production
LaunchAgent was changed. No additional paid model or real Telegram request was
used for this implementation.

### OAuth and private configuration

OAuth is the selected authentication method, not a pending service-account
decision. AutoCal supports the existing independent installed-client JSON and
token set (`access_token`, `refresh_token`, epoch-seconds `expires_at`, `scope`,
`token_type`). The interactive login requests `calendar.app.created`,
`calendar.acls.readonly`, `openid`, `userinfo.email` and `drive.readonly`;
calendar-only tokens remain valid, but attachment downloads fail closed until
the Drive scope is granted. It never consults AgentCal's keychain. Files must be owned/private
(0600), directories 0700, and execution must use an unchanged nonroot UID.
The maintained `oauth2` library handles refresh and explicit PKCE/state loopback
login. Refresh preserves omitted refresh tokens/scopes, uses atomic fsynced
replacement and does not overwrite valid credentials after failure. The HTTP
client refuses redirects and automatic retries. Invalid/revoked consent requires
explicit `auth login`; no browser or new consent is launched automatically.

```sh
autocal auth status /absolute/private/config.json   # no token output
autocal auth refresh /absolute/private/config.json  # explicit token refresh
autocal auth login /absolute/private/config.json    # only when re-consent is needed
autocal m1 check /absolute/private/config.json
autocal doctor --config /absolute/private/config.json
```

The permanent calendar and authorized writers belong only in private
configuration. Required scopes are `calendar.app.created`,
`calendar.acls.readonly`, and identity scopes. Testing-mode Google consent may
expire after seven days. The already-created permanent calendar is retained;
bootstrap must not be repeated in a fresh directory.

Example executing configuration (replace every placeholder; do not copy this
into an installed Bot configuration):

```json
{
  "execution_mode": "trusted-account",
  "calendar_id": "dedicated-calendar@example.com",
  "claimant": "dedicated-mac",
  "state_directory": "/absolute/private/autocal-state",
  "allowed_writers": ["approved-writer@example.com"],
  "oauth": {
    "client_file": "/absolute/private/google-calendar/oauth-client.json",
    "token_file": "/absolute/private/google-calendar/oauth-token.json"
  },
  "service": {
    "listen": "127.0.0.1:7400",
    "token": "REPLACE_WITH_RANDOM_PRIVATE_GATEWAY_TOKEN",
    "scan_seconds": 60,
    "retention_days": 30,
    "telegram": {
      "token_file": "/absolute/private/notification-token",
      "recipient": "123456789"
    }
  },
  "projects": {
    "demo": {
      "directory": "/absolute/repository",
      "verification_version": "smoke-v1",
      "covered_instructions": ["Registered smoke check.\nRun the registered smoke check."],
      "verification": [{
        "program": "/usr/bin/true",
        "args": [],
        "directory": "/absolute/repository",
        "expected_exit": 0,
        "artifacts": []
      }],
      "executor": {
        "url": "http://127.0.0.1:7401",
        "password": "REPLACE_WITH_INDEPENDENT_EXECUTOR_PASSWORD",
        "model": {"providerID": "configured-provider", "id": "explicit-model"},
        "permissions": [{"action": "*", "resource": "*", "effect": "deny"}],
        "supervisor": {
          "executable": "/absolute/path/to/opencode",
          "runtime_directory": "/absolute/private/demo-runtime",
          "mcp_servers": []
        }
      }
    }
  }
}
```

Stage independently authorized provider/MCP configuration under each runtime's
`config/opencode/`. Do not copy a previous executor database or global credentials.
Register only necessary allow rules after the default-deny rule. The example
does not grant model tools; controlled configured checks are executed separately.
Choose meaningful checks instead of `/usr/bin/true` for a real project.
`covered_instructions` is an explicit administrator attestation of **exact,
trimmed task-summary + newline + description requirements** covered by that version of the checks, not a
new Calendar syntax or model assertion. Other valid free text still runs but
cannot become `SUCCEEDED`. Empty coverage yields `UNVERIFIED`. Required PNG
counts across checks are additive.

Each canonical repository has one owned executor/runtime. Aliases of the same
repository must use identical executor settings and share its lease. Multiple
repositories are routed independently; automatic admission uses one global slot.
In service mode executors start on demand, not during registry loading or Bot
preflight, and stop after verified completion. Dormant readiness reports
`executor_running: false` and no observed executor version; it is gateway
readiness, not proof of a running backend. M0 diagnostic startup remains eager.
The gateway accepts only known automatically created sessions in service mode;
manual `/sessions` attachment additionally requires the session directory to
equal the selected project's registered directory, so per-run sandbox copies
remain evidence rather than attachment targets.
Dirty repositories reject automatic work, but verified-stopped original sessions
remain available for manual continuation without cleaning user modifications.

### Running and handoff

```sh
# Executing service: run only after provider, notification and deployment approval.
autocal serve /absolute/private/config.json

# Local deterministic testing only: no Google or Telegram transport.
autocal serve-fixture /absolute/private/config.json /absolute/private/fixture-directory

autocal runs list --config /absolute/private/config.json
autocal runs show RUN_ID --config /absolute/private/config.json
```

The fixture directory contains a private `calendar.json` with `events` and `access`;
synthetic Telegram receipts appear in `telegram/`. Use only a synthetic executor
or an independently configured loopback model provider for fixture execution:
**fixture Calendar transport alone does not turn a real provider into a mock**.
Live and synthetic state cannot be mixed.

There is one SQLite run identity from Calendar claim through supervisor lease,
session, checks and delivery. Session ID and dispatch intent precede the single
prompt. Unknown submissions and shell-check responses are only reconciled, never
resent. Default 900 seconds includes sleep and starts conservatively at admission;
the original deadline is retained. The daemon keeps scanning while execution
runs. Actual shell timeline records must match the configured, safely quoted
command, run-specific nonce, creation time, tool ID and exit code. Controlled
checks remain under the owned supervisor and lease. Results are published only
after verified stop; uncertain teardown remains blocked with `NEEDS_REVIEW`.
Git statistics disable hooks, fsmonitor, external diff, textconv and configured
filters. External terminal edits cannot be excluded: attribution stays explicitly
unconfirmed, and usage/cost stays unknown rather than being reported as zero.

Reports contain fixed structured fields, not source, raw model output or logs.
Follow `/projects ALIAS`, `/sessions SESSION_ID`, `/history` in the independent
opt-in Bot. `SESSION_ID` must belong to the selected project's registered
directory; a per-run sandbox session is rejected, so use a session created in
that directory. Do not repeat the Calendar task.
The separate Bot service mode requires **both**
`"deploymentMode": "service"` and the explicit `--service-approved` startup flag.
The old bounded M0 startup still requires its one-shot permit, whose budget is
fully consumed. Normal Bot startup and broad API workflow are unchanged; **do not
point the normal Bot at this restricted gateway**. This mode provides project
selection, original-session attachment, bounded history, text, status and abort,
not the normal Bot's full SSE/settings/model-management surface.

### Delivery, images and recovery

The executor writes PNGs into `state/artifacts/RUN_ID/incoming/` and registers
filenames in `artifacts.json` (a JSON string array). Only registered, flat PNG
filenames are accepted. Opens reject links in path components and final files;
bounded full decoding rejects invalid/animated images. Frozen copies are
re-encoded without arbitrary metadata, hashed, fsynced and never overwritten.
Upload validates and uses the same in-memory bytes, not a reopened pathname.
Limits: 100 registered images, 128 MiB decoded working buffer, 50,000,000 bytes
per document; photo routing additionally requires ≤10,000,000 bytes,
width+height ≤10,000 and aspect ratio ≤20. Valid over-photo-limit images use
documents; invalid/oversized files never fall back to document upload.
0/1/2–10/11+ photos use text-only/single/album/batched-album-plus-single.

Execution result, Calendar delivery and each Telegram part are independent.
Calendar writes fresh-read ETag patches and preserves user text around the
AutoCal section. On terminal delivery AutoCal also shrinks a one-off timed
event's `end` to the completion time rounded up to the next whole minute (never
before `start`, only when earlier than the current `end`); recurring instances
and all-day events are left untouched. Lost writes are GET-reconciled, not
blindly patched again.
Confirmed Telegram parts are not resent; uncertain delivery is `UNKNOWN`, not
exactly-once. Rate limits respect `retry_after`; retryable failures stop after
eight attempts. Calendar credential failure does not disable independent
Telegram delivery. `runs show` exposes each part's state and receipt.

After inspecting an unknown/failed delivery and stopping the service, an explicit
duplicate-risk acknowledgement can requeue **only that part**, never execution:

```sh
autocal outbox retry RUN_ID --channel telegram --part 0 --operator OPERATOR \
  --reason REASON --confirm-run RUN_ID --accept-duplicate-risk RUN_ID \
  --config /absolute/private/config.json
```

Stop with SIGTERM to the **owned AutoCal PID**; never use name-based kill commands.
Read `runs show` and stop receipts before restarting after a crash. Unknown
executor generations quarantine startup. Do not delete the database, reset
colors or kill an unrelated PID to clear a lease.

```sh
# Service stopped; caller assertions alone cannot unlock an unknown generation.
autocal runs resolve RUN_ID --operator OPERATOR --reason REASON --evidence EVIDENCE \
  --confirm-run RUN_ID --confirm-stopped RUN_ID --config /absolute/private/config.json

# After a resolved stop, independently verify a publish result and record success.
autocal runs accept RUN_ID --operator OPERATOR --reason REASON --evidence EVIDENCE \
  --confirm-run RUN_ID --confirm-verified RUN_ID --config /absolute/private/config.json

# First create a NEW valid Calendar event yourself. Link it with two confirmations.
autocal runs rerun OLD_RUN --event NEW_EVENT --operator OPERATOR \
  --confirm-original OLD_RUN --confirm-event NEW_EVENT --config /absolute/private/config.json
```

Resolution requires an independently persisted supervisor stop receipt and
retains the original result. `runs accept` requires the same stop receipt,
re-opens every URL in the run's resolved result file in the same logged-in
browser, requires an empty `drafts` list and at least one URL that passed, then
rewrites the result as `SUCCEEDED / operator_verified_publication` and
queues one correction message on Telegram. It refuses missing, unreachable or
content-mismatched URLs, and it never executes or resumes a session.
Rerun records an audited idempotent relationship, never clears the old event or
submits a prompt: the new event still passes normal source, time, claim,
workspace and shared-lock gates. If an unknown generation cannot supply stop
evidence, it remains blocked; this release has no assertion-based force-unlock
escape hatch.

A repaired wall clock can be re-anchored only with the service stopped, zero
repository leases and **every owned generation already verified STOPPED**.
`autocal clock resolve --operator OPERATOR --reason REASON --evidence EVIDENCE
--confirm-idle all-owned-executors-stopped --confirm-reanchor clock --config FILE`
checks two current samples and writes an audit record. It never releases a
repository lease or discards an unknown generation.

### macOS build, package staging and maintenance

```sh
cargo build --release --locked
# On a macOS development host with the respective Rust target installed:
cargo build --release --locked --target aarch64-apple-darwin
cargo build --release --locked --target x86_64-apple-darwin

# Stages a private binary and LaunchAgent plist only; does not install or load it.
target/release/autocal install target/macos-package --config /absolute/private/config.json
plutil -lint target/macos-package/com.autocal.scheduler.plist
```

Keep the staged binary at its recorded absolute path. After a **separate
production approval**, copy the plist to the logged-in user's
`~/Library/LaunchAgents/` and use `launchctl bootstrap gui/$(id -u) PLIST`.
Use `launchctl bootout gui/$(id -u) PLIST` to disable it; no root or sudo.
Never load two notification/Bot polling services for the same token.
LaunchAgent operation requires a logged-in user; sleep/log-out has no punctuality
guarantee. Startup verifies the owned OpenCode PID and the version reported by
the launched executable (any version it reports; no pinned release).
Restore JavaScript dependencies with `npm ci`; retain the locked MCP/browser
versions in `package-lock.json`. The separate Bot requires Node 22.14 or its
declared compatible newer versions.

Private operational logs rotate at 1 MiB with three backups and contain static
events, not tokens or task text. New execution pauses below 256 MiB available
space; `doctor` reports the measured value. SQLite is the durable diagnostic source.
While stopped and without unresolved leases:

```sh
autocal cleanup --config /absolute/private/config.json
```

Cleanup removes only terminal run artifact directories older than the configured
retention after all delivery parts are delivered/disabled/not-claimed. Unknown
and failed delivery artifacts and the run/audit database are retained. Back up
the whole private state with the service stopped; keep its WAL/SHM consistent.
No automatic destructive recovery or schema reset is provided.

### Acceptance boundary

The previously approved bounded Google API acceptance created **exactly three**
clearly marked non-executing events on the existing permanent Calendar. Each
passed source/ACL readback, conditional claim, stale-ETag 412 and preserved-text
terminal readback. No event/calendar deletion, sharing change, invitation, model
call or Telegram call occurred. Durable intents and exact IDs/nonces live with
the private OAuth receipts. Reinvocation never creates replacements for an
ambiguous intent. Events carrying `autocal.acceptance` cannot execute.

Offline tests cover the automatic chain, real controlled shell evidence,
failure/coverage/dirty admission, independent outboxes, image validation and
original-session continuation. Real OpenCode can be tested using the explicitly
configured local deterministic provider fixture—this is not paid model acceptance.
Latest validation: **50 Rust tests (47 unit + 3 integration), 25 Node tests,
6 Python tests (4 bootstrap + 2 deployment); independent Bot 3663 passed / 7 skipped across 236
files**, with its actual Rust-gateway integration enabled. Rustfmt, strict
Clippy, Bot build/typecheck/lint and the native arm64 release build passed.
The earlier x86_64 cross-build is historical evidence, not a maintained release. Native `install` staging, plist lint and actual
OpenCode version probing passed. `target/macos-arm64-package/` contains the
original staged native package; `target/macos-arm64-a9-package/` contains the
bounded-admission build; `target/macos-arm64-continuation-package/` adds the
manual-only mode; `target/macos-arm64-handoff-package/` contains the context fix.
Their configuration is deliberately an unconfigured private
template, **not deployment-ready credentials**. The Intel binary is at
`target/x86_64-apple-darwin/release/autocal`, not Intel hardware acceptance.

Reproduce the Rust/Node checks without using system temporary directories:

```sh
mkdir -p target/test-runtime
TMPDIR="$PWD/target/test-runtime" cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
AUTOCAL_M0_BOT_CONTROLLER="$PWD/../opencode-telegram-bot-m0/dist/autocal/controller.js" \
AUTOCAL_REAL_OPENCODE="$(command -v opencode)" node --test tests/*.test.mjs
```

**Bounded real A9, 2026-12-02:** under a new, separate allowance, exactly **2/2**
events were created and retained on the same permanent Calendar. One actual
specified-model automatic task implemented the synthetic invoice function;
the registered `test_invoice.InvoiceTotalTests` ran three meaningful cases and
passed. Conditional terminal Calendar readback preserved the task description.
Both Telegram summary parts delivered; the rejected event correctly reported
no session and received no claim/writeback. The original task session, actual
read/edit tools and controlled test history survived a service restart.

The original Bot was briefly replaced by the exactly permitted service-mode
adapter. No exact human follow-up arrived in its two-minute response window:
**1/2 new model tasks reserved, human role unused, A9 incomplete**. The poller
process restart interval was at most 125.843 seconds; exact polling-readiness
downtime was not captured. A transient wrapper-to-node startup identity check
required follow-up recovery verification; the runner now waits for that
transition and tears down its service even if restoration verification fails.
The unchanged original plist/backend, restored Bot process, all owned process
exits and zero leases were verified. Staged credentials were removed, and a
restoration notice requested `/status`; that user's confirmation remains
pending. Private receipts are in workspace `target/a9-live/`; the redacted
summary is `target/a9-validation.json`. No live screenshots were claimed.

The user subsequently confirmed that a manually typed `/status` worked in the
original Bot and authorized another bounded window for only the remaining
human role. This used `manual_only` against the same session and untouched
automatic ledger—no Calendar API calls, events, automatic retries or repeated
outboxes. Again no exact human permit/dispatch was observed within the response
window; the human slot remains unused. This is not proof that the user sent
nothing; input/format mismatch cannot be distinguished without further evidence.
Rollback completed in **126.760 seconds**. After both pollers exited, the
explicit default-filter restoration succeeded, returning zero pending updates
and sending no offset. The original backend remained unchanged; all owned
generations stopped and staged credentials were removed. The new restoration
notice asks for `/status` confirmation again. The earlier status complaint's
cause remains unproven; restoring callback subscriptions fixes a separate,
identified filter-persistence risk.

**Renewed five-minute window:** the actual user sent the fresh exact text. The
specified model completed in the original session; both roles are now consumed
(**2/2**, no retries). Independent read-only restart verified the original
history, model, input and stop evidence, with the automatic result/outboxes/files
unchanged. The assistant named `InvoiceTotalTests` and its three methods but
said it could not report their execution result: the independently controlled
shell checks were not visible in its model conversation. **A9 had not passed
at that point.** The actual answer and explanation were delivered to Telegram.

Two coupled issues were corrected: the acceptance reader now waits for the
replacement executor after verified release, and the service explicitly
supplies the structured result receipt described above. The latter is verified
through real OpenCode and a local deterministic provider, not a further paid
task. This window's rollback took **25.667 seconds**; default update filtering
was restored with no offset and zero returned updates, the original backend
was unchanged, and all owned processes/credentials were cleared. Latest user
confirmation of restored `/status` was subsequently received.

**Post-fix live regression passed (2026-12-02):** a separate one-task grant was
used exactly once, without changing the exhausted two-task ledger, creating
events or rerunning the automatic task. The actual user continued the original
session and the model correctly reported the three passing tests, exit 0 and
independent AutoCal verification. Original history after restart and automatic
results/outboxes/files were unchanged. Rollback took 58.405 seconds; the original
backend was unchanged, polling filters restored and owned resources/credentials
removed. The user confirmed the restored Bot's `/status` reply. Evidence:
`target/a9-regression-validation.json`. This acceptance is text-only.

The live release gates remain: an actual logout/login startup cycle,
physical sleep across a deadline, live Telegram images, and shared/invited/imported and
recurring Calendar live behavior beyond the bounded permission remains pending.
Native Apple Silicon deployment is verified; Intel acceptance is explicitly waived.

## Approved execution boundary

The user selected **trusted-account execution on the dedicated 161 Mac** using
its existing account. No new macOS accounts are required. Shell, OpenCode and
MCP may access any files available to that account, including other projects and
credentials. Project routing, private directories and clean environments are
operational safeguards, **not an OS security boundary**.

Keep Chromium's own sandbox enabled; do not run tasks as root or elevate them.
Repository admission shared with the Bot, unknown-state blocking, no automatic
resubmission, dirty-worktree rejection, artifact validation and stop confirmation
remain mandatory. This architecture decision alone does not authorize reading
the existing Bot's credentials or switching its service. The separately approved
2026-12-01 bounded switch and minimal local credential extraction are recorded
in [the execution record](./M0_BOT_SWITCH_PLAN.md); installed configuration was unchanged.

The earlier strict-isolation probes remain historical diagnostics, not release
requirements for this revised mode. Their failures must not silently trigger
trusted execution; the browser probe requires an explicit flag.

### Trusted supervised lifecycle

**Current corrected architecture (2026-12-01): normal Git/build/test/browser
subprocesses are permitted. Kernel no-spawn, a VM and an OpenCode fork are NOT
prerequisites.** This implementation assumes a nonmalicious trusted account,
executor and tool contracts, one dedicated repository/session per supervised
executor, and foreground subprocesses with observable parent/group ownership.
It is **not proof against arbitrary adversarial daemon escape**. Unregistered
daemonization, remote MCP/background services, extra sessions, changed process
identities and uncertain teardown block continuation; they never authorize
signals to unrelated processes.

Opt in by adding this object to the existing project's private gateway config:

```json
"supervisor": {
  "executable": "/absolute/path/to/opencode",
  "runtime_directory": "/absolute/private/disposable-runtime",
  "mcp_servers": ["approved-local-browser-server"]
}
```

Use an explicit `http://127.0.0.1:<unused-port>` executor origin, one project,
private state/runtime directories, independent credentials and a nonroot account.
The coordinator launches and owns this executor; **do not start it separately**.
It clears the environment and supplies private `home/config/data/cache/state/tmp`
directories. Stage only independently approved model/MCP configuration there;
no global settings, live Bot credentials or automatic provider fallback.
Local MCP contracts must close their browser/children on disconnect/EOF; keep
Chromium's own sandbox enabled. Shell/build/test commands must remain foreground
and await their children, not hand work to launchd, cron or unrelated services.

The supervisor:

* Exclusively locks its state/runtime, journals a random generation **before**
  spawn, captures the child handle and creates a private owned process group.
  `/api/info` must match the launched executable's reported version and that
  child PID.
* Binds its generation to the admitted run and secret lease token. A completion
  candidate requires this submission's inbox/message identity and subsequent
  terminal timeline evidence; idle alone is insufficient.
* Cancels queued inbox entries, interrupts the exact session, removes owned
  executor shells, disconnects only registered MCPs, and independently checks
  empty active/inbox/permission/shell state and disabled MCP state.
* Stops the owned group, retains the unreaped direct child as its group-ID anchor
  until the last signal, reaps it, and verifies the group and every observed
  descendant are absent. It never signals a persisted PID after restart or an
  escaped group. PID reuse, identity changes, survivors and inspection failures
  retain quarantine.
* Atomically archives the run/session/deadline and stop receipt and releases **only the matching
  repository/run/generation/lease**, then starts a fresh generation with the same
  database/session history. No HTTP release route or caller `stopped` flag exists.
  HTTP acknowledgements, inactivity, Bot exit and deadlines alone never release.
* On restart, unknown launch/running generations remain quarantined, with no
  executor launch or replay. The narrow recoverable crash window is a durable
  **quiescent STOPPING** generation: startup independently verifies all recorded
  PIDs and its group absent before exact transactional release. Surviving or
  reused PIDs block recovery; nothing is killed from a disk record. A crash before
  verified quiescence needs diagnosis, not automatic unlocking or state deletion.

State inspection includes the current generation phase and `last_completed`
run/session receipt (without secret lease tokens). Readiness advertises
`autocal-m0-supervised-v1` and `supervised_continuation: true`; generic
`unlock_supported` stays false. The independent Bot accepts explicit
`readOnly: false` only with this contract, and checks it before each text request.
The external-executor legacy mode remains inspection/stop-only for the live Bot.
Ordinary Bot startup and its broader API workflow remain unchanged.

Verified without inference, Telegram, production changes or additional spend:

```sh
mkdir -p target/test-runtime
TMPDIR="$PWD/target/test-runtime" cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
npm test
node scripts/m0-supervised.mjs /absolute/path/to/opencode
```

Latest offline validation: **33 Rust tests**, strict Clippy and Rustfmt;
**14 Node tests** with the real writable Bot-controller integration enabled;
**22 targeted independent Bot tests** including actual Rust-gateway SDK
contention. Bot source was unchanged in this step; its previously recorded full
baseline was **3660 passed, 7 skipped** (236 files), build/typecheck/lint passed.

First enrollment rejects nonempty unmanaged home/data/cache/state/tmp directories
and binds the canonical runtime/executable to the repository. Stage credentials
in the private configuration, not by importing an old executor database.

The real no-inference probe executes and interrupts a shell with descendants,
opens a synthetic page in sandboxed Chromium through a registered local MCP,
checks known MCP/browser exits and heartbeat cessation, rotates the executor,
continues a shell in the **same ID**, restarts the coordinator and checks original
history. Redacted receipt:
`target/m0-supervised-result.json` (includes its private fixture directory).
Two deterministic local HTTP responses also
verified real OpenCode text completion and continuation after coordinator restart,
with zero real inference. Synthetic HTTP additionally verifies
text completion/continuation, idle/ACK refusal and restart; Rust tests exercise
real foreground children, stale proof rejection, ambiguous survivors and
quiescent-only crash recovery. Actual coordinator SIGKILL tests verify surviving
executor quarantine, absence-without-quiescence refusal, and recovery after
durable quiescence plus observed owned exit. Those probes did not use paid inference.

**Latest live acceptance (2026-12-01): PASSED.** After two bounded windows without
an exact matching submission, the separately approved corrected retry sent the
explanation and task as separate Telegram messages. One incoming exact task
consumed slot 3: **all 3/3 additional model-task slots are now consumed**.
The specified `openrouter/deepseek/deepseek-v4.1-flash-1017` model completed actual
read/write tools; the result exactly matched the baseline nonce. The exact
baseline session `ses_dce60abf4ffesvXwx55BuGPIvi`, its original history, supervisor
stop/release evidence and history after coordinator restart were verified.
Downtime was **22.944 seconds**; original Bot PID **70668** was restored, with
backend PID **19830** healthy and unchanged. All owned resources stopped and
staged credentials were removed. The latest receipt is
`../target/m0-continuation/telegram-result.json`; earlier receipts are preserved.
This supersedes historical unused-slot/pending-live statements below, but does
not declare all M0 gates or development complete. The user subsequently confirmed
the restored Bot's `/status` reply was normal and requested continued development:
[execution and rollback record](./M0_BOT_SWITCH_PLAN.md).

## M0 exit evidence and M1 offline implementation

The approved M0 exit row is now supported by the real same-session continuation
receipt above, existing owned Shell/MCP/browser teardown and permission probes,
and an additional **actual writable `AutoCalController` → SDK → Rust gateway**
contention test. The automatic HTTP entry and Bot controller race for one lease;
both directions refuse overlap, the unavailable coordinator has no fallback,
and only supervised owned exit allows continuation. This uses synthetic local
HTTP/process fixtures, **not Telegram polling or paid inference**. The user
confirmed the restored original Bot's `/status` responds normally.

The gateway now samples macOS
[`mach_continuous_time`](https://developer.apple.com/documentation/kernel/1646199-mach_continuous_time)
(Apple explicitly specifies that it advances while asleep), converts
using `mach_timebase_info`, and persists its anchor plus `kern.bootsessionuuid`
alongside UTC. A >2-second divergence from the original UTC/continuous anchor,
continuous-clock regression, an unmeasurable clock, or a reboot with an active
run latches a durable fault. New dispatch is blocked; existing runs enter the
one-shot stop/reconcile path without releasing their leases. Same-boot process
restart retains the anchor and original 900-second deadline. Tests inject
900-second sleep, forward/backward jumps and reboot; the actual macOS API is also
read on this host. **No host sleep was performed.** Physical sleep/wake execution
acceptance (M2/A12), both-hardware release testing (M4), and full A9 Calendar →
report → Bot acceptance remain pending, not additional paid M0 probes.

M1 adds `calendar.rs`, `config.rs`, `discovery.rs` and a deliberately
**non-executing** CLI. It reuses the private SQLite/WAL/FULL gate database and
exclusive process lock:

* Private configuration validates canonical Git roots (including symlink
  aliases), registered verification versions, executable argument arrays,
  in-repository verification directories, expected exits and PNG requirements.
  Commands are snapshotted from configuration, never assembled from event text.
* Calendar v3 HTTPS transport has bounded responses, timeouts, no redirects,
  no proxy and no automatic retries. Time-window listing uses `singleEvents`,
  all pages and `showDeleted`; it **never mixes `syncToken` with time bounds**.
* Each scan fixes its cutoff, overlaps by one second, and segments backlog into
  days from `min(last_complete_scan, cutoff - 30 minutes)`. A segment advances
  only after every page is durable. Start-time filtering handles Calendar's
  **end-time** `timeMin` semantics. Initial activation intentionally does not
  audit arbitrary historical events; newly appearing events already older than
  the replay window can be missed.
* UTC offsets and named time zones are parsed; ambiguous/nonexistent naive DST
  times and all-day events are rejected. Cancellation, invalid source/alias,
  overdue events and foreign claims have persisted reasons. `(calendar_id,id)`
  identifies each recurring instance; re-scans cannot reset terminal/unknown
  state, except that a terminal event moved by the user to a new start time is
  re-armed as a fresh candidate while the old run stays in the ledger. On the
  next claim, stale AutoCal-owned terminal markers are replaced; foreign markers
  still block, and edits without a start-time change never revive a terminal run.
* Before claims, the client reads the complete calendar ACL: every writer/owner
  must be an explicitly configured individual user. Broad/default/domain/group
  writers fail closed. Event policy additionally requires a self-organized
  default event on this dedicated calendar, an allowed creator, no attendees,
  and no `privateCopy`. Email matching alone never establishes modification
  authority. **Real shared-calendar, invitation and import behavior remains an
  M1 live acceptance requirement**, not a proven property of these fixtures.
* A fresh event read validates timing and updated user instructions. The durable
  run ID, instruction/verification snapshot and `CLAIMING` intent precede the
  `If-Match` PATCH. Only private claim properties are patched, preserving other
  private keys and all user text, with `sendUpdates=none`. A second GET verifies
  the exact run/claimant/state and semantic instruction, not merely the new ETag.
* 412/definitively rejected claims remain candidates for a later explicitly run
  scan within the window; there is no immediate retry. Lost/ambiguous replies or
  a crash after intent use GET-only reconciliation of that same run, **never
  another PATCH**. Unconfirmed claims remain `NEEDS_REVIEW`, even after restart.
  M1 never creates executor sessions, runs verification commands or sends
  Telegram messages. `CLAIMED` is not execution permission or task success.

### M1 local usage

Example private configuration (replace paths with an existing disposable Git
repository and private state directory; do not use the installed Bot's config):

```json
{
  "execution_mode": "trusted-account",
  "calendar_id": "tasks@example.com",
  "claimant": "local-m1",
  "state_directory": "/absolute/private/m1-state",
  "allowed_writers": ["owner@example.com"],
  "projects": {
    "demo": {
      "directory": "/absolute/disposable/repository",
      "verification_version": "v1",
      "verification": [{
        "program": "/usr/bin/true",
        "args": [],
        "directory": "/absolute/disposable/repository",
        "expected_exit": 0,
        "artifacts": []
      }]
    }
  }
}
```

`true` is a synthetic example, not a meaningful project acceptance criterion.
Use actual project checks before M2. Config files must be owned, regular,
non-symlink files with mode `0600`; root/effective-UID changes are refused.

A local fixture contains `access` ACL rules and `events` in Calendar JSON form:

```json
{
  "access": [{"role":"owner","scope":{"type":"user","value":"owner@example.com"}}],
  "events": [{
    "id":"instance_1", "etag":"\"v1\"", "status":"confirmed",
    "summary":"[demo] Verify configured checks", "description":"Run the checks",
    "start":{"dateTime":"2027-01-15T08:00:00Z"},
    "organizer":{"email":"tasks@example.com","self":true},
    "creator":{"email":"owner@example.com"}
  }]
}
```

```sh
cargo build --locked
target/debug/autocal m1 check /absolute/private/config.json
target/debug/autocal m1 simulate /absolute/private/config.json fixture.json 1800000000000
target/debug/autocal m1 inspect /absolute/private/config.json
```

Simulation is network-free and persists only its own synthetic claims, with
transport identity bound to its state directory. **Simulation state cannot be
reused as live Google evidence.** The fixture file is not modified.

The separately guarded `m1 scan-claim <config>
--calendar-access-approved <private-access-token-file>` command performs one
real discovery/claim pass; it can **write Calendar claim metadata**. It is
implemented but **has not been run against live events**. There is no integrated OAuth login,
credential discovery, service-account import, token refresh or background service
installation. Live M1 needs the dedicated Calendar ID, approved writer list and
explicit permission for the chosen credential setup plus bounded test-calendar
ACL/event reads and conditional writes. Do not paste credentials into chat.

### Periodic Calendar backup and disaster restore

The scheduler writes a versioned backup of **future** appointments without
ever writing to Calendar during backup. By default snapshots live in the
private `0600` file / `0700` directory tree `<state_directory>/calendar-backups`;
an explicit private directory (for example on an external disk) can be chosen
in configuration:

```json
"backup": {
  "directory": "/absolute/private/calendar-backups",
  "interval_seconds": 3600,
  "retain": 30
}
```

`interval_seconds` defaults to 3600 and `retain` to 30. The service runs a
backup at startup and then on that interval. Each successful scan reads the
complete upcoming event list (all pages, `singleEvents=true`, no `syncToken`),
verifies the Calendar writer ACL, drops cancelled and already-past events, and
atomically writes an immutable checksummed `snapshot-<ms>-<sha>.json` plus
`latest.json`. Event fields AutoCal does not model (`end`, `location`,
`reminders`, recurrence expansion fields, ...) are preserved verbatim. A failed
or partial page scan leaves the previous `latest.json` untouched. Old snapshots
are pruned by `retain`, but the newest non-empty snapshot is always kept even if
a later scan sees an unexpectedly empty calendar, and `status.json` records the
last success/failure and any sharp drop anomaly.

Backup is strictly read-only. Restore is an explicit, operator-confirmed CLI
action and treats Calendar as the only source of truth:

```sh
autocal backup status --config /absolute/private/config.json
autocal backup sync --config /absolute/private/config.json   # optional manual read-only sync
autocal backup restore plan --config /absolute/private/config.json
# Stop the AutoCal service before applying (the command takes the state lock).
autocal backup restore apply --config /absolute/private/config.json \
  --operator NAME --reason "Calendar data loss" --evidence "incident ticket" \
  --confirm-calendar CALENDAR_ID --confirm-missing N
```

`restore plan` never writes Calendar. It paginates the current Calendar, then
looks up every future backup event by its original id (and by the deterministic
restore id for an earlier partial restore). Existing events are left byte-for-
byte untouched even when their time or description differs from the backup;
cancelled events in Calendar are respected and never resurrected; events that
already moved into the past are skipped. Only events that are definitely absent
(`404`) are listed as `missing`. Any Calendar-only event, newer `updated` time,
or modified same-id event makes the plan report `snapshot_is_stale` with reasons;
`apply` refuses to proceed unless the operator explicitly adds
`--allow-calendar-ahead` after reviewing the plan, and even then it still only
creates missing events and never patches or deletes anything.

`apply` re-plans under the state lock, requires the exact Calendar id and
`--confirm-missing N` from the reviewed plan, writes a durable journal and
receipt, and inserts each missing event with a deterministic base32hex id
(`autocalrestore<sha256>`) plus private marker `autocal.restore_id`. The payload
preserves summary, description, location, start/end, recurrence field if
present, reminders, and user extended properties, stripping only old AutoCal
claim/run ownership markers so a restored event is not permanently blocked.
A lost insert reply is reconciled by GET on the deterministic id; the insert is
never blindly replayed. Re-running restore is idempotent and reports already
restored events. Recurring events are expanded by Google (`singleEvents=true`)
and restored as individual future occurrences; the original RRULE series is not
reconstructed. Snapshots contain private Calendar content, so keep the backup
directory private and choose a backup directory outside the repository.

### Permanent Google Calendar setup

The user requested reuse of the existing AgentCal OAuth client instead of a new
Cloud project or a temporary calendar. On 2026-12-01, an independently authorized
setup created **one permanent `AutoCal` calendar**, timezone **Asia/Tokyo**.
Google account identity, calendar metadata and private owner ACL were verified.
No events were created, no existing calendars or ACLs were changed, and
AgentCal's configuration and Keychain record were not overwritten.

The opt-in [bootstrap helper](./scripts/google-calendar-bootstrap.py) reuses the
explicitly supplied AgentCal source/config and its existing Python `httpx`
dependency. It requests `calendar.app.created`, `calendar.acls.readonly`, and
OpenID/email for owner verification. Credentials and receipts belong in an
owned private directory outside the repository. Creation intent is fsynced
before the single POST; failures never trigger a second creation. The
`--verify-existing` mode reads the recorded calendar ID without creating it.
This helper is not the scheduler's token refresh implementation.

Google's secondary-calendar ACL includes an owner entry whose user value is the
calendar ID itself. This exact self-owner is not an extra human writer, but
cannot replace a separately approved account. The first verification conservatively
stopped at that entry; after correcting the rule, read-only re-verification of
the original calendar succeeded without a second creation or any ACL mutation.
Future tests must stay within the separately approved bounded synthetic-event
scope; the permanent calendar must not be deleted as test cleanup.

Bootstrap regression checks:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -p test_google_calendar_bootstrap.py
```

Validation commands (all local; the Bot controller path opts into the real
independent adapter test, not Telegram):

```sh
mkdir -p target/test-runtime
TMPDIR="$PWD/target/test-runtime" cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
AUTOCAL_M0_BOT_CONTROLLER="$PWD/../opencode-telegram-bot-m0/dist/autocal/controller.js" \
  TMPDIR="$PWD/target/test-runtime" npm test
```

## Local M0 probes

Requirements: macOS, Rust/Cargo and Git (`sandbox-exec` only for historical
isolation probes). The API probe additionally
requires Node.js 22+ and the configured OpenCode executable. It accepts any
version the executable reports (`/api/info` is compared against `--version` of
the binary that was launched).

```sh
cargo test --locked
cargo run --locked -- m0 sandbox
cargo run --locked -- m0 gate
node scripts/m0-opencode.mjs /absolute/path/to/opencode
node scripts/m0-opencode.mjs /absolute/path/to/opencode --sandbox
node scripts/m0-opencode.mjs /absolute/path/to/opencode \
  --coordinator /absolute/path/to/autocal
```

The Rust probe creates a temporary Git repository, output directory and synthetic
canaries. It verifies authorized reads/writes, blocked key reads, blocked writes
to other projects/runs, child-shell restrictions and symlink handling. The tests
also deliberately use an ineffective policy and require the probe to reject it.
The experimental profile must start in its authorized working directory; a
denied working directory can abort shell startup, which is a probe failure, not
proof that a forbidden operation was blocked.

The Node.js script is an M0 test harness, not a second application runtime.
It clears the child environment, uses private temporary HOME/XDG directories,
checks the resolved OpenCode database/config/data paths, and starts an independent
loopback service with a generated test password. Before creating a session it
checks the server PID/version and requires unauthenticated requests to fail.
Connection refusal and startup HTTP 503 are retried within a bounded readiness
window; other HTTP failures do not count as readiness.
It then creates an empty session in a synthetic repository, restarts its own
service and checks that the same session and project are retained. It also checks
explicit permission denial and creates/rejects a synthetic pending permission
request, asserting that it no longer remains pending.

With `--sandbox`, the real OpenCode server inherits the shared experimental
[filesystem profile](./sandbox/m0-filesystem.sb). Runtime data, project files
and artifacts have separate allowlisted directories; synthetic scheduler keys,
other projects and other runs are outside them. Only the probe's loopback port
is permitted for network traffic. The harness executes commands through the real
OpenCode shell API and checks exit codes, captured output, file contents and
symlink denial. It then asks the API to stop a shell with a sleeping child and
checks that both PIDs are gone, rather than trusting HTTP 204.

The profile needs read access to public system TLS/timezone resources and
permission to signal self/children/processes in the same sandbox. Initial
experiments caught startup failures and an HTTP 204 that left both test processes
running because the sandbox denied those signals. The corrected profile passes
the direct-child stop check; this is not proof of arbitrary detached descendant
cleanup or interruption of model/MCP execution.

The Rust gate probe uses a private SQLite database with WAL, `synchronous=FULL`
and an atomic unique lease per canonical repository root. Two independent CLI
workers representing automatic and manual entry points compete for the same
repository through a symlink alias: exactly one must acquire it. A different
repository remains available. Killing the winner and reopening the database
must leave its repository blocked; a stale token cannot release a replacement
lease. The probe releases the old lease only after confirming its own task-free
worker has exited.

This is a coordinator storage/admission prototype, not a deployed Bot integration
or a production unlock command. The internal `gate-worker` is a synthetic test
helper and must not be used to wrap real tasks. Callers must still prove that all
execution has stopped before releasing a lease. The prototype explicitly rejects
Git worktree `.git` pointer files until shared repository identity is implemented;
it must not silently grant separate locks to them.

### M0 coordinator HTTP gateway

The [Rust coordinator](./src/coordinator.rs) now exposes an authenticated,
loopback-only admission gateway backed by the same durable SQLite gate:

```sh
cargo build --locked
cargo run --locked -- m0 coordinator /absolute/path/to/private-config.json
```

**Use only disposable test repositories and executors.** The configuration must
be an owned regular file with mode `0600` (or stricter), at most 64 KiB. It requires
`execution_mode: "trusted-account"`, `listen` (a loopback socket address, port 0
allowed for tests), a random `token` of at least 32 header-safe ASCII characters,
an absolute `state_directory` and a `projects` object. Each project alias maps to
an absolute `directory`, a loopback HTTP `executor_url` origin and its separate
`executor_password`. The executor uses Basic user `opencode`; clients use
`Authorization: Bearer ...` and `X-AutoCal-Project`. Never commit credentials.
Startup prints only the listening address, mode and recovery policy.
Root/changed-effective-UID execution, remote origins, shared config files and
worktree/gitdir pointer files are rejected.

The current API whitelist is deliberately small:

- `GET /api/session/{id}`: verify the launched executor's reported version and
  exact session/project directory before returning the original session.
- `POST /api/session/{id}/prompt`: accept only nonempty `text` and optional
  `delivery: "queue"`; acquire the canonical repository lease **before** sending.
  Concurrent automatic HTTP and manual SDK requests share this gate, including
  project aliases that resolve through symlinks.
- `POST /api/session/{id}/interrupt`: allow stop requests even when blocked,
  but retain the lease. HTTP success and idle status do not prove descendants
  stopped.
- `GET /autocal/repository`: inspect the selected canonical repository's retained
  block and run record, even when its executor is offline. No lease token or
  executor credential is returned.
- `GET /autocal/readiness`: check authenticated executor version and durable
  storage before the independent Bot polls. Readiness is not stop proof.
- `GET /api/session/{id}/message`: validate the original session/project, then
  fetch a bounded snapshot (`order=desc&limit=10`, fixed by the gateway).
  No caller-controlled query or broad event/file proxy is enabled.

Other routes/methods, query parameters, browser-origin requests, duplicate
credentials and ambiguous project headers are refused. There is no transparent
fallback, proxy-environment use, upstream redirect or request retry. Request
bodies have a 1 MiB limit and 5-second read deadline; executor responses have a
4 MiB limit and 10-second request timeout.

**Without `supervisor`, all admitted writes retain their leases, including successful submissions,
HTTP errors, lost responses, interrupts and coordinator restarts.** Admission
atomically persists a run ID, original session/project, UTC start and 900-second
deadline with the lease, before any write is forwarded. Lost responses and
acknowledgements both lead to `NEEDS_REVIEW`, with distinct reasons; an interrupted
`DISPATCHING` record becomes unknown on restart, never resubmitted.

A watchdog checks the original persisted deadline and records a
one-shot interrupt intent **before** contacting the executor. Restart after that
intent cannot retry it. Version/session/project are revalidated, and acknowledgement
still does not release anything. A detected backwards wall-clock step latches a
durable admission block and schedules pending runs for stopping/review. Forward
steps can trigger conservative early stopping. This is a wall-clock safety
prototype, **not acceptance of sleep-inclusive elapsed-time accounting or complete
clock-jump detection**; actual sleep and independent elapsed-clock verification
remain pending. A stopped coordinator cannot enforce deadlines until restarted.
Sequential upstream checks can delay stop requests; this is not a hard runtime
or spending cap.

Existing pre-journal leases remain blocked with `run: null`; no session or stop
proof is invented for them. Only the opt-in supervised lifecycle above can issue
verified stop evidence and release a matching new run.
Reads remain available for inspection. There is no unlock endpoint; do not delete a real database to
force another submission. This is not yet a usable production task lifecycle:
session creation/listing, model selection, files, SSE and other normal Bot APIs
are not enabled. The independent Bot has a restricted supervised M0 startup, but the
normal Bot still does not select this gateway.

Two complementary checks now pass:

1. The real Bot adapter/SDK over HTTP against this compiled gateway and a synthetic
   executor: auth/routing rejection, redirect refusal, one winner across
   canonical aliases, interruption without unlock, SIGKILL/restart retention and
   a delivered prompt whose response is lost without retry or unlock.
2. `m0-opencode.mjs --coordinator`: real disposable OpenCode **2.4.3**, same-session
   authenticated reads, empty-session interruption and retained admission after
   coordinator restart. It sends **no model prompt**; this does not prove a real
   model task or Telegram continuation.

Run the SDK integration explicitly from the independent Bot copy:

```sh
AUTOCAL_M0_BINARY=/absolute/path/to/AutoCal/target/debug/autocal \
  npm test -- --run tests/opencode/autocal-client.test.ts \
  tests/opencode/autocal-coordinator.test.ts
```

The new integration test is skipped when the binary variable is absent; the
standalone Bot's default tests do not require Rust. The source copy's locked
`@opencode/client` is **2.0.16**, distinct from **2.4.3** observed in the installed
Bot. These checks cover the tested interfaces, not compatibility of every
deployed SDK operation.

The default and `--coordinator` probes do not invoke models, access Calendar/Telegram, read the
existing Bot's `.env`, or change existing service configuration. Temporary
services are stopped and generated fixtures removed on normal completion or
reported failure. The API harness also handles SIGINT/SIGTERM; SIGKILL or machine
failure cannot guarantee cleanup. Service output is not forwarded wholesale
because it can contain pairing credentials; only bounded, filtered startup error
lines are reported. API/startup failures remain fatal.

**Evidence has limits.** Without `--sandbox`, the API probe only tests contracts.
With it, the server and shell children are sandboxed, but model-driven tools
and combined outer-sandbox browser execution remain unverified. An empty persisted session does not prove
that the human Bot can continue a real task, and synthetic admission workers are
not the real Bot. Do not deploy the experimental sandbox policy as a complete
executor security boundary.

### Browser/MCP probe

```sh
npm ci
npm run m0:browser:install
npm run m0:browser
# Only on the approved dedicated host, explicitly accepting same-account access:
npm run m0:browser -- --trusted-account
```

The test-only lockfile pins `@playwright/mcp` 0.0.86, MCP SDK 1.32.2 and
Playwright 1.66.0-alpha-2026-11-18 (the version required by this MCP release).
This prerelease toolchain is experimental, not a production compatibility claim.
The installer uses an absolute project-local `target/m0-browsers` cache even
when npm is invoked with `--prefix` from another directory.

The probe serves only synthetic HTML over loopback, starts a separate stdio MCP
instance inside the filesystem sandbox and explicitly enables Chromium's own
sandbox. It uses private per-run HOME, temporary files, Unix sockets and output
directories. Browser-specific additions permit read-only tooling, Chromium's
Mach rendezvous namespace and Unix sockets under this run's runtime directory;
they do not modify the shared OpenCode profile or permit other project writes.
Planned assertions require the page's DOM marker, one 640x480 PNG in this run's
artifact directory and rejection of an out-of-run screenshot path.

**Outer-sandbox result: FAILED, before screenshots.** Full Chrome attempted to create
singleton state outside the allowed runtime. Using Chromium's headless shell
removed that requirement; after allowing its scoped IPC, child startup reported
`sandbox initialization failed: Operation not permitted` and the target crashed.
This is evidence that the tested macOS/Chromium/outer-sandbox combination does
not yet work, not proof that all alternative isolation implementations fail.
The harness exits nonzero and preserves bounded diagnostics; it does not retry
without Chromium's sandbox. Browser rendering and screenshots in this outer
sandbox, browser file isolation and descendant-stop acceptance remain unverified. Normal/error cleanup
closes its MCP/browser, removes its fixture and stops its local HTTP server;
SIGINT/SIGTERM request cleanup, but SIGKILL cannot guarantee it.

`--trusted-account` replaces the abandoned `--identity` experiment. It requires
a non-root, unchanged real/effective UID, uses the current account without an
outer `sandbox-exec` wrapper and still **enables Chromium's own sandbox**. It
prints the trust boundary explicitly and uses only synthetic HTML. No production
configuration or credentials are loaded. The old flag is rejected, not silently
reinterpreted. Browser and screenshot assertions remain required; changing the
trust boundary alone is not a passing result.

The out-of-run screenshot check tests MCP's application-level path handling,
not resistance to arbitrary code running under the same account. Model-driven
tools, full process lifecycle handling and live Bot continuation remain separate
acceptance gates.

**161 trusted-account result: PASSED (2026-12-01).** On macOS 27.0.1 arm64,
Node.js 22.14.0, existing UID 501, the real MCP client rendered the synthetic DOM,
produced exactly one 640x480 PNG in its per-run directory and rejected an
out-of-run screenshot path. Chromium's own sandbox was explicitly enabled.
Dependencies and browsers were installed only in a private disposable directory
using the lockfile and an empty environment/private HOME. No model prompts,
Calendar calls, Telegram calls or live Bot connections were involved.
After the run, no experiment MCP/browser processes or browser fixtures remained;
the private test directory, downloaded browsers and dependency cache were removed.
Three local regression tests passed for rejecting the obsolete identity flag,
root execution and a changed effective UID.

## Observed results (2026-12-01)

- Local platform: macOS arm64; Rust/Cargo 1.98.1, Node.js 22.14.0.
- Synthetic shell isolation: passed; ineffective-policy rejection: passed.
- OpenCode 2.4.3: authenticated API access, rejection of unauthenticated requests,
  project session creation and session recovery after service restart passed.
- Combined OpenCode/sandbox probe: authorized shell operations, blocked canary
  access and writes, symlink/child restrictions, tool exit/output evidence and
  direct shell-child termination passed. Explicit deny and pending-permission
  rejection passed without model calls.
- Durable gate prototype: cross-process contention, canonical aliases,
  independent repositories, owner-crash retention and stale-release rejection
  passed. An independent M0 Bot entrypoint uses the gateway; the live human Bot
  has not been connected.
- SSH access to the other Mac is now working with the user-authorized key.
  Read-only inspection identified `@grinev/opencode-telegram-bot` **0.30.1**,
  installed with `@opencode/client` **2.4.3** and `@opencode-ai/sdk` **1.19.6**.
  No `.env`, private-key contents, runtime session data or service logs were
  read, and no remote service was modified or restarted.

### Deployed Bot inspection

Evidence below refers to the installed package's `dist/` files, not a claim that
live Telegram continuation has passed:

- `opencode/client.js:18-34` selects V1/V2 from configuration; the V2 adapter
  reads the active service target on each request. The deployed package supports
  V2, but the currently configured backend/version has not been inspected.
- `bot/callbacks/session-callback-handler.js:205-223` retrieves the selected
  session and stores that selection. `opencode/v2/client.js:148-156` submits
  prompts with the supplied session ID. This is a plausible original-session
  continuation path, not a replacement-session workflow.
- `opencode/server-target.js:12-14,29-32` maintains one active service target
  shared by requests. Switching that target is not evidence of simultaneous
  per-project routing to independently sandboxed services.
- `app/services/run-control-service.js:3-15` checks Bot foreground/attached busy
  state. `opencode/v2/client.js:419-442` uses session activity and the session
  inbox. These mechanisms alone do not establish an atomic, crash-persistent
  repository lock shared with AutoCal or exclusion between different sessions
  in the same repository.

Before a live integration test, determine how the remote Bot will reach the
dedicated executor and select the correct backend without silently changing the
existing workflow. The local temporary API probe does not establish this route.

### Independent Bot adapter

The approved eventual runtime is the **161 Mac**, colocated with the existing
Bot; this Mac remains the development host. Adaptation is confined to the
independent [Bot source copy](../opencode-telegram-bot-m0/), pinned to upstream
v0.30.1 (`71019d3edfa308dc3b07c9b3a8b4de58306d6172`). No installed Bot,
production token, connection configuration or remote service has been changed.
Deployment and any real connection switch still need separate approval.

Its opt-in `createAutoCalProjectClient` factory pins requests to a loopback
coordinator origin and project alias, sends coordinator authentication, prohibits
redirects and keeps the supplied session ID. Transport tests use the real V2 SDK
with a stub HTTP transport and cover unauthorized/busy/unavailable responses,
lost responses and immutable routing. It does not retry ambiguous submissions
or fall back to a direct executor.

Build, type-check and lint passed; with the coordinator integration enabled,
the Bot suite passed 235 files with 3655 tests passed and 7 skipped. AutoCal's
18 Rust tests, strict Clippy and 13 Node lifecycle/model-probe tests also passed.
The separate `start:autocal-m0` entrypoint now supports private configuration,
authorized synthetic Telegram updates, project selection, persistent attachment
to the original session, bounded history, stop requests and durable status.
Live configuration defaults to inspection through explicit `readOnly: true`.
Explicit `readOnly: false` now requires the supervised gateway contract before
startup and before each text submission; live execution approval is still pending.
Preflight checks readiness before polling, and an exclusive private polling lock
prevents overlapping independent instances using the same state directory.
It does not load the production Bot `.env`, use its process manager or alter
normal startup. See the [Bot instructions](../opencode-telegram-bot-m0/README.md#independent-m0-startup-live-approval-required).
No live Telegram instance was started. Prompt HTTP 200/202 and empty interrupt
acknowledgements are tested against the pinned SDK; the HTTP integration now
also forces a manual-first success, not just an automatic-first rejection.

Lifecycle tests cover transaction rollback on failed intent persistence, crash
recovery without replay, fixed deadlines across reopen, one-shot stop intent,
backwards-clock blocking and a real HTTP synthetic interrupt that retains the
lease. These demonstrate fail-closed handling, not complete execution-lifecycle
locking or live Telegram continuation.

M0 remains open. Next gates are actual Telegram same-session continuation,
integration of the shared gate with both real entry points, broader lifecycle acceptance
and sleep-aware timing. The additional controlled browser/interruption results
below do not discharge these broader requirements.
No M1 Calendar integration has started.

### Historical no-spawn diagnostic — not a prerequisite

**Superseded by the user's correction allowing normal subprocesses.** The
experiment below is historical only. Its Git incompatibility does not block the
trusted supervised lifecycle above, and no new non-VCS or executor-fork decision
is needed. Its receipt remains diagnostic, never release authority.

**2026-12-01: investigated, not enabled.** This is a new bounded experiment, not
another claim that arbitrary descendants cannot be checked. macOS can deny
process creation for this executor. The problem is the **repository contract of
stock OpenCode 2.4.3**, before any model or tool runs:

```
POST /api/session with a Git repository location
  -> Session.create -> Project.resolve -> Git.repo.discover
  -> git rev-parse --git-dir --git-common-dir --show-toplevel
  -> posix_spawn: EPERM -> HTTP 500
```

Reproduce without credentials, inference, Telegram or installed-service changes:

```sh
node scripts/m0-no-spawn.mjs /absolute/path/to/opencode
```

The opt-in harness uses the new experimental
[`sandbox/m0-no-spawn.sb`](./sandbox/m0-no-spawn.sb) and a native negative/control
probe. It has **no `process-fork` or `mach-lookup` allowance**; executable
replacement is limited to the exact launched binary; outbound connections are
limited to one owned deterministic HTTP fixture. It checks:

* Kernel denial of `fork`, `posix_spawn` of the **same allowlisted executable**,
  other executable replacement and an unlisted owned loopback listener. The
  unrestricted negative control must fail.
* Literal marker writes, denial of runtime/project configuration writes, and
  denial of a marker symlink targeting runtime configuration.
* Real 2.4.3 startup/authentication, and the repository-discovery failure above.
* The obvious workaround also fails: pre-create the repository session in a
  separately labeled trusted Git-capable bootstrap (no prompt/inference),
  stop that server, then restart under the strict policy. Reading the original
  session works, but **posting a text-only continuation to that same ID returns
  HTTP 500 with the same `Git.repo.discover`/`posix_spawn` denial**, before the
  synthetic model transport is reached. The bootstrap is explicitly not a
  no-spawn generation and never authorizes release.
* As a **separate non-VCS counterexperiment**, real file-tool execution using
  deterministic local HTTP responses, default-deny session permissions,
  denied `.opencode/opencode.json` editing, and unchanged protected config.
* Reaping the captured server child, restarting with the original database,
  reading the same session and original completed tool ID, and a synthetic
  text continuation in that same session. No replacement session is created.

The receipt is `../target/m0-no-spawn/no-spawn-result.json`. Five local synthetic
HTTP responses were used; **zero real inference submissions** and no paid model
were used. The reserved live task remains available. All four owned executors are
reaped before fixture removal. Session IDs in this receipt are therefore
evidence, not live attachment targets. This experiment neither calls the gate
nor releases a lease; its receipt is explicitly **not release authority**.

**Why this historical policy was incompatible:** the existing gate requires a
canonical repository with a `.git` directory and the gateway binds the session
to that exact directory. Removing/hiding `.git`, substituting a sibling
workspace, allowing “just Git” children, or accepting a caller's profile/PID
assertion would change that contract, not prove it. The non-VCS result is
promising but does not silently replace repository acceptance. Also, the real
tool catalog still advertises `opencode_worktree_remove` alongside
`edit/read/write`; a permissions array is not a complete executor seal.

The former suggestions to use a non-VCS workspace or adapt OpenCode to eliminate
Git spawning are withdrawn. The approved path preserves repository identity and
normal subprocess support. Current supervision/recovery and validation are
described above; this historical harness does not implement that release protocol.

### Authorized real-model probe

The original default MLX endpoint at `127.0.0.1:9988` was unavailable; that
preflight submitted no inference and did not fall back automatically.
The user explicitly selected **`openrouter/deepseek/deepseek-v4.1-flash-1017`**
for the isolated test instance. The global default and existing Bot remain unchanged.

**161 result: PASSED (2026-12-01).** One synthetic task was submitted through
the coordinator to real OpenCode 2.4.3. The selected model completed a file-write
tool, and the harness independently checked the exact `marker.txt` contents.
The original session remained readable after coordinator restart and its lease
remained blocked after completion, interruption and restart. Owned test servers
were stopped before their private runtime, including the copied credential, was
removed. This does not prove interruption of an active model/MCP task, arbitrary
descendant termination, safe lease release, or live Telegram continuation.

### Additional authorized browser/interruption acceptance

The user subsequently approved **at most three additional short synthetic tasks**
on the same selected model, and **planning only** for an existing-Bot temporary
switch. As of this continuation, **2 additional tasks are consumed; 1 remains
reserved for a separately approved live test**. No live switch or Telegram call
was made. Model counting is not an API-call/token budget or a hard spending cap.

`scripts/m0-budget.mjs` fsyncs an exclusive immutable intent slot and its parent
directory before each additional submission. Failed/uncertain delivery consumes
the slot; this harness cannot use the Telegram-reserved third slot. Receipt
updates use fsynced atomic replacement. There is no ambiguous resubmission.

- Two initial MCP preflights submitted **zero** prompts (incorrect location
  query encoding, then an empty catalog). The verified v2 fixture path now uses
  bracketed location parameters and explicitly installs only the selected local
  MCP in the disposable project through its authenticated administration API.
  That administration route is **not** exposed by the coordinator.
- **Additional task 1: not accepted.** Browser tool calls completed, but a named
  screenshot was workspace-relative rather than artifact-directory-relative.
  The verifier failed instead of manufacturing success. Its slot remains consumed.
- **Additional task 2: passed the combined controlled experiment.** The model
  navigated the synthetic loopback page, read its unique DOM marker, produced a
  default-named 640×480 PNG in the run artifact directory and closed Chromium.
  Chromium's sandbox remained enabled. It then started the single-use controlled
  `wait_wait_probe` MCP tool. While that tool and its heartbeat child were active,
  the harness interrupted through the coordinator. It observed MCP cancellation,
  the exact child's exit and an unchanged heartbeat across a further observation
  window—not just HTTP acknowledgement or session idle.
- Executor restart preserved the **same nonempty session and actual tool IDs**.
  Coordinator restart preserved its repository block. No continuation prompt was
  submitted, and no lease was released. The controlled cancellation result does
  not prove arbitrary detached/escaped descendant cleanup.
- All 17 observed owned processes were gone during final cleanup without cleanup
  signalling. Private fixture runtimes, including the selected-provider credential
  copy, were removed. Receipts and the synthetic PNG remain under
  [`../target/m0-continuation/`](../target/m0-continuation/); the key receipt is
  [`interrupt-result.json`](../target/m0-continuation/interrupt-result.json).
  These removed fixture session IDs are evidence, not live attachment targets.

The new readiness/history routes were also tested against a fresh real OpenCode
2.4.3 executor **without any model submission**. The existing Bot's launch PID
remained 48317 across the work; installed settings, `.env`, service logs, token,
global default and existing executor services were not changed.

The requested [temporary-switch/rollback plan](./M0_BOT_SWITCH_PLAN.md) specifies
endpoints, complete supported M0 route scope, backup/rollback validation,
single-poller ordering, downtime and exact approval questions. It proposes only
an inspection/stop smoke test, not deployment of the normal Bot onto a partial
gateway. General lifecycle/dirty-worktree acceptance, real continuation,
sleep-inclusive timing and Intel hardware verification remain open. No M1 work
has begun.

The opt-in probe requires separate authorization for model use. It copies only
the selected provider's API login and options into a disposable profile; it does
not load unrelated providers, plugins, MCP servers, instructions or sessions.
Session permissions deny everything except reading/writing the synthetic marker.
Unexpected permission requests are rejected. Only synthetic task text is sent.
The one-shot intent is persisted before submission; an existing record is refused
and an ambiguous delivery is never resubmitted. Evidence contains IDs, a marker
hash and reported usage, not credentials or raw model output. Reported costs are
not verified billing; the output limit is not a hard spending cap.

Create a settings JSON file in a private directory:

```json
{
  "model": "openrouter/deepseek/deepseek-v4.1-flash-1017",
  "purpose": "browser",
  "approvalDirectory": "/absolute/private/shared-approval-directory",
  "configFile": "/absolute/authorized/opencode.json",
  "authFile": "/absolute/authorized/auth.json",
  "recordFile": "/absolute/private/new-model-result.json"
}
```

```sh
node scripts/m0-opencode.mjs /absolute/path/to/opencode \
  --model-test /absolute/path/to/autocal /absolute/path/to/private-settings.json
```

Keep the evidence outside the disposable runtime and review uncertain results
before authorizing another task. This probe pins the explicitly tested model;
custom adapters/endpoints and unresolved credential substitutions are rejected.
The current CLI requires `purpose: "browser"` or `"interrupt"` (the combined
browser/active-interruption case), and a shared `approval.json` recording
`model`, `additional_tasks: 3`, `reserved_for_telegram: 1`. Reuse the existing
approval directory across this continuation; never create a fresh ledger to
bypass exhaustion. Both offline slots are now consumed: **do not run another
model probe under this approval**. The historical write-only fixture remains
unit-tested but is no longer an executable CLI mode under this allowance.

## Development checks

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
node --check scripts/m0-opencode.mjs
node --check scripts/m0-model.mjs
node --check scripts/m0-browser.mjs
npm test
```

The sandbox integration tests run on macOS only; the CLI explicitly fails on
unsupported platforms. Passing checks elsewhere is not macOS acceptance.
