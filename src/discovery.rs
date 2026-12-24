use crate::calendar::{AccessRule, Attachment, Calendar, Event, PatchError};
use crate::config::{Config, Project};
use crate::gate::Gate;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

type Result<T> = std::result::Result<T, String>;
const LATE_MS: i64 = 30 * 60 * 1000;
const SEGMENT_MS: i64 = 24 * 60 * 60 * 1000;
const REPORT_START: &str = "<!-- AutoCal:begin -->";
const REPORT_END: &str = "<!-- AutoCal:end -->";

pub(crate) struct Ledger {
    pub(crate) gate: Gate,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct Instruction {
    pub start_ms: i64,
    pub project: String,
    pub summary: String,
    pub text: String,
    /// Explicit `[local]` prefix: run on the live workspace without the
    /// per-run sandbox copy. Defaults to false so persisted snapshots remain
    /// sandboxed.
    #[serde(default)]
    pub local: bool,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

fn storage(error: impl std::fmt::Display) -> String {
    // SQLite errors can contain private paths or event text.
    let _ = error;
    "discovery_storage_failed".into()
}

fn instruction(config: &Config, event: &Event) -> Result<Instruction> {
    let summary = event.summary.trim();
    let (project, title, local) = if summary
        .get(.."[local]".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("[local]"))
    {
        (
            crate::config::DIRECT_ALIAS,
            &summary["[local]".len()..],
            true,
        )
    } else if let Some(rest) = summary.strip_prefix('[') {
        let (project, title) = rest
            .split_once(']')
            .ok_or("title_requires_registered_alias")?;
        (project, title, false)
    } else if config.projects.contains_key(crate::config::DIRECT_ALIAS) {
        (crate::config::DIRECT_ALIAS, summary, false)
    } else {
        return Err("title_requires_registered_alias".into());
    };
    if title.trim().is_empty() {
        return Err("task_title_empty".into());
    }
    let description = &event.description;
    let description_text = if let Some((before, rest)) = description.split_once(REPORT_START) {
        let (_, after) = rest
            .split_once(REPORT_END)
            .ok_or("malformed_autocal_report")?;
        if rest.matches(REPORT_START).count() != 0 || after.contains(REPORT_END) {
            return Err("ambiguous_autocal_report".into());
        }
        format!("{before}{after}")
    } else {
        if description.contains(REPORT_END) {
            return Err("malformed_autocal_report".into());
        }
        description.clone()
    };
    // The title is a complete instruction when the event body is empty (or
    // holds only an AutoCal report block).
    let text = if description_text.trim().is_empty() {
        title.trim().to_string()
    } else {
        description_text
    };
    if text.trim().is_empty() {
        return Err("instruction_empty".into());
    }
    if event.attachments.len() > crate::attachments::MAX_ATTACHMENTS {
        return Err("too_many_attachments".into());
    }
    Ok(Instruction {
        start_ms: event.start.milliseconds()?,
        project: project.into(),
        summary: title.trim().into(),
        text: text.trim().into(),
        local,
        attachments: crate::attachments::normalize(&event.attachments),
    })
}

pub(crate) fn access_allowed(
    config: &Config,
    calendar_id: &str,
    rules: &[AccessRule],
) -> Result<()> {
    let mut owners = 0;
    for rule in rules {
        // Google secondary calendars also own themselves; this is not a human writer.
        if rule.role == "owner"
            && rule.scope.kind == "user"
            && rule.scope.value.as_deref() == Some(calendar_id)
        {
            continue;
        }
        match rule.role.as_str() {
            "owner" | "writer" => {
                if rule.scope.kind != "user"
                    || !rule
                        .scope
                        .value
                        .as_ref()
                        .is_some_and(|email| config.allowed_writers.contains(email))
                {
                    return Err("calendar_has_unapproved_writer".into());
                }
                owners += 1;
            }
            "reader" | "freeBusyReader" | "none" => {}
            _ => return Err("unknown_calendar_access_role".into()),
        }
    }
    if owners == 0 {
        return Err("calendar_writer_acl_missing".into());
    }
    Ok(())
}

pub(crate) fn validate<'a>(
    config: &'a Config,
    calendar_id: &str,
    event: &Event,
) -> Result<(Instruction, &'a Project)> {
    if let Some(window) = &config.acceptance_window
        && (!window.event_ids.contains(&event.id)
            || event.extended_properties.private.get("autocal.a9_nonce") != Some(&window.nonce))
    {
        return Err("outside_explicit_acceptance_scope".into());
    }
    if event
        .extended_properties
        .private
        .contains_key("autocal.acceptance")
    {
        return Err("acceptance_events_are_never_executable".into());
    }
    if event.status == "cancelled" {
        return Err("cancelled".into());
    }
    if event.status != "confirmed"
        || event.event_type != "default"
        || event.private_copy
        || !event.attendees.is_empty()
        || !event.organizer.is_self
        || event.organizer.email != calendar_id
        || !config.allowed_writers.contains(&event.creator.email)
    {
        return Err("event_source_not_allowed".into());
    }
    let instruction = instruction(config, event)?;
    let project = config
        .projects
        .get(&instruction.project)
        .ok_or("unknown_project_alias")?;
    if let Some(window) = &config.acceptance_window
        && event.id != window.execution_event
    {
        return Err("acceptance_report_only_event".into());
    }
    Ok((instruction, project))
}

impl Ledger {
    pub(crate) fn bind_transport(&self, transport: &str) -> Result<()> {
        self.gate
            .connection()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS discovery_transport (
                id INTEGER PRIMARY KEY CHECK(id=1), transport TEXT NOT NULL
            );",
            )
            .map_err(storage)?;
        self.gate
            .connection()
            .execute(
                "INSERT INTO discovery_transport VALUES (1,?1) ON CONFLICT(id) DO NOTHING",
                [transport],
            )
            .map_err(storage)?;
        let bound: String = self
            .gate
            .connection()
            .query_row(
                "SELECT transport FROM discovery_transport WHERE id=1",
                [],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if bound != transport {
            return Err("simulation_and_live_calendar_require_separate_state".into());
        }
        Ok(())
    }

    pub(crate) fn open(config: &Config) -> Result<Self> {
        let gate = Gate::open(&config.state_directory).map_err(storage)?;
        let integrity: String = gate
            .connection()
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .map_err(storage)?;
        if integrity != "ok" {
            return Err("discovery_database_integrity_failed".into());
        }
        gate.connection()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS discovery_progress (
                calendar_id TEXT PRIMARY KEY NOT NULL, cutoff_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS event_instances (
                calendar_id TEXT NOT NULL, event_id TEXT NOT NULL,
                event_json TEXT NOT NULL, phase TEXT NOT NULL, reason TEXT NOT NULL,
                run_id TEXT UNIQUE, snapshot TEXT, claim_etag TEXT,
                revived INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(calendar_id, event_id)
            );
            CREATE TABLE IF NOT EXISTS discovery_acceptance_scope (
                id INTEGER PRIMARY KEY CHECK(id=1), scope TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS acceptance_exclusions (
                event_id TEXT PRIMARY KEY, reason TEXT NOT NULL
            );",
            )
            .map_err(storage)?;
        let has_revived = gate
            .connection()
            .prepare("PRAGMA table_info(event_instances)")
            .map_err(storage)?
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?
            .iter()
            .any(|name| name == "revived");
        if !has_revived {
            gate.connection()
                .execute(
                    "ALTER TABLE event_instances ADD COLUMN revived INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(storage)?;
        }
        let scope = serde_json::to_string(&config.acceptance_window).map_err(storage)?;
        gate.connection()
            .execute(
                "INSERT INTO discovery_acceptance_scope VALUES(1,?1) ON CONFLICT(id) DO NOTHING",
                [&scope],
            )
            .map_err(storage)?;
        let bound: String = gate
            .connection()
            .query_row(
                "SELECT scope FROM discovery_acceptance_scope WHERE id=1",
                [],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if bound != scope {
            return Err("acceptance_scope_cannot_change_for_existing_state".into());
        }
        Ok(Self { gate })
    }

    pub(crate) fn clock_now(&self) -> Result<i64> {
        let sample = match crate::clock::sample() {
            Ok(sample) => sample,
            Err(_) => {
                self.gate.fault_clock().map_err(storage)?;
                return Err("clock_unavailable_claims_paused".into());
            }
        };
        if !self.gate.observe_time(&sample).map_err(storage)? {
            return Err("clock_fault_new_claims_paused".into());
        }
        Ok(sample.wall_ms)
    }

    fn progress(&self, calendar: &str) -> Result<Option<i64>> {
        self.gate
            .connection()
            .query_row(
                "SELECT cutoff_ms FROM discovery_progress WHERE calendar_id = ?1",
                [calendar],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)
    }

    fn advance(&self, calendar: &str, cutoff: i64) -> Result<()> {
        self.gate
            .connection()
            .execute(
                "INSERT INTO discovery_progress VALUES (?1, ?2)
             ON CONFLICT(calendar_id) DO UPDATE SET cutoff_ms = max(cutoff_ms, excluded.cutoff_ms)",
                params![calendar, cutoff],
            )
            .map_err(storage)?;
        Ok(())
    }

    fn record(
        &self,
        config: &Config,
        calendar_id: &str,
        event: &Event,
        lower: i64,
        cutoff: i64,
    ) -> Result<()> {
        // Google Calendar synthesizes blank "CANCELLED" tombstones for old
        // occurrences of a rescheduled/deleted recurring series. They carry
        // no user task intent and must not produce cancellation notices.
        if event.status == "cancelled"
            && event.summary.trim() == "CANCELLED"
            && event.description.trim().is_empty()
        {
            return Ok(());
        }
        if event.id.is_empty()
            || event.id.len() > 1024
            || !event
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err("invalid_event_id".into());
        }
        let (phase, reason) = if event.status == "cancelled" {
            ("CANCELLED", "event_cancelled".to_owned())
        } else {
            if let Ok(start) = event.start.milliseconds()
                && (start < lower || start > cutoff)
            {
                // timeMin filters END, not START: long-running old events are only candidates.
                return Ok(());
            }
            match validate(config, calendar_id, event) {
                Err(reason) => ("REJECTED", reason),
                Ok((instruction, _)) if cutoff.saturating_sub(instruction.start_ms) > LATE_MS => {
                    ("MISSED", "late_over_30_minutes".into())
                }
                Ok(_) => ("CANDIDATE", "discovered".into()),
            }
        };
        let event_json = serde_json::to_string(event).map_err(storage)?;
        let prior: Option<(String, String)> = self
            .gate
            .connection()
            .query_row(
                "SELECT phase,event_json FROM event_instances
             WHERE calendar_id=?1 AND event_id=?2",
                params![calendar_id, event.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        let revived = prior.as_ref().is_some_and(|(prior_phase, prior_json)| {
            matches!(
                prior_phase.as_str(),
                "MISSED"
                    | "REJECTED"
                    | "CANCELLED"
                    | "BLOCKED"
                    | "SUCCEEDED"
                    | "UNVERIFIED"
                    | "FAILED"
                    | "FINISHED"
                    | "NEEDS_REVIEW"
            ) && match (
                serde_json::from_str::<Event>(prior_json)
                    .ok()
                    .and_then(|prior| prior.start.milliseconds().ok()),
                event.start.milliseconds().ok(),
            ) {
                (Some(previous), Some(current)) => previous != current,
                _ => false,
            }
        });
        if revived {
            // An event moved to a new start is a fresh intent from the user,
            // even when it still carries terminal state from the old run. Drop
            // the old run identity and allow owned stale markers to be replaced
            // on the next claim.
            self.gate
                .connection()
                .execute(
                    "UPDATE event_instances
                 SET event_json=?3,phase=?4,reason=?5,run_id=NULL,snapshot=NULL,claim_etag=NULL,revived=1
                 WHERE calendar_id=?1 AND event_id=?2",
                    params![calendar_id, event.id, event_json, phase, reason],
                )
                .map_err(storage)?;
        } else {
            self.gate
                .connection()
                .execute(
                    "INSERT INTO event_instances(calendar_id,event_id,event_json,phase,reason)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(calendar_id,event_id) DO UPDATE SET
                   event_json=excluded.event_json, phase=excluded.phase, reason=excluded.reason
                 WHERE event_instances.phase = 'CANDIDATE'",
                    params![calendar_id, event.id, event_json, phase, reason],
                )
                .map_err(storage)?;
        }
        Ok(())
    }

    fn state(&self, calendar: &str, id: &str, phase: &str, reason: &str) -> Result<()> {
        let changed = self.gate.connection().execute(
            "UPDATE event_instances SET phase=?3, reason=?4 WHERE calendar_id=?1 AND event_id=?2",
            params![calendar, id, phase, reason],
        ).map_err(storage)?;
        if changed != 1 {
            return Err("event_state_missing".into());
        }
        Ok(())
    }

    fn pending(&self, calendar: &str) -> Result<Vec<(String, String)>> {
        self.gate
            .connection()
            .prepare(
                "SELECT event_id, phase FROM event_instances WHERE calendar_id=?1
             AND (phase IN ('CANDIDATE','CLAIMING') OR (phase='NEEDS_REVIEW' AND reason LIKE 'claim_%')) ORDER BY rowid",
            )
            .map_err(storage)?
            .query_map([calendar], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(storage)?
            .collect::<rusqlite::Result<_>>()
            .map_err(storage)
    }

    pub(crate) fn report(&self, calendar: &str) -> Result<Value> {
        let rows: Vec<Value> = self.gate.connection().prepare(
            "SELECT event_id,phase,reason,run_id FROM event_instances WHERE calendar_id=?1 ORDER BY rowid",
        ).map_err(storage)?.query_map([calendar], |row| Ok(json!({
            "event_id": row.get::<_, String>(0)?, "phase": row.get::<_, String>(1)?,
            "reason": row.get::<_, String>(2)?, "run_id": row.get::<_, Option<String>>(3)?
        }))).map_err(storage)?.collect::<rusqlite::Result<_>>().map_err(storage)?;
        Ok(
            json!({"stage": "M1-no-execution", "cutoff_ms": self.progress(calendar)?, "events": rows}),
        )
    }
}

pub(crate) async fn discover(
    calendar: &impl Calendar,
    calendar_id: &str,
    config: &Config,
    ledger: &Ledger,
    cutoff: i64,
) -> Result<()> {
    let recent = cutoff.checked_sub(LATE_MS).ok_or("scan_time_overflow")?;
    let mut lower = ledger.progress(&calendar_id)?.unwrap_or(recent).min(recent);
    if ledger
        .progress(&calendar_id)?
        .is_some_and(|last| last > cutoff)
    {
        return Err("scan_clock_regressed".into());
    }
    loop {
        let upper = lower.saturating_add(SEGMENT_MS).min(cutoff);
        let mut token: Option<String> = None;
        let mut seen = BTreeSet::new();
        loop {
            let page = calendar
                .list(
                    calendar_id,
                    lower.checked_sub(1000).ok_or("scan_time_overflow")?,
                    upper.checked_add(1000).ok_or("scan_time_overflow")?,
                    token.as_deref(),
                )
                .await?;
            for event in page.items {
                if config
                    .acceptance_window
                    .as_ref()
                    .is_some_and(|window| !window.event_ids.contains(&event.id))
                {
                    ledger.gate.connection().execute(
                        "INSERT INTO acceptance_exclusions VALUES(?1,'OUT_OF_ACCEPTANCE_SCOPE_NO_CLAIM') ON CONFLICT(event_id) DO NOTHING",
                        [&event.id]).map_err(storage)?;
                    continue;
                }
                ledger.record(config, calendar_id, &event, lower, cutoff)?;
            }
            token = page.next_page_token;
            match &token {
                None => break,
                Some(value)
                    if value.is_empty() || !seen.insert(value.clone()) || seen.len() > 10_000 =>
                {
                    return Err("invalid_event_pagination".into());
                }
                _ => {}
            }
        }
        // Every page is durable before moving the last complete segment boundary.
        ledger.advance(&calendar_id, upper)?;
        if upper == cutoff {
            return Ok(());
        }
        lower = upper;
    }
}

/// Markers copied onto a new recurring-series occurrence (for example after a
/// Google Calendar "this and following" edit) can point at the old occurrence's
/// run. Reclaim them only when they belong to this claimant and that run is
/// already terminal on a different event. Copied live claims and terminal
/// markers on the same event stay blocked.
fn inherited_terminal_markers(
    ledger: &Ledger,
    config: &Config,
    calendar_id: &str,
    event: &Event,
) -> Result<bool> {
    let properties = &event.extended_properties.private;
    if properties.get("autocal.claimant") != Some(&config.claimant) {
        return Ok(false);
    }
    let Some(run) = properties
        .get("autocal.run_id")
        .or_else(|| properties.get("autocal.result_run"))
        .filter(|run| !run.is_empty())
    else {
        return Ok(false);
    };
    let owner: Option<String> = ledger
        .gate
        .connection()
        .query_row(
            "SELECT event_id FROM event_instances WHERE calendar_id=?1 AND run_id=?2",
            params![calendar_id, run],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    if owner.as_deref().is_none_or(|id| id == event.id) {
        return Ok(false);
    }
    let terminal: bool = ledger
        .gate
        .connection()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM scheduled_runs WHERE run_id=?1 AND result IS NOT NULL)
                 OR EXISTS(SELECT 1 FROM completed_runs WHERE run_id=?1)",
            [run],
            |row| row.get(0),
        )
        .map_err(storage)?;
    Ok(terminal)
}

pub(crate) async fn claim_candidates(
    calendar: &impl Calendar,
    calendar_id: &str,
    config: &Config,
    ledger: &Ledger,
    now: impl Fn() -> Result<i64>,
) -> Result<()> {
    // ACL is calendar-level authority. creator/organizer alone never establish writer trust.
    let rules = match calendar.access(calendar_id).await {
        Ok(rules) => rules,
        Err(error) => {
            for (id, phase) in ledger.pending(calendar_id)? {
                if phase == "CANDIDATE" {
                    ledger.state(&calendar_id, &id, "CANDIDATE", "calendar_acl_unverifiable")?;
                }
            }
            return Err(error);
        }
    };
    if let Err(reason) = access_allowed(config, calendar_id, &rules) {
        for (id, phase) in ledger.pending(calendar_id)? {
            if phase == "CANDIDATE" {
                ledger.state(&calendar_id, &id, "REJECTED", &reason)?;
            }
        }
        return Err(reason);
    }
    for (id, phase) in ledger.pending(calendar_id)? {
        if phase != "CANDIDATE" {
            reconcile_claim(calendar, calendar_id, config, ledger, &id, &now).await?;
            continue;
        }
        let event = calendar.get(calendar_id, &id).await?;
        let (instruction, project) = match validate(config, calendar_id, &event) {
            Ok(value) => value,
            Err(reason) => {
                ledger.state(&calendar_id, &id, "REJECTED", &reason)?;
                continue;
            }
        };
        let age = now()?
            .checked_sub(instruction.start_ms)
            .ok_or("age_overflow")?;
        if age < 0 {
            ledger.state(&calendar_id, &id, "CANDIDATE", "rescheduled_not_due")?;
            continue;
        }
        if age > LATE_MS {
            ledger.state(&calendar_id, &id, "MISSED", "expired_before_claim")?;
            continue;
        }
        let revived: bool = ledger
            .gate
            .connection()
            .query_row(
                "SELECT revived FROM event_instances WHERE calendar_id=?1 AND event_id=?2",
                params![calendar_id, &id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(storage)?
            != 0;
        let has_markers = ["autocal.run_id", "autocal.state", "autocal.claimant"]
            .iter()
            .any(|key| event.extended_properties.private.contains_key(*key));
        let own_claimant =
            event.extended_properties.private.get("autocal.claimant") == Some(&config.claimant);
        let inherited_stale = if has_markers && !revived && own_claimant {
            inherited_terminal_markers(ledger, config, calendar_id, &event)?
        } else {
            false
        };
        let reclaimable_markers = (revived || inherited_stale) && own_claimant;
        if has_markers && !reclaimable_markers {
            ledger.state(
                &calendar_id,
                &id,
                "BLOCKED",
                "existing_claim_or_terminal_marker",
            )?;
            continue;
        }
        let transaction = ledger
            .gate
            .connection()
            .unchecked_transaction()
            .map_err(storage)?;
        let snapshot = json!({"instruction": instruction, "verification": project});
        transaction
            .execute(
                "UPDATE event_instances SET phase='CLAIMING', reason='claim_intent_persisted',
               run_id=coalesce(run_id, lower(hex(randomblob(16)))), snapshot=?3, claim_etag=?4,
               event_json=?5 WHERE calendar_id=?1 AND event_id=?2 AND phase='CANDIDATE'",
                params![
                    calendar_id,
                    id,
                    snapshot.to_string(),
                    event.etag,
                    serde_json::to_string(&event).map_err(storage)?
                ],
            )
            .map_err(storage)?;
        let run: String = transaction
            .query_row(
                "SELECT run_id FROM event_instances WHERE calendar_id=?1 AND event_id=?2",
                params![calendar_id, id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        transaction.commit().map_err(storage)?;
        let task = crate::outbox::task_name(&serde_json::to_string(&event).map_err(storage)?);
        let description = match crate::outbox::merge_description(
            &event.description,
            &crate::outbox::claim_report(&task, &run, &instruction.project),
        ) {
            Ok(description) => description,
            Err(_) => {
                ledger.state(
                    &calendar_id,
                    &id,
                    "NEEDS_REVIEW",
                    "calendar_description_limit_exceeded",
                )?;
                continue;
            }
        };
        let mut properties = event.extended_properties.private.clone();
        if reclaimable_markers {
            properties.retain(|key, _| !key.starts_with("autocal."));
        }
        properties.insert("autocal.run_id".into(), run);
        properties.insert("autocal.claimant".into(), config.claimant.clone());
        properties.insert("autocal.state".into(), "CLAIMED".into());
        match calendar
            .claim(calendar_id, &event, properties, &description)
            .await
        {
            Err(PatchError::Conflict) => {
                ledger.state(
                    &calendar_id,
                    &id,
                    "CANDIDATE",
                    "etag_conflict_revalidate_next_scan",
                )?;
            }
            Err(PatchError::Rejected(code)) => {
                ledger.state(
                    &calendar_id,
                    &id,
                    "CANDIDATE",
                    &format!("claim_rejected_http_{code}"),
                )?;
            }
            Ok(()) | Err(PatchError::Unknown) => {
                // Verify actual server state even after HTTP success or lost response.
                reconcile_claim(calendar, calendar_id, config, ledger, &id, &now).await?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn reconcile_claim(
    calendar: &impl Calendar,
    calendar_id: &str,
    config: &Config,
    ledger: &Ledger,
    id: &str,
    now: &impl Fn() -> Result<i64>,
) -> Result<()> {
    let (run, snapshot): (String, String) = ledger
        .gate
        .connection()
        .query_row(
            "SELECT run_id,snapshot FROM event_instances WHERE calendar_id=?1 AND event_id=?2",
            params![calendar_id, id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(storage)?;
    let snapshot: Value = serde_json::from_str(&snapshot).map_err(storage)?;
    let expected: Instruction =
        serde_json::from_value(snapshot["instruction"].clone()).map_err(storage)?;
    let event = match calendar.get(calendar_id, id).await {
        Ok(event) => event,
        Err(_) => {
            return ledger.state(
                &calendar_id,
                id,
                "NEEDS_REVIEW",
                "claim_response_unverifiable_no_resubmit",
            );
        }
    };
    let own = event.extended_properties.private.get("autocal.run_id") == Some(&run)
        && event.extended_properties.private.get("autocal.claimant") == Some(&config.claimant)
        && event
            .extended_properties
            .private
            .get("autocal.state")
            .map(String::as_str)
            == Some("CLAIMED");
    if !own {
        return ledger.state(
            &calendar_id,
            id,
            "NEEDS_REVIEW",
            "claim_identity_unconfirmed_no_resubmit",
        );
    }
    let unchanged = validate(config, calendar_id, &event).is_ok_and(|(value, project)| {
        value == expected
            && serde_json::to_value(project)
                .is_ok_and(|project| project == snapshot["verification"])
    });
    if !unchanged {
        return ledger.state(
            &calendar_id,
            id,
            "NEEDS_REVIEW",
            "claimed_event_changed_no_execution",
        );
    }
    let age = now()?
        .checked_sub(expected.start_ms)
        .ok_or("age_overflow")?;
    if !(0..=LATE_MS).contains(&age) {
        return ledger.state(
            &calendar_id,
            id,
            "MISSED",
            "claim_confirmed_outside_execution_window",
        );
    }
    ledger.state(
        &calendar_id,
        id,
        "CLAIMED",
        "conditional_claim_verified_no_execution",
    )
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
