use super::*;
use crate::calendar::{AccessRule, AccessScope, Calendar, Event, Page, PatchError};
use std::cell::{Cell, RefCell};

const NOW: i64 = 1_800_000_000_000;

fn rfc3339(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn test_config(root: &Path) -> Config {
    Config {
        execution_mode: "trusted-account".into(),
        calendar_id: "tasks@example.com".into(),
        additional_calendar_ids: vec![],
        claimant: "test".into(),
        state_directory: root.to_path_buf(),
        allowed_writers: vec!["owner@example.com".into()],
        projects: BTreeMap::new(),
        browser_slots: vec![],
        direct: None,
        oauth: None,
        service: None,
        acceptance_window: None,
        handoff_regression: None,
        backup: None,
    }
}

fn make_event(id: &str, start_ms: i64, summary: &str) -> Event {
    let value = json!({
        "id": id,
        "etag": "\"v1\"",
        "status": "confirmed",
        "summary": summary,
        "description": "Bring the documents",
        "location": "Meeting room 3",
        "start": {"dateTime": rfc3339(start_ms), "timeZone": "Asia/Tokyo"},
        "end": {"dateTime": rfc3339(start_ms + 3_600_000), "timeZone": "Asia/Tokyo"},
        "updated": rfc3339(start_ms - 60_000),
        "organizer": {"email": "tasks@example.com", "self": true},
        "creator": {"email": "owner@example.com"},
        "reminders": {"useDefault": false, "overrides": [{"method": "popup", "minutes": 10}]}
    });
    serde_json::from_value(value).unwrap()
}

struct Fake {
    events: RefCell<Vec<Event>>,
    page_size: Cell<usize>,
    fail_page: Cell<Option<usize>>,
    lookups: Cell<usize>,
    claims: Cell<usize>,
    results: Cell<usize>,
    inserts: Cell<usize>,
    // 0 normal, 1 store then unknown, 2 unknown without store, 3 rejected 403
    insert_mode: Cell<u8>,
}

impl Fake {
    fn new(events: Vec<Event>) -> Self {
        Self {
            events: RefCell::new(events),
            page_size: Cell::new(2),
            fail_page: Cell::new(None),
            lookups: Cell::new(0),
            claims: Cell::new(0),
            results: Cell::new(0),
            inserts: Cell::new(0),
            insert_mode: Cell::new(0),
        }
    }

    fn writes(&self) -> usize {
        self.claims.get() + self.results.get() + self.inserts.get()
    }
}

impl Calendar for Fake {
    async fn access(&self, _calendar: &str) -> Result<Vec<AccessRule>> {
        Ok(vec![AccessRule {
            role: "owner".into(),
            scope: AccessScope {
                kind: "user".into(),
                value: Some("owner@example.com".into()),
            },
        }])
    }

    async fn list(
        &self,
        _calendar: &str,
        lower: i64,
        upper: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        let mut events: Vec<Event> = self
            .events
            .borrow()
            .iter()
            .filter(|event| {
                event.status != "cancelled"
                    && event
                        .start
                        .milliseconds()
                        .is_ok_and(|start| start >= lower && start <= upper)
            })
            .cloned()
            .collect();
        events.sort_by(|left, right| left.id.cmp(&right.id));
        let size = self.page_size.get().max(1);
        let index: usize = page.map(|value| value.parse().unwrap()).unwrap_or(0);
        let start = index * size;
        let items = events
            .iter()
            .skip(start)
            .take(size)
            .cloned()
            .collect::<Vec<_>>();
        let next = (start + size < events.len()).then(|| (index + 1).to_string());
        Ok(Page {
            items,
            next_page_token: next,
        })
    }

    async fn list_upcoming(&self, _calendar: &str, lower: i64, page: Option<&str>) -> Result<Page> {
        let index: usize = page.map(|value| value.parse().unwrap()).unwrap_or(0);
        if self.fail_page.get() == Some(index) {
            return Err("synthetic_backup_page_failure".into());
        }
        let mut events: Vec<Event> = self
            .events
            .borrow()
            .iter()
            .filter(|event| {
                event.status != "cancelled"
                    && event.start.milliseconds().is_ok_and(|start| start >= lower)
            })
            .cloned()
            .collect();
        events.sort_by(|left, right| left.id.cmp(&right.id));
        let size = self.page_size.get().max(1);
        let start = index * size;
        let items = events
            .iter()
            .skip(start)
            .take(size)
            .cloned()
            .collect::<Vec<_>>();
        let next = (start + size < events.len()).then(|| (index + 1).to_string());
        Ok(Page {
            items,
            next_page_token: next,
        })
    }

    async fn get(&self, _calendar: &str, id: &str) -> Result<Event> {
        self.events
            .borrow()
            .iter()
            .find(|event| event.id == id)
            .cloned()
            .ok_or_else(|| "calendar_http_404".into())
    }

    async fn lookup(&self, _calendar: &str, id: &str) -> Result<Option<Event>> {
        self.lookups.set(self.lookups.get() + 1);
        Ok(self
            .events
            .borrow()
            .iter()
            .find(|event| event.id == id)
            .cloned())
    }

    async fn claim(
        &self,
        _calendar: &str,
        _event: &Event,
        _properties: BTreeMap<String, String>,
        _description: &str,
    ) -> std::result::Result<(), PatchError> {
        self.claims.set(self.claims.get() + 1);
        Err(PatchError::Rejected(500))
    }

    async fn result(
        &self,
        _calendar: &str,
        _event: &Event,
        _description: &str,
        _properties: BTreeMap<String, String>,
        _end: Option<Value>,
    ) -> std::result::Result<(), PatchError> {
        self.results.set(self.results.get() + 1);
        Err(PatchError::Rejected(500))
    }

    async fn insert(
        &self,
        _calendar: &str,
        event: &Value,
    ) -> std::result::Result<Event, PatchError> {
        self.inserts.set(self.inserts.get() + 1);
        match self.insert_mode.get() {
            2 => return Err(PatchError::Unknown),
            3 => return Err(PatchError::Rejected(403)),
            _ => {}
        }
        let mut events = self.events.borrow_mut();
        if let Some(id) = event["id"].as_str()
            && events.iter().any(|existing| existing.id == id)
        {
            return Err(PatchError::Conflict);
        }
        let mut object = event
            .as_object()
            .cloned()
            .ok_or(PatchError::Rejected(400))?;
        object.insert("etag".into(), json!("\"created\""));
        object.insert("status".into(), json!("confirmed"));
        let created: Event =
            serde_json::from_value(Value::Object(object)).map_err(|_| PatchError::Rejected(400))?;
        events.push(created.clone());
        if self.insert_mode.get() == 1 {
            Err(PatchError::Unknown)
        } else {
            Ok(created)
        }
    }
}

fn options() -> ApplyOptions {
    ApplyOptions {
        operator: "tester".into(),
        reason: "synthetic disaster recovery".into(),
        evidence: "fixture-loss".into(),
    }
}

#[tokio::test]
async fn backup_sync_is_read_only_paginated_atomic_and_versioned() {
    let root = tempfile::tempdir().unwrap();
    let mut config = test_config(root.path());
    config.backup = Some(crate::config::BackupConfig {
        directory: None,
        interval_seconds: 60,
        retain: 2,
    });
    let mut cancelled = make_event("cancelled", NOW + 5_000_000, "Cancelled");
    cancelled.status = "cancelled".into();
    let fake = Fake::new(vec![
        make_event("a", NOW + 3_600_000, "Future A"),
        make_event("b", NOW + 7_200_000, "Future B"),
        make_event("past", NOW - 3_600_000, "Past"),
        cancelled,
    ]);
    fake.page_size.set(1);

    let first = sync(&fake, &config, &config.calendar_id, NOW)
        .await
        .unwrap();
    assert_eq!(first.event_count, 2);
    assert_eq!(fake.writes(), 0, "backup sync must never write Calendar");
    let latest = load_snapshot(&config.backup_directory().join("latest.json"), None).unwrap();
    assert_eq!(latest.event_count, 2);
    assert_eq!(
        snapshot_meta(&config.backup_directory().join("latest.json")).unwrap(),
        (latest.completed_at_ms, latest.event_count)
    );
    assert_eq!(latest.events[0]["id"], "a");
    assert_eq!(latest.events[1]["id"], "b");
    assert_eq!(
        latest.events[0]["end"]["dateTime"],
        rfc3339(NOW + 3_600_000 + 3_600_000)
    );
    assert_eq!(latest.events[0]["location"], "Meeting room 3");
    let first_snapshot = first.snapshot_path.clone();
    assert!(first_snapshot.exists());

    // A failed page must leave the last complete snapshot untouched.
    fake.fail_page.set(Some(1));
    assert!(
        sync(&fake, &config, &config.calendar_id, NOW + 1_000)
            .await
            .is_err()
    );
    fake.fail_page.set(None);
    let after_failure =
        load_snapshot(&config.backup_directory().join("latest.json"), None).unwrap();
    assert_eq!(after_failure.sha256, latest.sha256);
    assert_eq!(snapshot_files(&config.backup_directory()).unwrap().len(), 1);

    // Later sync reflects a deletion and keeps the old immutable snapshot.
    fake.events.borrow_mut().retain(|event| event.id != "b");
    let second = sync(&fake, &config, &config.calendar_id, NOW + 2_000)
        .await
        .unwrap();
    assert_eq!(second.event_count, 1);
    assert!(first_snapshot.exists());
    let current = load_snapshot(&config.backup_directory().join("latest.json"), None).unwrap();
    assert_eq!(current.events[0]["id"], "a");

    // Even if the calendar becomes empty and retention is tiny, the last
    // non-empty snapshot is kept, so a data-loss event cannot erase the only
    // good backup.
    fake.events.borrow_mut().clear();
    let empty = sync(&fake, &config, &config.calendar_id, NOW + 3_000)
        .await
        .unwrap();
    assert_eq!(empty.event_count, 0);
    assert!(empty.anomaly.is_some());
    let all = load_all_snapshots(&config.backup_directory(), None).unwrap();
    assert!(all.iter().any(|(_, snapshot)| snapshot.event_count == 1));
    assert!(all.iter().any(|(_, snapshot)| snapshot.event_count == 0));
}

#[tokio::test]
async fn restore_never_overwrites_calendar_and_reconciles_missing_only() {
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path());
    let mut kept = make_event("kept", NOW + 3_600_000, "Original title");
    let mut removed = make_event("removed", NOW + 7_200_000, "Will be restored");
    removed
        .extended_properties
        .private
        .insert("user.note".into(), "keep-me".into());
    removed
        .extended_properties
        .private
        .insert("autocal.run_id".into(), "old-run".into());
    removed
        .extended_properties
        .private
        .insert("autocal.state".into(), "SUCCEEDED".into());
    let mut cancelled = make_event("cancelled", NOW + 10_000_000, "Cancelled on purpose");
    let fake = Fake::new(vec![kept.clone(), removed.clone(), cancelled.clone()]);
    let snapshot = {
        let _ = sync(&fake, &config, &config.calendar_id, NOW)
            .await
            .unwrap();
        load_snapshot(
            &config.backup_directory().join("latest.json"),
            Some(&config.calendar_id),
        )
        .unwrap()
    };
    assert_eq!(snapshot.event_count, 3);

    // Calendar is the source of truth: one event edited, one cancelled, one
    // additionally added after the snapshot; `removed` disappeared.
    kept.summary = "User-edited title".into();
    kept.start.date_time = Some(rfc3339(NOW + 4_000_000));
    kept.extra
        .insert("updated".into(), json!(rfc3339(NOW + 5_000)));
    cancelled.status = "cancelled".into();
    let mut added = make_event("added", NOW + 12_000_000, "Added after backup");
    added
        .extra
        .insert("updated".into(), json!(rfc3339(NOW + 6_000)));
    *fake.events.borrow_mut() = vec![kept.clone(), cancelled.clone(), added.clone()];
    let now = NOW + 10_000;

    let plan = plan_restore(
        &fake,
        &config,
        &config.calendar_id,
        &config.backup_directory().join("latest.json"),
        &snapshot,
        now,
    )
    .await
    .unwrap();
    assert_eq!(plan.future_backup_events, 3);
    assert_eq!(plan.present_modified, 1);
    assert_eq!(plan.cancelled_in_calendar, 1);
    assert_eq!(plan.missing.len(), 1);
    assert_eq!(plan.missing[0].backup_id, "removed");
    assert_eq!(plan.calendar_only, 1);
    assert!(plan.stale, "calendar has changes newer than the snapshot");
    assert!(
        apply_restore(&fake, &config, &snapshot, &plan, &options(), false, None)
            .await
            .is_err()
    );
    assert_eq!(fake.inserts.get(), 0);

    let result = apply_restore(&fake, &config, &snapshot, &plan, &options(), true, None)
        .await
        .unwrap();
    assert_eq!(result.status, "COMPLETE");
    assert_eq!(fake.inserts.get(), 1);
    let events = fake.events.borrow().clone();
    let kept_after = events.iter().find(|event| event.id == "kept").unwrap();
    assert_eq!(kept_after.summary, "User-edited title");
    assert_eq!(kept_after.start.date_time, kept.start.date_time);
    let cancelled_after = events.iter().find(|event| event.id == "cancelled").unwrap();
    assert_eq!(cancelled_after.status, "cancelled");
    let added_after = events.iter().find(|event| event.id == "added").unwrap();
    assert_eq!(added_after.summary, "Added after backup");
    let restored = events
        .iter()
        .find(|event| event.id == plan.missing[0].derived_id)
        .unwrap();
    assert!(restored.id.starts_with("autocalrestore"));
    assert_eq!(restored.summary, "Will be restored");
    assert_eq!(restored.description, "Bring the documents");
    assert_eq!(
        restored.extra.get("location").and_then(Value::as_str),
        Some("Meeting room 3")
    );
    assert_eq!(
        restored
            .extended_properties
            .private
            .get("user.note")
            .map(String::as_str),
        Some("keep-me")
    );
    assert!(
        !restored
            .extended_properties
            .private
            .contains_key("autocal.run_id")
    );
    assert!(
        !restored
            .extended_properties
            .private
            .contains_key("autocal.state")
    );
    assert!(
        restored
            .extended_properties
            .private
            .contains_key(RESTORE_KEY)
    );

    // Re-running is idempotent: the restored event is recognized by marker.
    let replay = plan_restore(
        &fake,
        &config,
        &config.calendar_id,
        &config.backup_directory().join("latest.json"),
        &snapshot,
        now + 1_000,
    )
    .await
    .unwrap();
    assert_eq!(replay.missing.len(), 0);
    assert_eq!(replay.already_restored, 1);
    let inserts_before = fake.inserts.get();
    let result = apply_restore(&fake, &config, &snapshot, &replay, &options(), true, None)
        .await
        .unwrap();
    assert_eq!(result.status, "COMPLETE");
    assert_eq!(fake.inserts.get(), inserts_before);
}

#[tokio::test]
async fn total_loss_restore_recreates_future_events_and_handles_unknown_reply() {
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path());
    let fake = Fake::new(vec![
        make_event("soon", NOW + 1_000, "Soon past by restore time"),
        make_event("first", NOW + 10_000, "First future"),
        make_event("second", NOW + 20_000, "Second future"),
    ]);
    let _ = sync(&fake, &config, &config.calendar_id, NOW)
        .await
        .unwrap();
    let snapshot = load_snapshot(
        &config.backup_directory().join("latest.json"),
        Some(&config.calendar_id),
    )
    .unwrap();
    fake.events.borrow_mut().clear(); // Calendar data loss.

    let plan = plan_restore(
        &fake,
        &config,
        &config.calendar_id,
        &config.backup_directory().join("latest.json"),
        &snapshot,
        NOW + 5_000,
    )
    .await
    .unwrap();
    assert_eq!(plan.skipped_past_backup_events, 1);
    assert_eq!(plan.future_backup_events, 2);
    assert_eq!(plan.missing.len(), 2);
    assert!(!plan.stale);
    assert_eq!(plan.calendar_only, 0);

    // First insert's response is lost after the server stored it; the
    // deterministic id is reconciled by GET and never replayed.
    fake.insert_mode.set(1);
    let result = apply_restore(&fake, &config, &snapshot, &plan, &options(), false, None)
        .await
        .unwrap();
    assert_eq!(result.status, "COMPLETE");
    assert_eq!(result.restored.len(), 2);
    assert!(
        result
            .restored
            .iter()
            .all(|item| item.outcome == "reconciled_after_unknown_reply")
    );
    assert_eq!(fake.inserts.get(), 2);
    assert_eq!(fake.events.borrow().len(), 2);
    let events = fake.events.borrow().clone();
    assert!(events.iter().any(|event| event.summary == "First future"));
    assert!(events.iter().any(|event| event.summary == "Second future"));
    for event in &events {
        assert!(event.extra.contains_key("end"));
        assert!(event.extended_properties.private.contains_key(RESTORE_KEY));
    }
    assert!(result.receipt_path.exists());
    let journal = read_private_bytes(
        &config.backup_directory().join("restore-journal.json"),
        1_000_000,
    )
    .unwrap();
    let journal: Value = serde_json::from_slice(&journal).unwrap();
    assert_eq!(journal["phase"], "COMPLETE");
    assert_eq!(journal["entries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn unknown_reply_without_creation_stops_and_next_run_reuses_same_id() {
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path());
    let fake = Fake::new(vec![make_event("only", NOW + 10_000, "Only event")]);
    let _ = sync(&fake, &config, &config.calendar_id, NOW)
        .await
        .unwrap();
    let snapshot = load_snapshot(
        &config.backup_directory().join("latest.json"),
        Some(&config.calendar_id),
    )
    .unwrap();
    fake.events.borrow_mut().clear();
    let path = config.backup_directory().join("latest.json");
    let plan = plan_restore(
        &fake,
        &config,
        &config.calendar_id,
        &path,
        &snapshot,
        NOW + 1_000,
    )
    .await
    .unwrap();
    let derived_id = plan.missing[0].derived_id.clone();
    fake.insert_mode.set(2);
    let result = apply_restore(&fake, &config, &snapshot, &plan, &options(), false, None)
        .await
        .unwrap();
    assert_eq!(result.status, "FAILED");
    assert_eq!(
        result.failure.as_deref(),
        Some("restore_insert_response_unknown_event_absent")
    );
    assert_eq!(fake.inserts.get(), 1);
    assert!(fake.events.borrow().is_empty());

    fake.insert_mode.set(0);
    let retry_plan = plan_restore(
        &fake,
        &config,
        &config.calendar_id,
        &path,
        &snapshot,
        NOW + 2_000,
    )
    .await
    .unwrap();
    assert_eq!(retry_plan.missing.len(), 1);
    assert_eq!(retry_plan.missing[0].derived_id, derived_id);
    let retry = apply_restore(
        &fake,
        &config,
        &snapshot,
        &retry_plan,
        &options(),
        false,
        None,
    )
    .await
    .unwrap();
    assert_eq!(retry.status, "COMPLETE");
    assert_eq!(fake.events.borrow().len(), 1);
    assert_eq!(fake.events.borrow()[0].id, derived_id);
}

#[test]
fn snapshot_validation_detects_tampering_and_calendar_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path());
    let directory = config.backup_directory();
    ensure_backup_directory(&directory, true).unwrap();
    let snapshot = Snapshot::build(
        config.calendar_id.clone(),
        NOW,
        NOW,
        vec![serde_json::to_value(make_event("a", NOW + 3_600_000, "A")).unwrap()],
    );
    let path = directory.join("snapshot-test.json");
    write_private_json(&path, &snapshot).unwrap();
    load_snapshot(&path, Some(&config.calendar_id)).unwrap();
    assert!(
        load_snapshot(&path, Some("other@example.com"))
            .err()
            .unwrap()
            .contains("invalid_header")
    );
    let mut tampered = snapshot.clone();
    tampered.events[0]["summary"] = json!("Tampered");
    write_private_json(&path, &tampered).unwrap();
    assert_eq!(
        load_snapshot(&path, Some(&config.calendar_id))
            .err()
            .unwrap(),
        "backup_snapshot_checksum_mismatch"
    );
}

#[test]
fn all_day_and_timezone_event_times_parse_without_confusing_dates() {
    assert_eq!(
        parse_event_time_ms(&json!({"date": "2027-01-15"})),
        Some(
            NaiveDate::from_ymd_opt(2027, 1, 15)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis()
        )
    );
    assert_eq!(
        parse_event_time_ms(&json!({
            "dateTime": "2027-01-15T09:00:00",
            "timeZone": "Asia/Tokyo"
        })),
        parse_event_time_ms(&json!({"dateTime": "2027-01-15T00:00:00Z"}))
    );
}

#[tokio::test]
async fn additional_calendar_backup_uses_isolated_directory_and_snapshot_identity() {
    let root = tempfile::tempdir().unwrap();
    let mut config = test_config(root.path());
    let second = "second@example.com".to_owned();
    config.additional_calendar_ids = vec![second.clone()];
    let fake = Fake::new(vec![make_event("a", NOW + 3_600_000, "Future A")]);
    let summary = sync(&fake, &config, &second, NOW).await.unwrap();
    assert_eq!(
        summary.snapshot_path.parent().unwrap(),
        config.backup_directory().join("calendars").join(&second)
    );
    let snapshot = load_snapshot(&summary.snapshot_path, Some(&second)).unwrap();
    assert_eq!(snapshot.calendar_id, second);
    assert!(!config.backup_directory().join("latest.json").exists());
}
