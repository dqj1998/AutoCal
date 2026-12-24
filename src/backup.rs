//! Versioned, read-only backups of future Calendar appointments and an
//! explicit, conservative restore path.
//!
//! Guarantees:
//! - backup sync only reads Calendar (ACL check + upcoming list);
//! - a partial or failed scan never replaces `latest.json`;
//! - snapshots are immutable, checksummed and retained even if a later scan
//!   sees an unexpectedly empty calendar;
//! - restore never patches or deletes existing Calendar events. Existing or
//!   cancelled events always win over the backup. Only definitely missing
//!   events are inserted, with deterministic ids so retries and reconciled
//!   lost responses cannot create duplicates.

use crate::calendar::{Calendar, Event, PatchError};
use crate::config::Config;
use crate::discovery::{Ledger, access_allowed};
use crate::gate::Gate;
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) type Result<T> = std::result::Result<T, String>;

const SNAPSHOT_SCHEMA: u32 = 1;
const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_INSERT_EVENT_BYTES: usize = 1024 * 1024;
const RESTORE_PREFIX: &str = "autocalrestore";
const RESTORE_KEY: &str = "autocal.restore_id";
const SNAPSHOT_PREFIX: &str = "snapshot-";
const SNAPSHOT_SUFFIX: &str = ".json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    schema: u32,
    calendar_id: String,
    captured_at_ms: i64,
    completed_at_ms: i64,
    event_count: usize,
    events: Vec<Value>,
    sha256: String,
}

impl Snapshot {
    fn build(
        calendar_id: String,
        captured_at_ms: i64,
        completed_at_ms: i64,
        events: Vec<Value>,
    ) -> Self {
        let mut snapshot = Self {
            schema: SNAPSHOT_SCHEMA,
            calendar_id,
            captured_at_ms,
            completed_at_ms,
            event_count: events.len(),
            events,
            sha256: String::new(),
        };
        snapshot.events.sort_by(|left, right| {
            left["id"]
                .as_str()
                .unwrap_or("")
                .cmp(right["id"].as_str().unwrap_or(""))
        });
        snapshot.sha256 = snapshot_digest(
            &snapshot.calendar_id,
            snapshot.captured_at_ms,
            snapshot.completed_at_ms,
            &snapshot.events,
        );
        snapshot
    }

    fn validate(&self, expected_calendar: Option<&str>) -> Result<()> {
        if self.schema != SNAPSHOT_SCHEMA
            || self.calendar_id.trim().is_empty()
            || self.calendar_id.len() > 1024
            || self.event_count != self.events.len()
            || self.sha256.len() != 64
            || self.completed_at_ms < self.captured_at_ms
            || expected_calendar.is_some_and(|id| self.calendar_id != id)
        {
            return Err("backup_snapshot_invalid_header".into());
        }
        let mut ids = BTreeSet::new();
        for event in &self.events {
            validate_backup_event(event)?;
            let id = event["id"].as_str().ok_or("backup_event_id_missing")?;
            if !ids.insert(id.to_owned()) {
                return Err("backup_snapshot_duplicate_event_id".into());
            }
        }
        let digest = snapshot_digest(
            &self.calendar_id,
            self.captured_at_ms,
            self.completed_at_ms,
            &self.events,
        );
        if digest != self.sha256 {
            return Err("backup_snapshot_checksum_mismatch".into());
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct BackupStatus {
    #[serde(default)]
    last_attempt_ms: Option<i64>,
    #[serde(default)]
    last_success_ms: Option<i64>,
    #[serde(default)]
    last_success_snapshot: Option<String>,
    #[serde(default)]
    last_success_events: Option<usize>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    anomaly: Option<String>,
}

pub(crate) struct SyncSummary {
    pub snapshot_path: PathBuf,
    pub event_count: usize,
    pub captured_at_ms: i64,
    pub sha256: String,
    pub anomaly: Option<String>,
}

#[derive(Clone)]
pub(crate) struct MissingEvent {
    pub backup_id: String,
    pub derived_id: String,
    pub restore_marker: String,
    pub summary: String,
    pub start: Value,
    raw: Value,
    payload: Value,
}

pub(crate) struct RestorePlan {
    pub calendar_id: String,
    pub snapshot_path: PathBuf,
    pub snapshot_sha256: String,
    pub snapshot_completed_at_ms: i64,
    pub now_ms: i64,
    pub skipped_past_backup_events: usize,
    pub future_backup_events: usize,
    pub present_unchanged: usize,
    pub present_modified: usize,
    pub cancelled_in_calendar: usize,
    pub already_restored: usize,
    pub missing: Vec<MissingEvent>,
    pub calendar_only: usize,
    pub newer_calendar_events: usize,
    pub stale: bool,
    pub stale_reasons: Vec<String>,
}

impl RestorePlan {
    pub(crate) fn summary_json(&self) -> Value {
        json!({
            "calendar_id": self.calendar_id,
            "snapshot": self.snapshot_path,
            "snapshot_sha256": self.snapshot_sha256,
            "snapshot_completed_at_ms": self.snapshot_completed_at_ms,
            "now_ms": self.now_ms,
            "skipped_past_backup_events": self.skipped_past_backup_events,
            "future_backup_events": self.future_backup_events,
            "present_unchanged": self.present_unchanged,
            "present_modified_calendar_wins": self.present_modified,
            "cancelled_in_calendar_wins": self.cancelled_in_calendar,
            "already_restored": self.already_restored,
            "missing_count": self.missing.len(),
            "missing": self.missing.iter().map(|item| json!({
                "backup_id": item.backup_id,
                "derived_id": item.derived_id,
                "summary": item.summary,
                "start": item.start,
            })).collect::<Vec<_>>(),
            "calendar_has_newer_events": self.newer_calendar_events,
            "calendar_only_events": self.calendar_only,
            "snapshot_is_stale": self.stale,
            "stale_reasons": self.stale_reasons,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct RestoredItem {
    pub backup_id: String,
    pub restored_id: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub(crate) struct ApplyResult {
    pub status: String,
    pub restored: Vec<RestoredItem>,
    pub failure: Option<String>,
    pub receipt_path: PathBuf,
}

impl ApplyResult {
    pub(crate) fn summary_json(&self, plan: &RestorePlan) -> Value {
        json!({
            "status": self.status,
            "calendar_id": plan.calendar_id,
            "snapshot": plan.snapshot_path,
            "snapshot_sha256": plan.snapshot_sha256,
            "missing_before_apply": plan.missing.len(),
            "restored": self.restored,
            "failure": self.failure,
            "receipt": self.receipt_path,
        })
    }
}

fn unix_ms() -> Result<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .map_err(|_| "backup_clock_unavailable".into())
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn snapshot_digest(
    calendar_id: &str,
    captured_at_ms: i64,
    completed_at_ms: i64,
    events: &[Value],
) -> String {
    let payload = json!({
        "schema": SNAPSHOT_SCHEMA,
        "calendar_id": calendar_id,
        "captured_at_ms": captured_at_ms,
        "completed_at_ms": completed_at_ms,
        "events": events,
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    hex_encode(&Sha256::digest(&bytes))
}

fn restore_marker(calendar_id: &str, backup_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"autocal-restore-v1\0");
    hasher.update(calendar_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(backup_id.as_bytes());
    hex_encode(&hasher.finalize())
}

fn derived_restore_id(marker: &str) -> String {
    // Google event ids accept base32hex (a-v, 0-9); the prefix and hex digest
    // both use only that alphabet and stay well below the 1024-char limit.
    format!("{RESTORE_PREFIX}{marker}")
}

fn validate_backup_event(event: &Value) -> Result<()> {
    let Some(object) = event.as_object() else {
        return Err("backup_event_not_object".into());
    };
    let Some(id) = event["id"].as_str() else {
        return Err("backup_event_id_missing".into());
    };
    if id.is_empty()
        || id.len() > 1024
        || id.chars().any(char::is_control)
        || !object.contains_key("id")
    {
        return Err("backup_event_id_invalid".into());
    }
    if event["status"].as_str() == Some("cancelled") {
        return Err("backup_snapshot_contains_cancelled_event".into());
    }
    Ok(())
}

fn parse_event_time_ms(time: &Value) -> Option<i64> {
    if let Some(date_time) = time.get("dateTime").and_then(Value::as_str) {
        if let Ok(parsed) = DateTime::parse_from_rfc3339(date_time) {
            return Some(parsed.timestamp_millis());
        }
        if let Some(zone) = time.get("timeZone").and_then(Value::as_str) {
            let zone: chrono_tz::Tz = zone.parse().ok()?;
            let naive = NaiveDateTime::parse_from_str(date_time, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
            return zone
                .from_local_datetime(&naive)
                .single()
                .map(|parsed| parsed.timestamp_millis());
        }
    }
    if let Some(date) = time.get("date").and_then(Value::as_str) {
        let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    None
}

fn event_start_ms(event: &Value) -> Option<i64> {
    parse_event_time_ms(event.get("start")?)
}

fn event_updated_ms(event: &Value) -> Option<i64> {
    let updated = event.get("updated").and_then(Value::as_str)?;
    DateTime::parse_from_rfc3339(updated)
        .ok()
        .map(|value| value.timestamp_millis())
}

fn ensure_backup_directory(directory: &Path, create: bool) -> Result<()> {
    if create {
        crate::supervisor::private_directory(directory)
            .map_err(|_| "backup_directory_unavailable")?;
        return Ok(());
    }
    let metadata = fs::symlink_metadata(directory).map_err(|_| "backup_directory_missing")?;
    let uid = rustix::process::getuid();
    if !metadata.is_dir()
        || metadata.uid() != uid.as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err("backup_private_directory_required".into());
    }
    Ok(())
}

fn read_private_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let uid = rustix::process::getuid();
    if uid.is_root() || uid != rustix::process::geteuid() {
        return Err("backup_nonroot_unchanged_uid_required".into());
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| "backup_file_unavailable")?;
    if !metadata.is_file()
        || metadata.uid() != uid.as_raw()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > max_bytes
    {
        return Err("backup_owned_private_regular_file_required".into());
    }
    fs::read(path).map_err(|_| "backup_file_read_failed".into())
}

fn write_private_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().ok_or("backup_parent_missing")?;
    crate::supervisor::private_directory(parent).map_err(|_| "backup_directory_unavailable")?;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        let uid = rustix::process::getuid();
        if !metadata.is_file()
            || metadata.uid() != uid.as_raw()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err("backup_existing_file_not_private_regular".into());
        }
    }
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| "backup_write_failed")?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| "backup_write_failed")?;
    {
        // Unbuffered serde_json writes issue one syscall per token; large
        // snapshots need the buffer to stay fast.
        let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, &mut file);
        serde_json::to_writer(&mut writer, value).map_err(|_| "backup_write_failed")?;
        writer.flush().map_err(|_| "backup_flush_failed")?;
    }
    file.as_file()
        .sync_all()
        .map_err(|_| "backup_sync_failed")?;
    file.persist(path).map_err(|_| "backup_replace_failed")?;
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "backup_directory_sync_failed".into())
}

fn load_snapshot(path: &Path, expected_calendar: Option<&str>) -> Result<Snapshot> {
    let bytes = read_private_bytes(path, MAX_SNAPSHOT_BYTES)?;
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).map_err(|_| "backup_snapshot_invalid_json")?;
    snapshot.validate(expected_calendar)?;
    Ok(snapshot)
}

fn snapshot_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory).map_err(|_| "backup_directory_unreadable")? {
        let entry = entry.map_err(|_| "backup_directory_unreadable")?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(SNAPSHOT_PREFIX) && name.ends_with(SNAPSHOT_SUFFIX) {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

fn load_all_snapshots(
    directory: &Path,
    expected_calendar: Option<&str>,
) -> Result<Vec<(PathBuf, Snapshot)>> {
    let mut snapshots = Vec::new();
    for path in snapshot_files(directory)? {
        let snapshot = load_snapshot(&path, expected_calendar)?;
        snapshots.push((path, snapshot));
    }
    snapshots.sort_by(|left, right| {
        left.1
            .completed_at_ms
            .cmp(&right.1.completed_at_ms)
            .then_with(|| left.0.cmp(&right.0))
    });
    Ok(snapshots)
}

fn read_status(directory: &Path) -> BackupStatus {
    let path = directory.join("status.json");
    if !path.exists() {
        return BackupStatus::default();
    }
    read_private_bytes(&path, 1024 * 1024)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Read only the small metadata prefix of a snapshot for retention/anomaly
/// decisions. Full JSON validation stays in `load_snapshot` (restore/tests);
/// hourly pruning must not re-parse every 100 MB snapshot on slow disks.
fn snapshot_meta(path: &Path) -> Result<(i64, usize)> {
    let file = fs::File::open(path).map_err(|_| "backup_file_unavailable")?;
    use std::io::Read;
    let mut prefix = vec![0_u8; 4096];
    let mut handle = file;
    let mut filled = 0usize;
    loop {
        match handle.read(&mut prefix[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                if filled == prefix.len() {
                    break;
                }
            }
            Err(_) => return Err("backup_file_read_failed".into()),
        }
    }
    let text = String::from_utf8_lossy(&prefix[..filled]);
    let field = |name: &str| -> Result<i64> {
        let key = format!("\"{name}\":");
        let start = text
            .find(&key)
            .ok_or_else(|| "backup_meta_missing".to_owned())?
            + key.len();
        let digits: String = text[start..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().map_err(|_| "backup_meta_invalid".to_owned())
    };
    let completed_at_ms = field("completed_at_ms")?;
    let event_count =
        usize::try_from(field("event_count")?).map_err(|_| "backup_meta_invalid".to_owned())?;
    Ok((completed_at_ms, event_count))
}

fn prune_snapshots(directory: &Path, retain: usize) -> Result<()> {
    // Ignore corrupt/unreadable files here: never delete what cannot be
    // verified, and never let one damaged history file block new backups.
    // Keep only metadata so a large snapshot history does not pin every
    // event list in memory while pruning.
    let mut snapshots = Vec::new();
    for path in snapshot_files(directory)? {
        if let Ok((completed_at_ms, event_count)) = snapshot_meta(&path) {
            snapshots.push((path, completed_at_ms, event_count == 0));
        }
    }
    snapshots.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    if snapshots.is_empty() {
        return Ok(());
    }
    let mut keep = BTreeSet::new();
    let total = snapshots.len();
    let retain = retain.max(1).min(total);
    for index in total.saturating_sub(retain)..total {
        keep.insert(index);
    }
    if let Some(index) = snapshots
        .iter()
        .enumerate()
        .filter(|(_, (_, _, empty))| !*empty)
        .max_by_key(|(_, (_, completed_at_ms, _))| *completed_at_ms)
        .map(|(index, _)| index)
    {
        keep.insert(index);
    }
    let mut removed = false;
    for (index, (path, _, _)) in snapshots.into_iter().enumerate() {
        if !keep.contains(&index) && fs::remove_file(&path).is_ok() {
            removed = true;
        }
    }
    if removed {
        let _ = fs::File::open(directory).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

fn calendar_directory(config: &Config, calendar_id: &str) -> PathBuf {
    if calendar_id == config.calendar_id {
        config.backup_directory()
    } else {
        config
            .backup_directory()
            .join("calendars")
            .join(calendar_id)
    }
}

async fn read_all_upcoming(
    calendar: &impl Calendar,
    calendar_id: &str,
    lower_ms: i64,
) -> Result<BTreeMap<String, Event>> {
    let mut events = BTreeMap::new();
    let mut token: Option<String> = None;
    let mut seen_tokens = BTreeSet::new();
    let mut pages = 0usize;
    loop {
        let page = calendar
            .list_upcoming(calendar_id, lower_ms, token.as_deref())
            .await?;
        pages += 1;
        if pages > 10_000 {
            return Err("backup_pagination_limit".into());
        }
        for event in page.items {
            if event.status == "cancelled" {
                continue;
            }
            let value =
                serde_json::to_value(&event).map_err(|_| "backup_event_serialize_failed")?;
            // Google's timeMin filters by event END. Fixtures may ignore the
            // bound, so apply the same relevance rule here: keep ongoing and
            // future events, never historical ones.
            let relevant = match value.get("end").and_then(parse_event_time_ms) {
                Some(end) => end > lower_ms,
                None => event_start_ms(&value).is_some_and(|start| start >= lower_ms),
            };
            if !relevant {
                continue;
            }
            if let Some(prior) = events.get(&event.id) {
                let prior =
                    serde_json::to_value(prior).map_err(|_| "backup_event_serialize_failed")?;
                let current =
                    serde_json::to_value(&event).map_err(|_| "backup_event_serialize_failed")?;
                if prior != current {
                    return Err("backup_duplicate_event_id_conflict".into());
                }
                continue;
            }
            events.insert(event.id.clone(), event);
        }
        token = page.next_page_token;
        match &token {
            None => break,
            Some(value)
                if value.is_empty()
                    || !seen_tokens.insert(value.clone())
                    || seen_tokens.len() > 10_000 =>
            {
                return Err("backup_invalid_pagination".into());
            }
            _ => {}
        }
    }
    Ok(events)
}

async fn sync_inner(
    calendar: &impl Calendar,
    config: &Config,
    calendar_id: &str,
    now_ms: i64,
) -> Result<SyncSummary> {
    if !config.is_configured_calendar(calendar_id) {
        return Err("backup_calendar_not_configured".into());
    }
    let directory = calendar_directory(config, calendar_id);
    ensure_backup_directory(&config.backup_directory(), true)?;
    if directory != config.backup_directory() {
        ensure_backup_directory(&config.backup_directory().join("calendars"), true)?;
    }
    ensure_backup_directory(&directory, true)?;
    let rules = calendar.access(calendar_id).await?;
    access_allowed(config, calendar_id, &rules)?;
    let upcoming = read_all_upcoming(calendar, calendar_id, now_ms).await?;
    let mut events = Vec::new();
    for (id, event) in upcoming {
        if event.status == "cancelled" {
            continue;
        }
        let value = serde_json::to_value(&event).map_err(|_| "backup_event_serialize_failed")?;
        validate_backup_event(&value)?;
        let start = event_start_ms(&value).ok_or("backup_event_start_missing")?;
        if start < now_ms {
            continue;
        }
        // Keep the map key authoritative; validate_backup_event also checked it.
        if value["id"].as_str() != Some(id.as_str()) {
            return Err("backup_event_identity_mismatch".into());
        }
        events.push(value);
    }
    let snapshot = Snapshot::build(calendar_id.to_owned(), now_ms, now_ms, events);
    let previous_count = snapshot_meta(&directory.join("latest.json"))
        .ok()
        .map(|(_, count)| count);
    let anomaly = previous_count.and_then(|previous_count| {
        if previous_count > 0 && snapshot.event_count == 0 {
            Some("calendar_backup_now_empty_previous_snapshot_retained".to_string())
        } else if previous_count >= 4 && snapshot.event_count * 2 < previous_count {
            Some(
                "calendar_backup_event_count_dropped_sharply_previous_snapshot_retained"
                    .to_string(),
            )
        } else {
            None
        }
    });
    let file_name = format!(
        "{SNAPSHOT_PREFIX}{now_ms}-{}{SNAPSHOT_SUFFIX}",
        &snapshot.sha256[..12]
    );
    let path = directory.join(&file_name);
    write_private_json(&path, &snapshot)?;
    write_private_json(&directory.join("latest.json"), &snapshot)?;
    prune_snapshots(&directory, config.backup_retain())?;
    let mut status = read_status(&directory);
    status.last_attempt_ms = Some(now_ms);
    status.last_success_ms = Some(now_ms);
    status.last_success_snapshot = Some(file_name);
    status.last_success_events = Some(snapshot.event_count);
    status.last_error = None;
    status.anomaly = anomaly.clone();
    let _ = write_private_json(&directory.join("status.json"), &status);
    Ok(SyncSummary {
        snapshot_path: path,
        event_count: snapshot.event_count,
        captured_at_ms: snapshot.captured_at_ms,
        sha256: snapshot.sha256,
        anomaly,
    })
}

pub(crate) async fn sync(
    calendar: &impl Calendar,
    config: &Config,
    calendar_id: &str,
    now_ms: i64,
) -> Result<SyncSummary> {
    match sync_inner(calendar, config, calendar_id, now_ms).await {
        Ok(summary) => Ok(summary),
        Err(error) => {
            let directory = calendar_directory(config, calendar_id);
            if ensure_backup_directory(&directory, true).is_ok() {
                let mut status = read_status(&directory);
                status.last_attempt_ms = Some(now_ms);
                status.last_error = Some(error.clone());
                let _ = write_private_json(&directory.join("status.json"), &status);
            }
            Err(error)
        }
    }
}

fn semantic_signature(event: &Value) -> Value {
    let mut fields = Map::new();
    for key in [
        "summary",
        "description",
        "location",
        "start",
        "end",
        "recurrence",
        "transparency",
        "visibility",
        "colorId",
        "reminders",
    ] {
        if let Some(value) = event.get(key)
            && !value.is_null()
        {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    let mut extended = Map::new();
    if let Some(public) = event["extendedProperties"]["public"].as_object()
        && !public.is_empty()
    {
        extended.insert("public".into(), Value::Object(public.clone()));
    }
    if let Some(private) = event["extendedProperties"]["private"].as_object() {
        let filtered: Map<String, Value> = private
            .iter()
            .filter(|(key, _)| !key.starts_with("autocal."))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !filtered.is_empty() {
            extended.insert("private".into(), Value::Object(filtered));
        }
    }
    if !extended.is_empty() {
        fields.insert("extendedProperties".into(), Value::Object(extended));
    }
    Value::Object(fields)
}

fn clean_time_value(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.retain(|_, field| !field.is_null());
    }
    value
}

fn build_insert_payload(
    raw: &Value,
    calendar_id: &str,
    backup_id: &str,
    marker: &str,
) -> Result<Value> {
    validate_backup_event(raw)?;
    let start = raw.get("start").ok_or("backup_event_missing_start")?;
    let end = raw.get("end").ok_or("backup_event_missing_end")?;
    if parse_event_time_ms(start).is_none() || parse_event_time_ms(end).is_none() {
        return Err("backup_event_start_or_end_unparseable".into());
    }
    let _ = (calendar_id, backup_id);
    let mut payload = Map::new();
    payload.insert("id".into(), json!(derived_restore_id(marker)));
    for key in [
        "summary",
        "description",
        "location",
        "start",
        "end",
        "recurrence",
        "transparency",
        "visibility",
        "colorId",
        "reminders",
    ] {
        if let Some(value) = raw.get(key)
            && !value.is_null()
        {
            let value = if key == "start" || key == "end" {
                clean_time_value(value)
            } else {
                value.clone()
            };
            payload.insert(key.to_owned(), value);
        }
    }
    let mut extended = raw
        .get("extendedProperties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut private = extended
        .get("private")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Never carry old AutoCal claim/run ownership onto a new event id: those
    // markers belong to the old instance ledger entry. Keep unrelated user
    // properties and non-execution markers such as acceptance metadata.
    for key in [
        "autocal.run_id",
        "autocal.claimant",
        "autocal.state",
        RESTORE_KEY,
    ] {
        private.remove(key);
    }
    private.insert(RESTORE_KEY.to_owned(), json!(marker));
    extended.insert("private".into(), Value::Object(private));
    payload.insert("extendedProperties".into(), Value::Object(extended));
    let payload = Value::Object(payload);
    if serde_json::to_vec(&payload).map_or(usize::MAX, |bytes| bytes.len()) > MAX_INSERT_EVENT_BYTES
    {
        return Err("backup_restore_event_too_large".into());
    }
    Ok(payload)
}

pub(crate) async fn plan_restore(
    calendar: &impl Calendar,
    config: &Config,
    calendar_id: &str,
    snapshot_path: &Path,
    snapshot: &Snapshot,
    now_ms: i64,
) -> Result<RestorePlan> {
    if !config.is_configured_calendar(calendar_id) {
        return Err("backup_calendar_not_configured".into());
    }
    snapshot.validate(Some(calendar_id))?;
    let rules = calendar.access(calendar_id).await?;
    access_allowed(config, calendar_id, &rules)?;
    let current = read_all_upcoming(calendar, calendar_id, now_ms).await?;
    let backup_ids: BTreeSet<&str> = snapshot
        .events
        .iter()
        .filter_map(|event| event["id"].as_str())
        .collect();
    let marker_to_backup: BTreeMap<String, String> = snapshot
        .events
        .iter()
        .filter_map(|event| {
            event["id"]
                .as_str()
                .map(|id| (restore_marker(&calendar_id, id), id.to_owned()))
        })
        .collect();
    let mut calendar_only = 0usize;
    let mut newer_calendar_events = 0usize;
    for (id, event) in &current {
        let marker = event.extended_properties.private.get(RESTORE_KEY);
        let accounted_by_marker = marker.is_some_and(|value| marker_to_backup.contains_key(value));
        let accounted = backup_ids.contains(id.as_str()) || accounted_by_marker;
        if !accounted {
            calendar_only += 1;
        }
        if !accounted_by_marker {
            let value = serde_json::to_value(event).map_err(|_| "backup_event_serialize_failed")?;
            if event_updated_ms(&value).is_some_and(|updated| updated > snapshot.completed_at_ms) {
                newer_calendar_events += 1;
            }
        }
    }
    let mut skipped_past_backup_events = 0usize;
    let mut future_backup_events = 0usize;
    let mut present_unchanged = 0usize;
    let mut present_modified = 0usize;
    let mut cancelled_in_calendar = 0usize;
    let mut already_restored = 0usize;
    let mut missing = Vec::new();
    for raw in &snapshot.events {
        let start = event_start_ms(raw).ok_or("backup_event_start_missing")?;
        let backup_id = raw["id"].as_str().ok_or("backup_event_id_missing")?;
        if raw["status"].as_str() == Some("cancelled") {
            continue;
        }
        if start < now_ms {
            skipped_past_backup_events += 1;
            continue;
        }
        future_backup_events += 1;
        let marker = restore_marker(&calendar_id, backup_id);
        let derived_id = derived_restore_id(&marker);
        match calendar.lookup(calendar_id, backup_id).await? {
            Some(existing) => {
                if existing.status == "cancelled" {
                    cancelled_in_calendar += 1;
                } else {
                    let existing_value = serde_json::to_value(&existing)
                        .map_err(|_| "backup_event_serialize_failed")?;
                    if semantic_signature(raw) == semantic_signature(&existing_value) {
                        present_unchanged += 1;
                    } else {
                        present_modified += 1;
                    }
                }
            }
            None => match calendar.lookup(calendar_id, &derived_id).await? {
                Some(found) => {
                    if found.extended_properties.private.get(RESTORE_KEY) == Some(&marker)
                        && found.status != "cancelled"
                    {
                        already_restored += 1;
                    } else {
                        return Err("restore_generated_id_conflict".into());
                    }
                }
                None => {
                    let payload = build_insert_payload(raw, &calendar_id, backup_id, &marker)?;
                    missing.push(MissingEvent {
                        backup_id: backup_id.to_owned(),
                        derived_id,
                        restore_marker: marker,
                        summary: raw["summary"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(200)
                            .collect(),
                        start: raw.get("start").cloned().unwrap_or(Value::Null),
                        raw: raw.clone(),
                        payload,
                    });
                }
            },
        }
    }
    let mut stale_reasons = Vec::new();
    if calendar_only > 0 {
        stale_reasons.push("calendar_has_events_outside_snapshot".into());
    }
    if newer_calendar_events > 0 {
        stale_reasons.push("calendar_has_events_updated_after_snapshot".into());
    }
    if present_modified > 0 {
        stale_reasons.push("calendar_events_differ_from_snapshot".into());
    }
    Ok(RestorePlan {
        calendar_id: calendar_id.to_owned(),
        snapshot_path: snapshot_path.to_path_buf(),
        snapshot_sha256: snapshot.sha256.clone(),
        snapshot_completed_at_ms: snapshot.completed_at_ms,
        now_ms,
        skipped_past_backup_events,
        future_backup_events,
        present_unchanged,
        present_modified,
        cancelled_in_calendar,
        already_restored,
        missing,
        calendar_only,
        newer_calendar_events,
        stale: !stale_reasons.is_empty(),
        stale_reasons,
    })
}

fn verified_restored(found: &Event, item: &MissingEvent) -> bool {
    if found.id != item.derived_id
        || found.status == "cancelled"
        || found.extended_properties.private.get(RESTORE_KEY) != Some(&item.restore_marker)
        || found.summary != item.raw["summary"].as_str().unwrap_or("")
    {
        return false;
    }
    let Ok(found_value) = serde_json::to_value(found) else {
        return false;
    };
    event_start_ms(&found_value) == event_start_ms(&item.payload)
        && found_value.get("end").and_then(parse_event_time_ms)
            == item.payload.get("end").and_then(parse_event_time_ms)
        && found.extra.get("location") == item.payload.get("location")
}

fn record_audit(
    gate: Option<&Gate>,
    operator: &str,
    action: &str,
    reason: &str,
    evidence: &str,
    at_ms: i64,
) -> Result<()> {
    if let Some(gate) = gate {
        gate.connection()
            .execute(
                "INSERT INTO operation_audit(run_id,operator,action,reason,evidence,at_ms)
                 VALUES('calendar_restore',?1,?2,?3,?4,?5)",
                params![operator, action, reason, evidence, at_ms],
            )
            .map_err(|_| "backup_restore_audit_failed")?;
    }
    Ok(())
}

pub(crate) async fn apply_restore(
    calendar: &impl Calendar,
    config: &Config,
    snapshot: &Snapshot,
    plan: &RestorePlan,
    options: &ApplyOptions,
    allow_calendar_ahead: bool,
    gate: Option<&Gate>,
) -> Result<ApplyResult> {
    if plan.stale && !allow_calendar_ahead {
        return Err("snapshot_stale_calendar_ahead_requires_explicit_confirmation".into());
    }
    if !config.is_configured_calendar(&plan.calendar_id) || plan.snapshot_sha256 != snapshot.sha256
    {
        return Err("backup_restore_plan_mismatch".into());
    }
    let calendar_id = plan.calendar_id.clone();
    let directory = calendar_directory(config, &calendar_id);
    ensure_backup_directory(&config.backup_directory(), true)?;
    if directory != config.backup_directory() {
        ensure_backup_directory(&config.backup_directory().join("calendars"), true)?;
    }
    ensure_backup_directory(&directory, true)?;
    let now_ms = plan.now_ms;
    let journal_path = directory.join("restore-journal.json");
    let mut journal_entries: Vec<Value> = Vec::new();
    let mut journal = json!({
        "calendar_id": calendar_id,
        "snapshot": plan.snapshot_path,
        "snapshot_sha256": plan.snapshot_sha256,
        "planned_missing": plan.missing.len(),
        "phase": "APPLYING",
        "started_at_ms": now_ms,
        "entries": [],
    });
    write_private_json(&journal_path, &journal)?;
    record_audit(
        gate,
        &options.operator,
        "calendar_restore_intent",
        &options.reason,
        &format!(
            "snapshot_sha256={};missing={};evidence={}",
            plan.snapshot_sha256,
            plan.missing.len(),
            options.evidence
        ),
        now_ms,
    )?;
    let mut restored = Vec::new();
    let mut failure: Option<String> = None;
    for item in &plan.missing {
        // Re-check the original id immediately before writing: if the user or
        // another process restored/created it meanwhile, Calendar still wins.
        match calendar.lookup(&calendar_id, &item.backup_id).await {
            Ok(Some(existing)) => {
                let outcome = if existing.status == "cancelled" {
                    "skipped_cancelled_in_calendar"
                } else {
                    "skipped_appeared_in_calendar"
                };
                restored.push(RestoredItem {
                    backup_id: item.backup_id.clone(),
                    restored_id: existing.id.clone(),
                    outcome: outcome.into(),
                    reason: Some("calendar_source_of_truth".into()),
                });
                continue;
            }
            Ok(None) => {}
            Err(reason) => {
                failure = Some(format!("lookup_before_insert_failed:{reason}"));
                break;
            }
        }
        match calendar.lookup(&calendar_id, &item.derived_id).await {
            Ok(Some(found))
                if found.extended_properties.private.get(RESTORE_KEY)
                    == Some(&item.restore_marker)
                    && found.status != "cancelled" =>
            {
                restored.push(RestoredItem {
                    backup_id: item.backup_id.clone(),
                    restored_id: item.derived_id.clone(),
                    outcome: "already_restored".into(),
                    reason: None,
                });
                continue;
            }
            Ok(Some(_)) => {
                failure = Some("restore_generated_id_conflict".into());
                break;
            }
            Ok(None) => {}
            Err(reason) => {
                failure = Some(format!("lookup_generated_id_failed:{reason}"));
                break;
            }
        }
        journal_entries.push(json!({
            "backup_id": item.backup_id,
            "restored_id": item.derived_id,
            "state": "INSERTING",
        }));
        if let Some(object) = journal.as_object_mut() {
            object.insert("entries".into(), Value::Array(journal_entries.clone()));
        }
        write_private_json(&journal_path, &journal)?;
        match calendar.insert(&calendar_id, &item.payload).await {
            Ok(_) => match calendar.lookup(&calendar_id, &item.derived_id).await {
                Ok(Some(found)) if verified_restored(&found, item) => {
                    restored.push(RestoredItem {
                        backup_id: item.backup_id.clone(),
                        restored_id: item.derived_id.clone(),
                        outcome: "restored".into(),
                        reason: None,
                    });
                }
                Ok(_) => {
                    let reason = "restore_insert_verification_mismatch".to_string();
                    if let Some(last) = journal_entries.last_mut() {
                        last["state"] = json!("UNVERIFIED");
                        last["reason"] = json!(reason);
                    }
                    failure = Some(reason);
                    break;
                }
                Err(error) => {
                    let reason = format!("restore_insert_verification_unavailable:{error}");
                    if let Some(last) = journal_entries.last_mut() {
                        last["state"] = json!("UNVERIFIED");
                        last["reason"] = json!(reason);
                    }
                    failure = Some(reason);
                    break;
                }
            },
            Err(PatchError::Conflict) => {
                match calendar.lookup(&calendar_id, &item.derived_id).await {
                    Ok(Some(found))
                        if found.extended_properties.private.get(RESTORE_KEY)
                            == Some(&item.restore_marker) =>
                    {
                        restored.push(RestoredItem {
                            backup_id: item.backup_id.clone(),
                            restored_id: item.derived_id.clone(),
                            outcome: "reconciled_existing_restored_event".into(),
                            reason: None,
                        });
                    }
                    _ => {
                        failure = Some("restore_insert_conflict".into());
                        break;
                    }
                }
            }
            Err(PatchError::Unknown) => {
                // Never replay the insert. GET the deterministic id to see
                // whether the lost reply actually created the event.
                match calendar.lookup(&calendar_id, &item.derived_id).await {
                    Ok(Some(found))
                        if found.extended_properties.private.get(RESTORE_KEY)
                            == Some(&item.restore_marker) =>
                    {
                        restored.push(RestoredItem {
                            backup_id: item.backup_id.clone(),
                            restored_id: item.derived_id.clone(),
                            outcome: "reconciled_after_unknown_reply".into(),
                            reason: None,
                        });
                    }
                    Ok(None) => {
                        failure = Some("restore_insert_response_unknown_event_absent".into());
                        break;
                    }
                    Ok(Some(_)) | Err(_) => {
                        failure = Some("restore_insert_response_unknown_unverified".into());
                        break;
                    }
                }
            }
            Err(PatchError::Rejected(code)) => {
                failure = Some(format!("restore_insert_rejected_http_{code}"));
                break;
            }
        }
        if let Some(last) = journal_entries.last_mut() {
            last["state"] = json!("RESTORED");
        }
        if let Some(object) = journal.as_object_mut() {
            object.insert("entries".into(), Value::Array(journal_entries.clone()));
        }
        write_private_json(&journal_path, &journal)?;
    }
    let status = if failure.is_none() {
        "COMPLETE"
    } else if restored.iter().any(|item| {
        matches!(
            item.outcome.as_str(),
            "restored" | "reconciled_existing_restored_event" | "reconciled_after_unknown_reply"
        )
    }) {
        "PARTIAL"
    } else {
        "FAILED"
    };
    let completed_ms = unix_ms().unwrap_or(now_ms);
    let receipt = json!({
        "status": status,
        "calendar_id": calendar_id,
        "snapshot": plan.snapshot_path,
        "snapshot_sha256": plan.snapshot_sha256,
        "operator": options.operator,
        "reason": options.reason,
        "evidence": options.evidence,
        "started_at_ms": now_ms,
        "completed_at_ms": completed_ms,
        "missing_before_apply": plan.missing.len(),
        "restored": restored,
        "failure": failure,
    });
    let receipt_name = format!(
        "restore-{completed_ms}-{}{}",
        &plan.snapshot_sha256[..12],
        SNAPSHOT_SUFFIX
    );
    let receipt_path = directory.join(&receipt_name);
    write_private_json(&receipt_path, &receipt)?;
    if let Some(object) = journal.as_object_mut() {
        object.insert("phase".into(), json!(status));
        object.insert("completed_at_ms".into(), json!(completed_ms));
        object.insert("receipt".into(), json!(receipt_path));
    }
    write_private_json(&journal_path, &journal)?;
    record_audit(
        gate,
        &options.operator,
        "calendar_restore_complete",
        &options.reason,
        &json!({
            "snapshot_sha256": plan.snapshot_sha256,
            "status": status,
            "restored": receipt["restored"],
            "failure": receipt["failure"],
            "receipt": receipt_path,
        })
        .to_string(),
        completed_ms,
    )?;
    Ok(ApplyResult {
        status: status.into(),
        restored,
        failure,
        receipt_path,
    })
}

pub(crate) struct ApplyOptions {
    pub operator: String,
    pub reason: String,
    pub evidence: String,
}

fn option_value<'a>(args: &'a [String], key: &str) -> Result<Option<&'a str>> {
    let positions: Vec<_> = args
        .iter()
        .enumerate()
        .filter(|(_, value)| *value == key)
        .collect();
    if positions.len() > 1 {
        return Err(format!("duplicate_{key}_option"));
    }
    match positions.first() {
        None => Ok(None),
        Some((index, _)) => args
            .get(index + 1)
            .filter(|value| !value.is_empty() && value.len() <= 4096)
            .map(|value| Some(value.as_str()))
            .ok_or_else(|| format!("missing_{key}_value")),
    }
}

fn reject_unknown_options(args: &[String], allowed: &[&str], flags: &[&str]) -> Result<()> {
    let mut index = 0usize;
    while index < args.len() {
        let argument = args[index].as_str();
        if flags.contains(&argument) {
            index += 1;
        } else if allowed.contains(&argument) {
            if args.get(index + 1).is_none() {
                return Err("backup_option_value_missing".into());
            }
            index += 2;
        } else {
            return Err("backup_unknown_option".into());
        }
    }
    Ok(())
}

fn select_snapshot(
    config: &Config,
    explicit: Option<&str>,
    calendar_id: Option<&str>,
) -> Result<(PathBuf, Snapshot, usize)> {
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        let snapshot = load_snapshot(&path, None)?;
        if !config.is_configured_calendar(&snapshot.calendar_id) {
            return Err("backup_snapshot_calendar_not_configured".into());
        }
        return Ok((path, snapshot, 0));
    }
    let calendar_id = calendar_id.unwrap_or(config.calendar_id.as_str());
    if !config.is_configured_calendar(calendar_id) {
        return Err("backup_calendar_not_configured".into());
    }
    let directory = calendar_directory(config, calendar_id);
    ensure_backup_directory(&directory, false)?;
    let snapshots = load_all_snapshots(&directory, Some(calendar_id))?;
    if snapshots.is_empty() {
        return Err("backup_snapshot_missing".into());
    }
    let latest = snapshots.last().cloned();
    if let Some((path, snapshot)) = latest
        && !snapshot.events.is_empty()
    {
        return Ok((path, snapshot, 0));
    }
    let mut skipped = 0usize;
    for (path, snapshot) in snapshots.into_iter().rev() {
        if snapshot.events.is_empty() {
            skipped += 1;
            continue;
        }
        return Ok((path, snapshot, skipped));
    }
    Err("backup_snapshot_empty".into())
}

fn status_json(config: &Config, calendar_id: &str) -> Result<Value> {
    let directory = calendar_directory(config, calendar_id);
    let status = if directory.exists() {
        ensure_backup_directory(&directory, false)?;
        read_status(&directory)
    } else {
        BackupStatus::default()
    };
    let snapshots = if directory.exists() {
        load_all_snapshots(&directory, Some(calendar_id))?
    } else {
        Vec::new()
    };
    Ok(json!({
        "calendar_id": calendar_id,
        "directory": directory,
        "retain": config.backup_retain(),
        "status": status,
        "snapshots": snapshots.iter().map(|(path, snapshot)| json!({
            "file": path.file_name().map(|name| name.to_string_lossy().to_string()),
            "path": path,
            "captured_at_ms": snapshot.captured_at_ms,
            "completed_at_ms": snapshot.completed_at_ms,
            "event_count": snapshot.event_count,
            "sha256": snapshot.sha256,
        })).collect::<Vec<_>>(),
    }))
}

fn status_all_json(config: &Config) -> Value {
    let mut calendars = Vec::new();
    for calendar_id in config.calendar_ids() {
        match status_json(config, &calendar_id) {
            Ok(value) => calendars.push(value),
            Err(error) => calendars.push(json!({
                "calendar_id": calendar_id,
                "directory": calendar_directory(config, &calendar_id),
                "error": error,
            })),
        }
    }
    json!({"calendars": calendars})
}

pub(crate) fn doctor_status(config: &Config) -> Value {
    status_all_json(config)
}

pub(crate) fn cli(args: &[String], config: &Config, ledger: &Ledger) -> Result<()> {
    match args {
        [command] if command == "status" || command == "list" => {
            println!("{}", status_all_json(config));
            Ok(())
        }
        [command, rest @ ..] if command == "sync" => {
            reject_unknown_options(rest, &["--fixture"], &[])?;
            let fixture = option_value(rest, "--fixture")?;
            let _lock = crate::supervisor::exclusive_lock(&config.state_directory)
                .map_err(|_| "stop_service_before_backup_sync")?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "backup_runtime_unavailable")?;
            let now_ms = unix_ms()?;
            let mut synced = Vec::new();
            for calendar_id in config.calendar_ids() {
                let summary = runtime.block_on(async {
                    let source =
                        crate::scheduler::Source::connect(config, fixture.map(Path::new)).await?;
                    sync(&source, config, &calendar_id, now_ms).await
                })?;
                synced.push(json!({
                    "calendar_id": calendar_id,
                    "snapshot": summary.snapshot_path,
                    "event_count": summary.event_count,
                    "captured_at_ms": summary.captured_at_ms,
                    "sha256": summary.sha256,
                    "anomaly": summary.anomaly,
                }));
            }
            println!("{}", json!({"synced": true, "calendars": synced}));
            Ok(())
        }
        [command, sub, rest @ ..] if command == "restore" && sub == "plan" => {
            reject_unknown_options(rest, &["--snapshot", "--fixture", "--calendar"], &[])?;
            let fixture = option_value(rest, "--fixture")?;
            let explicit = option_value(rest, "--snapshot")?;
            let calendar = option_value(rest, "--calendar")?;
            let (path, snapshot, skipped_empty) = select_snapshot(config, explicit, calendar)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "backup_runtime_unavailable")?;
            let now_ms = unix_ms()?;
            let plan = runtime.block_on(async {
                let source =
                    crate::scheduler::Source::connect(config, fixture.map(Path::new)).await?;
                plan_restore(
                    &source,
                    config,
                    &snapshot.calendar_id,
                    &path,
                    &snapshot,
                    now_ms,
                )
                .await
            })?;
            let mut summary = plan.summary_json();
            summary["skipped_newer_empty_snapshots"] = json!(skipped_empty);
            println!("{summary}");
            Ok(())
        }
        [command, sub, rest @ ..] if command == "restore" && sub == "apply" => {
            reject_unknown_options(
                rest,
                &[
                    "--snapshot",
                    "--fixture",
                    "--calendar",
                    "--operator",
                    "--reason",
                    "--evidence",
                    "--confirm-calendar",
                    "--confirm-missing",
                ],
                &["--allow-calendar-ahead"],
            )?;
            let fixture = option_value(rest, "--fixture")?;
            let explicit = option_value(rest, "--snapshot")?;
            let calendar = option_value(rest, "--calendar")?;
            let operator = option_value(rest, "--operator")?.ok_or("missing_--operator")?;
            let reason = option_value(rest, "--reason")?.ok_or("missing_--reason")?;
            let evidence = option_value(rest, "--evidence")?.ok_or("missing_--evidence")?;
            let confirm_calendar = option_value(rest, "--confirm-calendar")?
                .ok_or("missing_--confirm-calendar")?;
            let confirm_missing: usize = option_value(rest, "--confirm-missing")?
                .ok_or("missing_--confirm-missing")?
                .parse()
                .map_err(|_| "invalid_--confirm-missing")?;
            let allow_calendar_ahead = rest.iter().any(|item| item == "--allow-calendar-ahead");
            let _lock = crate::supervisor::exclusive_lock(&config.state_directory)
                .map_err(|_| "stop_service_before_backup_restore")?;
            let (path, snapshot, skipped_empty) = select_snapshot(config, explicit, calendar)?;
            if confirm_calendar != snapshot.calendar_id {
                return Err("restore_confirmation_calendar_mismatch".into());
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "backup_runtime_unavailable")?;
            let now_ms = unix_ms()?;
            let (source, plan) = runtime
                .block_on(async {
                    let source =
                        crate::scheduler::Source::connect(config, fixture.map(Path::new)).await?;
                    let plan = plan_restore(
                        &source,
                        config,
                        &snapshot.calendar_id,
                        &path,
                        &snapshot,
                        now_ms,
                    )
                    .await?;
                    Ok::<_, String>((source, plan))
                })?;
            if plan.stale && !allow_calendar_ahead {
                return Err("snapshot_stale_calendar_ahead_requires_explicit_confirmation".into());
            }
            if plan.missing.len() != confirm_missing {
                return Err(format!(
                    "confirm_missing_mismatch_expected_{}",
                    plan.missing.len()
                ));
            }
            let options = ApplyOptions {
                operator: operator.to_owned(),
                reason: reason.to_owned(),
                evidence: evidence.to_owned(),
            };
            let result = runtime.block_on(apply_restore(
                &source,
                config,
                &snapshot,
                &plan,
                &options,
                allow_calendar_ahead,
                Some(&ledger.gate),
            ))?;
            let mut summary = result.summary_json(&plan);
            summary["skipped_newer_empty_snapshots"] = json!(skipped_empty);
            println!("{summary}");
            if result.status == "COMPLETE" {
                Ok(())
            } else {
                Err("backup_restore_incomplete".into())
            }
        }
        _ => Err("Usage: autocal backup status|list --config FILE; backup sync --config FILE [--fixture DIR]; backup restore plan [--calendar ID] [--snapshot FILE] --config FILE [--fixture DIR]; backup restore apply [--calendar ID] [--snapshot FILE] --operator O --reason R --evidence E --confirm-calendar ID --confirm-missing N [--allow-calendar-ahead] --config FILE".into()),
    }
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
