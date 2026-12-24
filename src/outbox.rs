use crate::artifact::Image;
use crate::calendar::{Calendar, PatchError};
use crate::config::{Config, Result};
use crate::gate::Gate;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;

pub(crate) fn initialize(gate: &Gate) -> Result<()> {
    gate.connection().execute_batch(
        "CREATE TABLE IF NOT EXISTS scheduled_runs (
          run_id TEXT PRIMARY KEY, session TEXT, before_head TEXT, evidence TEXT NOT NULL DEFAULT '{}',
          result TEXT, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS delivery_outbox (
          run_id TEXT NOT NULL, channel TEXT NOT NULL, part INTEGER NOT NULL,
          phase TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, next_ms INTEGER NOT NULL DEFAULT 0,
          payload TEXT NOT NULL, receipt TEXT, PRIMARY KEY(run_id,channel,part));
         CREATE TABLE IF NOT EXISTS operation_audit (
          id INTEGER PRIMARY KEY, run_id TEXT NOT NULL, operator TEXT NOT NULL,
          action TEXT NOT NULL, reason TEXT NOT NULL, evidence TEXT NOT NULL, at_ms INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS rerun_links (
          old_run TEXT NOT NULL, calendar_id TEXT NOT NULL, event_id TEXT NOT NULL,
          PRIMARY KEY(calendar_id,event_id));
         CREATE TABLE IF NOT EXISTS known_sessions (
          session TEXT PRIMARY KEY, repository TEXT NOT NULL, run_id TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS calendar_progress (
          run_id TEXT PRIMARY KEY, last_ms INTEGER NOT NULL, phase TEXT NOT NULL, reason TEXT NOT NULL);"
    ).map_err(|_| "outbox_schema_failed")?;
    Ok(())
}

pub(crate) fn recover(gate: &Gate) -> Result<()> {
    gate.connection().execute("UPDATE delivery_outbox SET phase='UNKNOWN',receipt='restart_after_delivery_intent' WHERE phase='SENDING'", [])
        .map_err(|_| "outbox_recovery_failed")?;
    Ok(())
}

// Operational alarms ride the same retrying outbox as run summaries. A latched clock
// fault stops calendar claims silently, so the alert has to survive delivery failures.
// The synthetic run id is not a 32-digit run identity and never matches run cleanup.
pub(crate) fn alert(gate: &Gate, text: &str) -> Result<()> {
    gate.connection()
        .execute(
            "INSERT INTO delivery_outbox(run_id,channel,part,phase,attempts,next_ms,payload)
             VALUES('clock_fault','telegram',0,'PENDING',0,0,?1)
             ON CONFLICT(run_id,channel,part) DO UPDATE SET
               phase='PENDING',attempts=0,next_ms=0,receipt=NULL,payload=excluded.payload",
            [json!({"method":"sendMessage","text":text}).to_string()],
        )
        .map_err(|_| "operational_alert_failed")?;
    Ok(())
}

pub(crate) fn parts(images: &[Image]) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut photos = Vec::new();
    for image in images {
        if image.document {
            parts.push(json!({"method":"sendDocument","images":[image]}));
        } else {
            photos.push(image);
        }
    }
    for batch in photos.chunks(10) {
        parts.push(json!({"method":if batch.len()==1 {"sendPhoto"} else {"sendMediaGroup"}, "images":batch}));
    }
    parts
}

pub(crate) fn task_name(event_json: &str) -> String {
    serde_json::from_str::<Value>(event_json)
        .ok()
        .and_then(|event| event["summary"].as_str().map(str::to_owned))
        .map(|task| {
            task.lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(200)
                .collect::<String>()
        })
        .filter(|task| !task.is_empty())
        .unwrap_or_else(|| "unavailable".into())
}

pub(crate) fn summary(result: &Value) -> String {
    let task = result["task"].as_str().unwrap_or("unavailable");
    let run = result["run_id"].as_str().unwrap_or("unavailable");
    let project = result["project"].as_str().unwrap_or("unavailable");
    let session = result["session_id"].as_str();
    let handoff = match session {
        Some(session) if result["stop_verified"] == true => format!(
            "Session: {session}\nAfter stop verification, use the opt-in AutoCal Bot: /projects {project}, then /sessions {session}. Continue the same session; do not resend the Calendar task."
        ),
        Some(session) => format!(
            "Session: {session}\nREAD ONLY: stop not verified; execution remains blocked. Inspect this session; do not resubmit."
        ),
        None => "Session: none; no session to take over.".into(),
    };
    let git = &result["git"];
    let publish = &result["publish"];
    let links: Vec<&str> = publish["checks"]
        .as_array()
        .map(|checks| {
            checks
                .iter()
                .filter(|check| check["passed"] == true)
                .filter_map(|check| check["url"].as_str())
                .collect()
        })
        .unwrap_or_default();
    let published = if links.is_empty() {
        String::new()
    } else {
        format!("\nPublished:\n{}", links.join("\n"))
    };
    let drafts = publish["drafts"].as_array().map_or(0, Vec::len);
    let unpublished = if drafts > 0 {
        format!("\nDrafts left: {drafts}")
    } else {
        String::new()
    };
    let result_summary = result["result_summary"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            const LIMIT: usize = 1200;
            let body = if utf16_len(text) > LIMIT {
                format!("{}…", truncate_utf16(text, LIMIT - 1))
            } else {
                text.to_owned()
            };
            format!("Result summary:\n{body}\n")
        })
        .unwrap_or_default();
    let preflight_line = result["preflight"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["passed"] != true))
        .map(|check| {
            let detail = check["stderr"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .or_else(|| check["stdout"].as_str())
                .unwrap_or("");
            let first = detail
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>();
            format!(
                "\nPreflight: {} exit {}: {}",
                check["program"].as_str().unwrap_or("unavailable"),
                check["exit"],
                first
            )
        })
        .unwrap_or_default();
    format!(
        "AutoCal {}\nTask: {task}\nRun: {run}\nProject: {project}\nReason: {}\n{result_summary}Checks: {}\nGit committed files: {}; worktree files: {}; untracked: {}. Attribution unconfirmed.\nUsage/cost: unknown (not zero); no hard spending cap.{published}{unpublished}{preflight_line}\n{handoff}",
        result["status"].as_str().unwrap_or("NEEDS_REVIEW"),
        result["reason"].as_str().unwrap_or("unknown"),
        result["checks"].as_array().map_or(0, Vec::len),
        git["committed"]["files"],
        git["worktree"]["files"],
        git["untracked"]
    )
}

pub(crate) fn finish(
    gate: &Gate,
    config: &Config,
    run: &str,
    result: &Value,
    now: i64,
) -> Result<()> {
    let transaction = gate
        .connection()
        .unchecked_transaction()
        .map_err(|_| "result_transaction_failed")?;
    let (calendar_id, event, snapshot, event_json): (String, String, Option<String>, String) =
        transaction
            .query_row(
                "SELECT calendar_id,event_id,snapshot,event_json FROM event_instances WHERE run_id=?1",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|_| "result_event_missing")?;
    let rerun: Option<String> = transaction
        .query_row(
            "SELECT old_run FROM rerun_links WHERE calendar_id=?1 AND event_id=?2",
            params![calendar_id, event],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| "rerun_link_query_failed")?;
    let mut result = result.clone();
    result["rerun_of"] = json!(rerun);
    result["task"] = json!(task_name(&event_json));
    let result = &result;
    let existing: Option<String> = transaction
        .query_row(
            "SELECT result FROM scheduled_runs WHERE run_id=?1",
            [run],
            |row| row.get(0),
        )
        .map_err(|_| "result_run_missing")?;
    if existing.is_some() {
        return Ok(());
    }
    transaction
        .execute(
            "UPDATE scheduled_runs SET result=?2,updated_ms=?3 WHERE run_id=?1",
            params![run, result.to_string(), now],
        )
        .map_err(|_| "result_save_failed")?;
    transaction
        .execute(
            "UPDATE event_instances SET phase=?2,reason=?3 WHERE run_id=?1",
            params![
                run,
                result["status"].as_str().ok_or("result_status_missing")?,
                result["reason"].as_str().ok_or("result_reason_missing")?
            ],
        )
        .map_err(|_| "result_phase_failed")?;
    transaction
        .execute("DELETE FROM browser_leases WHERE run_id=?1", [run])
        .map_err(|_| "browser_slot_release_failed")?;
    transaction
        .execute("DELETE FROM calendar_progress WHERE run_id=?1", [run])
        .map_err(|_| "progress_cleanup_failed")?;
    let calendar_phase = if snapshot.is_some() {
        "PENDING"
    } else {
        "NOT_CLAIMED"
    };
    // Prefer the archived completion timestamp (UTC) so delayed result recovery
    // still shrinks the timebox to when the task actually finished.
    let completed_ms = transaction
        .query_row(
            "SELECT completed_at FROM completed_runs WHERE run_id=?1",
            [run],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "completed_time_query_failed")?
        .and_then(|text| {
            chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|naive| naive.and_utc().timestamp_millis())
        })
        .unwrap_or(now);
    transaction.execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,payload) VALUES (?1,'calendar',0,?2,?3)",
        params![run,calendar_phase,json!({"calendar":calendar_id,"event":event,"result":result,"summary":summary(result),"completed_ms":completed_ms}).to_string()])
        .map_err(|_| "calendar_outbox_failed")?;
    let telegram_phase = if config
        .service
        .as_ref()
        .and_then(|s| s.telegram.as_ref())
        .is_some()
    {
        "PENDING"
    } else {
        "DISABLED"
    };
    transaction.execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,payload) VALUES (?1,'telegram',0,?2,?3)",
        params![run,telegram_phase,json!({"method":"sendMessage","text":summary(result)}).to_string()])
        .map_err(|_| "telegram_outbox_failed")?;
    let images: Vec<Image> =
        serde_json::from_value(result["artifacts"].clone()).unwrap_or_default();
    for (index, payload) in parts(&images).iter().enumerate() {
        transaction.execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,payload) VALUES (?1,'telegram',?2,?3,?4)",
            params![run,(index+1) as i64,telegram_phase,payload.to_string()]).map_err(|_| "telegram_parts_failed")?;
    }
    transaction
        .commit()
        .map_err(|_| "result_commit_failed".into())
}

pub(crate) const DESCRIPTION_LIMIT: usize = 8192;
const REPORT_START: &str = "<!-- AutoCal:begin -->";
const REPORT_END: &str = "<!-- AutoCal:end -->";

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn truncate_utf16(text: &str, limit: usize) -> String {
    let mut used = 0;
    let mut result = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > limit {
            break;
        }
        result.push(ch);
        used += width;
    }
    result
}

pub(crate) fn claim_report(task: &str, run: &str, project: &str) -> String {
    format!(
        "AutoCal CLAIMED\nTask: {task}\nRun: {run}\nProject: {project}\nStatus: claimed; waiting to start."
    )
}

pub(crate) fn progress_report(
    phase: &str,
    task: &str,
    run: &str,
    project: &str,
    elapsed_ms: i64,
    updated_ms: i64,
) -> String {
    let status = match phase {
        "CLAIMED" => "claimed; waiting for an execution slot",
        "PREPARING" => "preparing workspace, session and attachments",
        "DISPATCHING" => "dispatching task to the executor",
        "EXECUTING" => "task is executing",
        "VERIFYING" => "executing task finished; verifying results",
        "STOPPING" => "stopping task and verifying cleanup",
        _ => "in progress",
    };
    let seconds = elapsed_ms.max(0) / 1000;
    let (minutes, seconds) = (seconds / 60, seconds % 60);
    let updated = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(updated_ms)
        .map(|date| {
            date.with_timezone(&chrono_tz::Asia::Tokyo)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        })
        .unwrap_or_else(|| updated_ms.to_string());
    format!(
        "AutoCal {phase}\nTask: {task}\nRun: {run}\nProject: {project}\nStatus: {status}\nElapsed: {minutes}m {seconds}s\nUpdated: {updated}"
    )
}

pub(crate) fn merge_description(description: &str, report: &str) -> Result<String> {
    let (before, after) = if let Some((before, rest)) = description.split_once(REPORT_START) {
        let (_, after) = rest
            .split_once(REPORT_END)
            .ok_or("malformed_result_section")?;
        if rest.contains(REPORT_START) || after.contains(REPORT_END) || after.contains(REPORT_START)
        {
            return Err("ambiguous_result_section".into());
        }
        (before.to_owned(), after.to_owned())
    } else if description.contains(REPORT_END) {
        return Err("malformed_result_section".into());
    } else {
        (format!("{description}\n\n"), String::new())
    };
    let user_len = utf16_len(&before) + utf16_len(&after);
    let envelope = utf16_len(REPORT_START) + utf16_len(REPORT_END) + 2; // newline after begin and before end
    if user_len + envelope > DESCRIPTION_LIMIT {
        return Err("description_limit_no_room_for_status".into());
    }
    let budget = DESCRIPTION_LIMIT - user_len - envelope;
    let report = if utf16_len(report) > budget {
        truncate_utf16(report, budget)
    } else {
        report.to_owned()
    };
    Ok(format!(
        "{before}{REPORT_START}\n{report}\n{REPORT_END}{after}"
    ))
}

struct ProgressRow {
    run: String,
    calendar: String,
    event: String,
    event_json: String,
    snapshot: String,
    phase: String,
    reason: String,
    created_ms: Option<i64>,
}

/// Periodically publish a short, bounded live status into each active event's
/// fixed AutoCal report block. Progress never changes `autocal.state`: that
/// property remains CLAIMED until the terminal result delivery. Updates are
/// throttled per run and skipped on phase/reason changes only when the interval
/// elapsed or the state changed.
pub(crate) async fn progress(
    gate: &Gate,
    config: &Config,
    calendar: &impl Calendar,
    now: i64,
    interval_ms: i64,
) -> Result<()> {
    let rows = gate
        .connection()
        .prepare(
            "SELECT e.run_id,e.calendar_id,e.event_id,e.event_json,e.snapshot,e.phase,e.reason,s.created_ms
             FROM event_instances e LEFT JOIN scheduled_runs s ON s.run_id=e.run_id
             WHERE e.run_id IS NOT NULL AND e.snapshot IS NOT NULL AND s.result IS NULL
               AND e.phase IN ('CLAIMED','PREPARING','DISPATCHING','EXECUTING','VERIFYING','STOPPING')
             ORDER BY e.rowid LIMIT 32",
        )
        .map_err(|_| "progress_query_failed")?
        .query_map([], |row| {
            Ok(ProgressRow {
                run: row.get(0)?,
                calendar: row.get(1)?,
                event: row.get(2)?,
                event_json: row.get(3)?,
                snapshot: row.get(4)?,
                phase: row.get(5)?,
                reason: row.get(6)?,
                created_ms: row.get(7)?,
            })
        })
        .map_err(|_| "progress_query_failed")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "progress_query_failed")?;
    for row in rows {
        let previous: Option<(i64, String, String)> = gate
            .connection()
            .query_row(
                "SELECT last_ms,phase,reason FROM calendar_progress WHERE run_id=?1",
                [&row.run],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| "progress_state_failed")?;
        let same = previous
            .as_ref()
            .is_some_and(|(_, phase, reason)| phase == &row.phase && reason == &row.reason);
        if let Some((last, _, _)) = &previous
            && now.saturating_sub(*last) < interval_ms
            && same
        {
            continue;
        }
        let snapshot: Value = match serde_json::from_str(&row.snapshot) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let project = snapshot["instruction"]["project"]
            .as_str()
            .unwrap_or("unavailable");
        let task = task_name(&row.event_json);
        let elapsed = now.saturating_sub(
            snapshot["instruction"]["start_ms"]
                .as_i64()
                .or(row.created_ms)
                .unwrap_or(now),
        );
        let report = progress_report(&row.phase, &task, &row.run, project, elapsed, now);
        let Ok(event) = calendar.get(&row.calendar, &row.event).await else {
            continue;
        };
        let props = &event.extended_properties.private;
        if props.get("autocal.run_id") != Some(&row.run)
            || props.get("autocal.claimant") != Some(&config.claimant)
            || props.get("autocal.state").map(String::as_str) != Some("CLAIMED")
            || props.get("autocal.result_run").is_some()
        {
            continue;
        }
        let Ok(description) = merge_description(&event.description, &report) else {
            continue;
        };
        let mut properties = props.clone();
        properties.insert("autocal.progress".into(), row.phase.clone());
        properties.insert("autocal.progress_ms".into(), now.to_string());
        let _ = calendar
            .result(&row.calendar, &event, &description, properties, None)
            .await;
        gate.connection()
            .execute(
                "INSERT INTO calendar_progress(run_id,last_ms,phase,reason) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(run_id) DO UPDATE SET last_ms=excluded.last_ms,phase=excluded.phase,reason=excluded.reason",
                params![row.run, now, row.phase, row.reason],
            )
            .map_err(|_| "progress_state_failed")?;
    }
    Ok(())
}

struct Delivery {
    run: String,
    channel: String,
    part: i64,
    phase: String,
    attempts: i64,
    payload: Value,
}

fn update(gate: &Gate, item: &Delivery, phase: &str, next: i64, receipt: &str) -> Result<()> {
    gate.connection().execute(
        "UPDATE delivery_outbox SET phase=?4,next_ms=?5,receipt=?6 WHERE run_id=?1 AND channel=?2 AND part=?3",
        params![item.run,item.channel,item.part,phase,next,receipt]).map_err(|_| "delivery_state_failed")?;
    Ok(())
}

fn retry(gate: &Gate, item: &Delivery, now: i64, delay: Option<i64>, reason: &str) -> Result<()> {
    gate.connection().execute("UPDATE delivery_outbox SET attempts=max(attempts,?4) WHERE run_id=?1 AND channel=?2 AND part=?3",
        params![item.run,item.channel,item.part,item.attempts]).map_err(|_|"delivery_attempts_failed")?;
    let phase = if item.attempts >= 8 {
        "FAILED"
    } else {
        "PENDING"
    };
    let seconds = delay
        .unwrap_or((5_i64 << item.attempts.min(8)).min(900))
        .max(1);
    update(
        gate,
        item,
        phase,
        now.saturating_add(seconds.saturating_mul(1000)),
        reason,
    )
}

pub(crate) async fn drain(
    gate: &Gate,
    config: &Config,
    calendar: &impl Calendar,
    now: i64,
    synthetic: Option<&Path>,
) -> Result<()> {
    let items = gate
        .connection()
        .prepare(
            "SELECT run_id,channel,part,phase,attempts,payload FROM delivery_outbox
         WHERE (phase='PENDING' OR (channel='calendar' AND phase='UNKNOWN')) AND next_ms<=?1
         ORDER BY rowid LIMIT 20",
        )
        .map_err(|_| "outbox_query_failed")?
        .query_map([now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(|_| "outbox_query_failed")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "outbox_query_failed")?;
    for (run, channel, part, phase, attempts, payload) in items {
        let item = Delivery {
            run,
            channel,
            part,
            phase,
            attempts: attempts + 1,
            payload: serde_json::from_str(&payload).map_err(|_| "outbox_payload_invalid")?,
        };
        if item.channel == "calendar" {
            calendar_delivery(gate, config, calendar, &item, now).await?;
        } else {
            let prepared = prepare_telegram(config, &item);
            let (method, form) = match prepared {
                Ok(value) => value,
                Err(_) => {
                    update(gate, &item, "FAILED", 0, "invalid_or_changed_artifact")?;
                    continue;
                }
            };
            gate.connection().execute("UPDATE delivery_outbox SET phase='SENDING',attempts=attempts+1 WHERE run_id=?1 AND channel=?2 AND part=?3",
                params![item.run,item.channel,item.part]).map_err(|_| "delivery_intent_failed")?;
            if let Some(directory) = synthetic {
                crate::auth::durable_json(
                    &directory.join(format!("{}-{}.json", item.run, item.part)),
                    &json!({"run_id":item.run,"part":item.part,"method":method,"payload":item.payload}),
                )?;
                update(
                    gate,
                    &item,
                    "DELIVERED",
                    0,
                    "synthetic_transport_acknowledged",
                )?;
                continue;
            }
            let telegram = config
                .service
                .as_ref()
                .and_then(|s| s.telegram.as_ref())
                .ok_or("telegram_not_configured")?;
            let token = match crate::config::private_file(&telegram.token_file).and_then(|bytes| {
                String::from_utf8(bytes).map_err(|_| "telegram_token_invalid".into())
            }) {
                Ok(token) => token,
                Err(_) => {
                    update(gate, &item, "FAILED", 0, "telegram_credential_unavailable")?;
                    continue;
                }
            };
            let token = token.trim();
            if token.len() > 256
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
                || !token.contains(':')
            {
                update(gate, &item, "FAILED", 0, "telegram_token_invalid")?;
                continue;
            }
            let response = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(|_| "telegram_client_failed")?
                .post(format!("https://api.telegram.org/bot{token}/{method}"))
                .multipart(form)
                .send()
                .await;
            match response {
                Err(_) => update(
                    gate,
                    &item,
                    "UNKNOWN",
                    0,
                    "delivery_response_unknown_no_automatic_resend",
                )?,
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    let mut bytes = Vec::new();
                    let mut valid = true;
                    loop {
                        match response.chunk().await {
                            Ok(Some(chunk)) if bytes.len() + chunk.len() <= 65_536 => {
                                bytes.extend_from_slice(&chunk)
                            }
                            Ok(None) => break,
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    let body: Value = if valid {
                        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    };
                    if status == 200
                        && body["ok"] == true
                        && (body["result"]["message_id"].is_i64()
                            || body["result"].as_array().is_some_and(|messages| {
                                !messages.is_empty()
                                    && messages.len()
                                        == item.payload["images"].as_array().map_or(0, Vec::len)
                                    && messages.iter().all(|m| m["message_id"].is_i64())
                            }))
                    {
                        // Only identifiers, never Telegram's echoed text or credential-bearing errors.
                        let receipt = json!({"message_id":body["result"]["message_id"],
                            "message_ids":body["result"].as_array().map(|a|a.iter().map(|v|v["message_id"].clone()).collect::<Vec<_>>())});
                        update(gate, &item, "DELIVERED", 0, &receipt.to_string())?;
                    } else if status == 429 && body["ok"] == false {
                        retry(
                            gate,
                            &item,
                            now,
                            body["parameters"]["retry_after"].as_i64(),
                            "telegram_rate_limited",
                        )?;
                    } else if matches!(status, 400 | 401 | 403 | 404) && body["ok"] == false {
                        update(gate, &item, "FAILED", 0, "telegram_request_rejected")?;
                    } else {
                        update(
                            gate,
                            &item,
                            "UNKNOWN",
                            0,
                            "delivery_response_unknown_no_automatic_resend",
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn prepare_telegram(
    config: &Config,
    item: &Delivery,
) -> Result<(String, reqwest::multipart::Form)> {
    let recipient = &config
        .service
        .as_ref()
        .and_then(|s| s.telegram.as_ref())
        .ok_or("telegram_disabled")?
        .recipient;
    let method = item.payload["method"]
        .as_str()
        .ok_or("invalid_delivery_method")?;
    let mut form = reqwest::multipart::Form::new().text("chat_id", recipient.clone());
    if method == "sendMessage" {
        let text = item.payload["text"].as_str().ok_or("missing_summary")?;
        if text.encode_utf16().count() > 4096 {
            return Err("summary_too_long".into());
        }
        form = form.text("text", text.to_owned());
    } else {
        let images: Vec<Image> = serde_json::from_value(item.payload["images"].clone())
            .map_err(|_| "invalid_image_part")?;
        if !matches!(method, "sendPhoto" | "sendDocument" | "sendMediaGroup")
            || images.is_empty()
            || (method == "sendMediaGroup" && !(2..=10).contains(&images.len()))
            || (method != "sendMediaGroup" && images.len() != 1)
        {
            return Err("invalid_image_part".into());
        }
        let directory = config.state_directory.join("artifacts").join(&item.run);
        let mut media = Vec::new();
        for (index, image) in images.iter().enumerate() {
            if (method == "sendDocument") != image.document {
                return Err("image_delivery_route_mismatch".into());
            }
            let bytes = crate::artifact::upload_bytes(&directory, image)?;
            let field = if method == "sendMediaGroup" {
                format!("image{index}")
            } else if method == "sendPhoto" {
                "photo".into()
            } else {
                "document".into()
            };
            let part = reqwest::multipart::Part::bytes(bytes)
                .file_name(image.file.clone())
                .mime_str("image/png")
                .map_err(|_| "image_mime_invalid")?;
            form = form.part(field.clone(), part);
            media.push(json!({"type":"photo","media":format!("attach://{field}")}));
        }
        if method == "sendMediaGroup" {
            form = form.text(
                "media",
                serde_json::to_string(&media).map_err(|_| "media_invalid")?,
            );
        }
    }
    Ok((method.into(), form))
}

/// Compute the shortened `end` object for a one-off timed event whose task has
/// completed at `completed_ms`: round completion up to the next whole minute,
/// never before the event start, and only if that is earlier than the current
/// end. Returns None for recurring/all-day events or when no trim is possible.
pub(crate) fn trim_end(event: &crate::calendar::Event, completed_ms: i64) -> Option<Value> {
    if event.extra.contains_key("recurrence") || event.extra.contains_key("recurringEventId") {
        return None;
    }
    let start_ms = event.start.milliseconds().ok()?;
    let end_time: crate::calendar::EventTime =
        serde_json::from_value(event.extra.get("end")?.clone()).ok()?;
    if end_time.date.is_some() {
        return None;
    }
    let end_ms = end_time.milliseconds().ok()?;
    let rounded = completed_ms.div_euclid(60_000).saturating_mul(60_000)
        + if completed_ms.rem_euclid(60_000) > 0 {
            60_000
        } else {
            0
        };
    let new_ms = rounded.max(start_ms);
    if new_ms >= end_ms {
        return None;
    }
    let original = end_time.date_time.as_ref()?;
    let new_date_time = if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(original) {
        let offset = *parsed.offset();
        chrono::DateTime::from_timestamp_millis(new_ms)?
            .with_timezone(&offset)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
    } else {
        let zone: chrono_tz::Tz = end_time.time_zone.as_ref()?.parse().ok()?;
        chrono::DateTime::from_timestamp_millis(new_ms)?
            .with_timezone(&zone)
            .naive_local()
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string()
    };
    let mut end = json!({"dateTime": new_date_time});
    if let Some(zone) = &end_time.time_zone {
        end["timeZone"] = json!(zone);
    }
    Some(end)
}

async fn calendar_delivery(
    gate: &Gate,
    config: &Config,
    calendar: &impl Calendar,
    item: &Delivery,
    now: i64,
) -> Result<()> {
    let id = item.payload["event"]
        .as_str()
        .ok_or("calendar_outbox_event_missing")?;
    let calendar_id: String = match item.payload["calendar"].as_str() {
        Some(value) if !value.is_empty() => value.to_owned(),
        _ => gate
            .connection()
            .query_row(
                "SELECT calendar_id FROM event_instances WHERE run_id=?1",
                [&item.run],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| "calendar_outbox_event_calendar_failed")?
            .unwrap_or_else(|| config.calendar_id.clone()),
    };
    let event = match calendar.get(&calendar_id, id).await {
        Ok(event) => event,
        Err(_) => {
            if item.phase == "UNKNOWN" {
                gate.connection().execute("UPDATE delivery_outbox SET attempts=?3 WHERE run_id=?1 AND channel='calendar' AND part=?2",
                    params![item.run,item.part,item.attempts]).map_err(|_|"readback_attempts_failed")?;
                update(
                    gate,
                    item,
                    if item.attempts >= 8 {
                        "FAILED"
                    } else {
                        "UNKNOWN"
                    },
                    now + 60_000,
                    "calendar_readback_unavailable",
                )?;
            } else {
                retry(gate, item, now, None, "calendar_get_failed")?;
            }
            return Ok(());
        }
    };
    let props = &event.extended_properties.private;
    if props.get("autocal.run_id") != Some(&item.run)
        || props.get("autocal.claimant") != Some(&config.claimant)
    {
        return update(
            gate,
            item,
            "FAILED",
            0,
            "calendar_claim_changed_no_overwrite",
        );
    }
    let status = item.payload["result"]["status"]
        .as_str()
        .ok_or("calendar_status_missing")?;
    if props.get("autocal.result_run") == Some(&item.run)
        && props.get("autocal.state").map(String::as_str) == Some(status)
    {
        return update(
            gate,
            item,
            "DELIVERED",
            0,
            "calendar_result_readback_confirmed",
        );
    }
    if item.phase == "UNKNOWN" {
        return update(
            gate,
            item,
            "FAILED",
            0,
            "calendar_write_unknown_readback_not_confirmed",
        );
    }
    // Standard AutoCal behavior: once a one-off task reaches a terminal state,
    // release the unused part of its timebox by moving `end` to the rounded-up
    // completion time. Recurring instances and all-day events are untouched;
    // the event's own start/summary/description are preserved.
    let completed_ms = item.payload["completed_ms"].as_i64().unwrap_or(now);
    let end = trim_end(&event, completed_ms);
    let description = match merge_description(
        &event.description,
        item.payload["summary"].as_str().ok_or("summary_missing")?,
    ) {
        Ok(description) => description,
        Err(_) => {
            return update(
                gate,
                item,
                "FAILED",
                0,
                "calendar_user_section_malformed_no_overwrite",
            );
        }
    };
    let mut properties = props.clone();
    properties.insert("autocal.result_run".into(), item.run.clone());
    properties.insert("autocal.state".into(), status.into());
    properties.remove("autocal.progress");
    properties.remove("autocal.progress_ms");
    gate.connection().execute("UPDATE delivery_outbox SET phase='SENDING',attempts=attempts+1 WHERE run_id=?1 AND channel='calendar' AND part=?2",
        params![item.run,item.part]).map_err(|_|"calendar_delivery_intent_failed")?;
    match calendar
        .result(&calendar_id, &event, &description, properties, end)
        .await
    {
        Ok(()) | Err(PatchError::Unknown) => update(
            gate,
            item,
            "UNKNOWN",
            now + 1000,
            "calendar_result_requires_readback",
        ),
        Err(PatchError::Conflict) => retry(
            gate,
            item,
            now,
            Some(1),
            "calendar_etag_conflict_preserve_user_edits",
        ),
        Err(PatchError::Rejected(401 | 429)) => {
            retry(gate, item, now, None, "calendar_temporarily_rejected")
        }
        Err(PatchError::Rejected(_)) => update(gate, item, "FAILED", 0, "calendar_result_rejected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct FaultCalendar {
        event: RefCell<crate::calendar::Event>,
        writes: Cell<u32>,
        conflict: Cell<bool>,
    }
    impl Calendar for FaultCalendar {
        async fn access(&self, _calendar: &str) -> Result<Vec<crate::calendar::AccessRule>> {
            Err("unused".into())
        }
        async fn list(
            &self,
            _calendar: &str,
            _: i64,
            _: i64,
            _: Option<&str>,
        ) -> Result<crate::calendar::Page> {
            Err("unused".into())
        }
        async fn get(&self, _calendar: &str, _: &str) -> Result<crate::calendar::Event> {
            Ok(self.event.borrow().clone())
        }
        async fn claim(
            &self,
            _calendar: &str,
            _: &crate::calendar::Event,
            _: std::collections::BTreeMap<String, String>,
            _: &str,
        ) -> std::result::Result<(), PatchError> {
            Err(PatchError::Rejected(501))
        }
        async fn result(
            &self,
            _calendar: &str,
            event: &crate::calendar::Event,
            description: &str,
            properties: std::collections::BTreeMap<String, String>,
            end: Option<Value>,
        ) -> std::result::Result<(), PatchError> {
            self.writes.set(self.writes.get() + 1);
            if self.conflict.replace(false) {
                let mut current = self.event.borrow_mut();
                current.description.push_str("\nconcurrent user edit");
                current.etag.push('x');
                return Err(PatchError::Conflict);
            }
            assert_eq!(self.event.borrow().etag, event.etag);
            let mut current = self.event.borrow_mut();
            current.description = description.into();
            current.extended_properties.private = properties;
            if let Some(end) = end {
                current.extra.insert("end".into(), end);
            }
            Err(PatchError::Unknown)
        }
    }

    #[test]
    fn operational_alert_reuses_one_queued_message() {
        let root = tempfile::tempdir().unwrap();
        let gate = crate::gate::Gate::open(&root.path().join("state")).unwrap();
        initialize(&gate).unwrap();
        alert(&gate, "clock fault latched").unwrap();
        let rows = |gate: &crate::gate::Gate| -> Vec<(String, String)> {
            gate.connection()
                .prepare("SELECT phase,payload FROM delivery_outbox ORDER BY channel,part")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let queued = rows(&gate);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, "PENDING");
        assert!(queued[0].1.contains("clock fault latched"));
        gate.connection()
            .execute("UPDATE delivery_outbox SET phase='DELIVERED'", [])
            .unwrap();
        alert(&gate, "clock fault latched again").unwrap();
        let requeued = rows(&gate);
        assert_eq!(
            requeued.len(),
            1,
            "alerts must not stack on every service start"
        );
        assert_eq!(requeued[0].0, "PENDING");
        assert!(requeued[0].1.contains("again"));
    }

    #[tokio::test]
    async fn calendar_conflict_and_lost_response_do_not_repeat_execution_or_confirmed_telegram_parts()
     {
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            execution_mode: "trusted-account".into(),
            calendar_id: "fixture@example.com".into(),
            additional_calendar_ids: vec![],
            claimant: "fixture".into(),
            state_directory: root.path().join("state"),
            allowed_writers: vec![],
            projects: std::collections::BTreeMap::new(),
            browser_slots: vec![],
            direct: None,
            oauth: None,
            acceptance_window: None,
            handoff_regression: None,
            backup: None,
            service: Some(crate::config::Service {
                manual_only: false,
                listen: "127.0.0.1:12345".parse().unwrap(),
                token: "unused".into(),
                telegram: Some(crate::config::Telegram {
                    token_file: root.path().join("MUST_NOT_READ"),
                    recipient: "42".into(),
                }),
                scan_seconds: 60,
                progress_seconds: 60,
                retention_days: 30,
            }),
        };
        let ledger = crate::discovery::Ledger::open(&config).unwrap();
        initialize(&ledger.gate).unwrap();
        let gate = &ledger.gate;
        gate.connection().execute("INSERT INTO event_instances(calendar_id,event_id,event_json,phase,reason,run_id,snapshot) VALUES(?1,'event','{\"summary\":\"Fixture task\"}','STOPPING','verified','run','{}')",[&config.calendar_id]).unwrap();
        gate.connection()
            .execute(
                "INSERT INTO scheduled_runs(run_id,created_ms,updated_ms) VALUES('run',0,0)",
                [],
            )
            .unwrap();
        let event:crate::calendar::Event=serde_json::from_value(json!({"id":"event","etag":"v1","description":"original instructions",
            "extendedProperties":{"private":{"autocal.run_id":"run","autocal.claimant":"fixture"}}})).unwrap();
        let calendar = FaultCalendar {
            event: RefCell::new(event),
            writes: Cell::new(0),
            conflict: Cell::new(true),
        };
        finish(
            gate,
            &config,
            "run",
            &json!({"run_id":"run","status":"UNVERIFIED","reason":"coverage_missing",
            "project":"demo","session_id":null,"stop_verified":true,"checks":[],"artifacts":[]}),
            0,
        )
        .unwrap();
        let text: String = gate
            .connection()
            .query_row(
                "SELECT payload FROM delivery_outbox WHERE channel='telegram' AND part=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let payload: Value = serde_json::from_str(&text).unwrap();
        assert!(
            payload["text"]
                .as_str()
                .unwrap()
                .starts_with("AutoCal UNVERIFIED\nTask: Fixture task\nRun: run\n"),
            "report must name the Calendar task: {text}"
        );
        let deliveries = root.path().join("telegram");
        crate::supervisor::private_directory(&deliveries).unwrap();
        drain(gate, &config, &calendar, 0, Some(&deliveries))
            .await
            .unwrap();
        assert_eq!(calendar.writes.get(), 1);
        assert!(deliveries.join("run-0.json").exists());
        drain(gate, &config, &calendar, 1000, Some(&deliveries))
            .await
            .unwrap();
        assert_eq!(calendar.writes.get(), 2);
        drain(gate, &config, &calendar, 2000, Some(&deliveries))
            .await
            .unwrap();
        assert_eq!(
            calendar.writes.get(),
            2,
            "unknown PATCH must only GET-reconcile"
        );
        assert!(
            calendar
                .event
                .borrow()
                .description
                .starts_with("original instructions\nconcurrent user edit")
        );
        let states: Vec<(String, i64)> = gate
            .connection()
            .prepare("SELECT phase,attempts FROM delivery_outbox ORDER BY channel")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            states,
            vec![("DELIVERED".into(), 2), ("DELIVERED".into(), 1)]
        );
        gate.connection()
            .execute(
                "UPDATE delivery_outbox SET phase='SENDING' WHERE channel='telegram'",
                [],
            )
            .unwrap();
        recover(gate).unwrap();
        std::fs::remove_file(deliveries.join("run-0.json")).unwrap();
        drain(
            gate,
            &config,
            &crate::scheduler::Source::Unavailable,
            3000,
            Some(&deliveries),
        )
        .await
        .unwrap();
        assert!(
            !deliveries.join("run-0.json").exists(),
            "unknown Telegram delivery must not automatically repeat"
        );
    }

    #[test]
    fn rate_limit_backoff_is_bounded_and_does_not_change_execution_state() {
        let root = tempfile::tempdir().unwrap();
        let gate = Gate::open(&root.path().join("state")).unwrap();
        initialize(&gate).unwrap();
        gate.connection().execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,payload) VALUES('r','telegram',0,'PENDING','{}')",[]).unwrap();
        for attempts in 1..=8 {
            let item = Delivery {
                run: "r".into(),
                channel: "telegram".into(),
                part: 0,
                phase: "PENDING".into(),
                attempts,
                payload: json!({}),
            };
            retry(&gate, &item, 1000, Some(123), "rate_limited").unwrap();
            let (phase, next): (String, i64) = gate
                .connection()
                .query_row("SELECT phase,next_ms FROM delivery_outbox", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(next, 124_000);
            assert_eq!(phase, if attempts == 8 { "FAILED" } else { "PENDING" });
        }
    }
    #[test]
    fn telegram_group_boundaries_and_document_fallback() {
        let image = Image {
            file: "x.png".into(),
            sha256: "digest".into(),
            size: 1,
            width: 1,
            height: 1,
            document: false,
        };
        for (count, methods) in [
            (0, vec![]),
            (1, vec!["sendPhoto"]),
            (2, vec!["sendMediaGroup"]),
            (10, vec!["sendMediaGroup"]),
            (11, vec!["sendMediaGroup", "sendPhoto"]),
            (21, vec!["sendMediaGroup", "sendMediaGroup", "sendPhoto"]),
        ] {
            assert_eq!(
                parts(&vec![image.clone(); count])
                    .iter()
                    .map(|p| p["method"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                methods
            );
        }
        let mut document = image;
        document.document = true;
        assert_eq!(parts(&[document])[0]["method"], "sendDocument");
    }
    #[test]
    fn result_summary_is_included_and_bounded() {
        let result = json!({
            "run_id": "run-1",
            "status": "UNVERIFIED",
            "reason": "free_text_requirements_not_fully_covered",
            "project": "demo",
            "session_id": "ses_1",
            "stop_verified": true,
            "checks": [{"exit": 0}],
            "git": {"committed": {"files": 0}, "worktree": {"files": 0}, "untracked": 0},
            "result_summary": "结算链路 OK\nPASS 1"
        });
        let text = summary(&result);
        assert!(text.contains("Reason: free_text_requirements_not_fully_covered\nResult summary:\n结算链路 OK\nPASS 1\nChecks: 1\n"));
        let mut long = result;
        long["result_summary"] = json!("x".repeat(3000));
        let text = summary(&long);
        assert!(text.contains("Result summary:\nx"));
        assert!(text.contains('…'));
        assert!(text.encode_utf16().count() < 4096);

        let mut empty = long.clone();
        empty["result_summary"] = json!("  ");
        assert!(!summary(&empty).contains("Result summary"));
    }

    #[test]
    fn progress_report_updated_time_uses_japan_standard_time() {
        let report = progress_report(
            "EXECUTING",
            "A task",
            "run-1",
            "demo",
            65_000,
            1_797_332_253_000,
        );
        assert!(
            report.ends_with("\nUpdated: 2026-12-15T19:57:33+09:00"),
            "unexpected report: {report}"
        );
    }

    #[test]
    fn merges_progress_then_final_within_google_calendar_limit() {
        let user = format!("Keep this instruction.\n{}", "x".repeat(7000));
        let claimed = merge_description(&user, &claim_report("A task", "run-1", "demo")).unwrap();
        assert!(claimed.starts_with(&user));
        assert!(claimed.contains("AutoCal CLAIMED"));
        assert!(claimed.encode_utf16().count() <= DESCRIPTION_LIMIT);
        let live = merge_description(
            &claimed,
            &progress_report(
                "EXECUTING",
                "A task",
                "run-1",
                "demo",
                65_000,
                1_800_000_000_000,
            ),
        )
        .unwrap();
        assert!(live.starts_with(&user));
        assert!(live.contains("AutoCal EXECUTING"));
        assert!(!live.contains("AutoCal CLAIMED"));
        assert!(live.encode_utf16().count() <= DESCRIPTION_LIMIT);
        let long_summary = format!(
            "AutoCal SUCCEEDED\nTask: A task\nRun: run-1\nProject: demo\nReason: verified\n{}",
            "z".repeat(4000)
        );
        let finished = merge_description(&live, &long_summary).unwrap();
        assert!(finished.starts_with(&user));
        assert!(finished.contains("AutoCal SUCCEEDED"));
        assert!(finished.encode_utf16().count() <= DESCRIPTION_LIMIT);
        assert!(finished.contains("<!-- AutoCal:end -->"));
        assert!(merge_description(&"y".repeat(DESCRIPTION_LIMIT), "x").is_err());
    }

    #[test]
    fn calendar_report_merge_preserves_both_user_sections_after_progress() {
        let description = "user edit\n<!-- AutoCal:begin -->old<!-- AutoCal:end -->\nnew user edit";
        assert_eq!(
            merge_description(description, "new").unwrap(),
            "user edit\n<!-- AutoCal:begin -->\nnew\n<!-- AutoCal:end -->\nnew user edit"
        );
        assert!(merge_description("<!-- AutoCal:begin -->missing end", "new").is_err());
    }

    #[test]
    fn trim_end_shrinks_one_off_events_and_skips_recurring_or_past_end() {
        let event =
            |value: Value| -> crate::calendar::Event { serde_json::from_value(value).unwrap() };
        let one_off = event(json!({
            "id": "e1", "etag": "v1", "summary": "task",
            "start": {"dateTime": "2026-12-24T13:00:00+09:00", "timeZone": "Asia/Tokyo"},
            "end": {"dateTime": "2026-12-24T17:00:00+09:00", "timeZone": "Asia/Tokyo"}
        }));
        let completed = 1_798_088_458_000_i64; // 2026-12-24 05:00:58 UTC = 14:00:58 JST
        assert_eq!(
            trim_end(&one_off, completed).unwrap(),
            json!({"dateTime": "2026-12-24T14:01:00+09:00", "timeZone": "Asia/Tokyo"})
        );
        // Completing at the planned end or later leaves the event unchanged.
        assert!(trim_end(&one_off, 1_798_099_200_000).is_none());
        // Never move end before the event start.
        let early = completed - 3 * 3_600_000;
        assert_eq!(
            trim_end(&one_off, early).unwrap()["dateTime"],
            json!("2026-12-24T13:00:00+09:00")
        );
        let recurring = event(json!({
            "id": "e2", "etag": "v1", "summary": "recurring",
            "start": {"dateTime": "2026-12-24T13:00:00+09:00"},
            "end": {"dateTime": "2026-12-24T17:00:00+09:00"},
            "recurringEventId": "series"
        }));
        assert!(trim_end(&recurring, completed).is_none());
        let recurring_with_rule = event(json!({
            "id": "e3", "etag": "v1", "summary": "recurring",
            "start": {"dateTime": "2026-12-24T13:00:00+09:00"},
            "end": {"dateTime": "2026-12-24T17:00:00+09:00"},
            "recurrence": ["RRULE:FREQ=DAILY"]
        }));
        assert!(trim_end(&recurring_with_rule, completed).is_none());
        let all_day = event(json!({
            "id": "e4", "etag": "v1", "summary": "all day",
            "start": {"date": "2026-12-24"},
            "end": {"date": "2026-12-25"}
        }));
        assert!(trim_end(&all_day, completed).is_none());
        let zoned = event(json!({
            "id": "e5", "etag": "v1", "summary": "zoned",
            "start": {"dateTime": "2026-12-24T09:00:00", "timeZone": "America/New_York"},
            "end": {"dateTime": "2026-12-24T12:00:00", "timeZone": "America/New_York"}
        }));
        let end = trim_end(&zoned, 1_798_124_458_000).unwrap();
        assert_eq!(end["dateTime"], json!("2026-12-24T10:01:00"));
        assert_eq!(end["timeZone"], json!("America/New_York"));
    }

    #[tokio::test]
    async fn calendar_result_delivery_shrinks_finished_event_timebox() {
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            execution_mode: "trusted-account".into(),
            calendar_id: "fixture@example.com".into(),
            additional_calendar_ids: vec![],
            claimant: "fixture".into(),
            state_directory: root.path().join("state"),
            allowed_writers: vec![],
            projects: std::collections::BTreeMap::new(),
            browser_slots: vec![],
            direct: None,
            oauth: None,
            acceptance_window: None,
            handoff_regression: None,
            backup: None,
            service: None,
        };
        let ledger = crate::discovery::Ledger::open(&config).unwrap();
        initialize(&ledger.gate).unwrap();
        let gate = &ledger.gate;
        gate.connection()
            .execute(
                "INSERT INTO event_instances(calendar_id,event_id,event_json,phase,reason,run_id,snapshot) \
                 VALUES(?1,'event','{\"summary\":\"Fixture task\"}','STOPPING','verified','run','{}')",
                [&config.calendar_id],
            )
            .unwrap();
        gate.connection()
            .execute(
                "INSERT INTO scheduled_runs(run_id,created_ms,updated_ms) VALUES('run',0,0)",
                [],
            )
            .unwrap();
        let event: crate::calendar::Event = serde_json::from_value(json!({
            "id": "event", "etag": "v1", "description": "original instructions",
            "start": {"dateTime": "2026-12-24T13:00:00+09:00", "timeZone": "Asia/Tokyo"},
            "end": {"dateTime": "2026-12-24T17:00:00+09:00", "timeZone": "Asia/Tokyo"},
            "extendedProperties": {"private": {"autocal.run_id": "run", "autocal.claimant": "fixture"}}
        }))
        .unwrap();
        let calendar = FaultCalendar {
            event: RefCell::new(event),
            writes: Cell::new(0),
            conflict: Cell::new(false),
        };
        let completed_ms = 1_798_088_458_000_i64;
        finish(
            gate,
            &config,
            "run",
            &json!({"run_id":"run","status":"UNVERIFIED","reason":"coverage_missing",
                "project":"demo","session_id":null,"stop_verified":true,"checks":[],"artifacts":[]}),
            completed_ms,
        )
        .unwrap();
        let deliveries = root.path().join("telegram");
        crate::supervisor::private_directory(&deliveries).unwrap();
        drain(gate, &config, &calendar, completed_ms, Some(&deliveries))
            .await
            .unwrap();
        let current = calendar.event.borrow();
        assert_eq!(
            current.extra.get("end").unwrap()["dateTime"],
            json!("2026-12-24T14:01:00+09:00")
        );
        assert_eq!(
            current.extra.get("end").unwrap()["timeZone"],
            json!("Asia/Tokyo")
        );
        assert!(current.description.contains("AutoCal UNVERIFIED"));
    }
}
