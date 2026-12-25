use crate::calendar::{AccessRule, Attachment, Calendar, Event, GoogleCalendar, Page, PatchError};
use crate::config::{Config, Result};
use crate::discovery::{Ledger, claim_candidates, discover};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Serialize, Deserialize)]
struct Fixture {
    events: Vec<Event>,
    access: Vec<AccessRule>,
}

pub(crate) enum Source {
    Google(Box<GoogleCalendar>),
    Fixture(PathBuf),
    Unavailable,
}

impl Source {
    pub(crate) async fn download_attachment(
        &self,
        attachment: &Attachment,
        destination: &Path,
    ) -> Result<u64> {
        match self {
            Self::Google(client) => client.download_attachment(attachment, destination).await,
            Self::Fixture(_) => Err("attachment_download_unsupported_synthetic".into()),
            Self::Unavailable => Err("calendar_credentials_unavailable".into()),
        }
    }

    pub(crate) async fn connect(config: &Config, fixture: Option<&Path>) -> Result<Self> {
        match fixture {
            Some(path) => Ok(Self::Fixture(path.join("calendar.json"))),
            None => Ok(Self::Google(Box::new(GoogleCalendar::new(
                config
                    .oauth
                    .as_ref()
                    .ok_or("oauth_configuration_required")?
                    .access_token()
                    .await?,
            )?))),
        }
    }
}

fn load(path: &Path) -> Result<Fixture> {
    let bytes = crate::config::private_file(path)?;
    serde_json::from_slice(&bytes).map_err(|_| "synthetic_calendar_invalid".into())
}

impl Calendar for Source {
    async fn access(&self, calendar: &str) -> Result<Vec<AccessRule>> {
        match self {
            Self::Unavailable => Err("calendar_credentials_unavailable".into()),
            Self::Google(client) => client.access(calendar).await,
            Self::Fixture(path) => Ok(load(path)?.access),
        }
    }
    async fn list(
        &self,
        calendar: &str,
        lower: i64,
        upper: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        match self {
            Self::Unavailable => Err("calendar_credentials_unavailable".into()),
            Self::Google(client) => client.list(calendar, lower, upper, page).await,
            Self::Fixture(path) => Ok(Page {
                items: load(path)?.events,
                next_page_token: None,
            }),
        }
    }
    async fn get(&self, calendar: &str, id: &str) -> Result<Event> {
        match self {
            Self::Unavailable => Err("calendar_credentials_unavailable".into()),
            Self::Google(client) => client.get(calendar, id).await,
            Self::Fixture(path) => load(path)?
                .events
                .into_iter()
                .find(|e| e.id == id)
                .ok_or("synthetic_event_missing".into()),
        }
    }
    async fn claim(
        &self,
        calendar: &str,
        event: &Event,
        properties: BTreeMap<String, String>,
        description: &str,
    ) -> std::result::Result<(), PatchError> {
        match self {
            Self::Unavailable => Err(PatchError::Rejected(503)),
            Self::Google(client) => client.claim(calendar, event, properties, description).await,
            Self::Fixture(path) => fixture_patch(path, event, Some(description), properties, None),
        }
    }
    async fn result(
        &self,
        calendar: &str,
        event: &Event,
        description: &str,
        properties: BTreeMap<String, String>,
        end: Option<Value>,
    ) -> std::result::Result<(), PatchError> {
        match self {
            Self::Unavailable => Err(PatchError::Rejected(503)),
            Self::Google(client) => {
                client
                    .result(calendar, event, description, properties, end)
                    .await
            }
            Self::Fixture(path) => fixture_patch(path, event, Some(description), properties, end),
        }
    }
    async fn list_upcoming(
        &self,
        calendar: &str,
        lower_ms: i64,
        page: Option<&str>,
    ) -> Result<Page> {
        match self {
            Self::Unavailable => Err("calendar_credentials_unavailable".into()),
            Self::Google(client) => client.list_upcoming_raw(calendar, lower_ms, page).await,
            Self::Fixture(path) => Ok(Page {
                items: load(path)?.events,
                next_page_token: None,
            }),
        }
    }
    async fn lookup(&self, calendar: &str, id: &str) -> Result<Option<Event>> {
        match self {
            Self::Unavailable => Err("calendar_credentials_unavailable".into()),
            Self::Google(client) => client.lookup_raw(calendar, id).await,
            Self::Fixture(path) => Ok(load(path)?.events.into_iter().find(|event| event.id == id)),
        }
    }
    async fn insert(
        &self,
        calendar: &str,
        event: &Value,
    ) -> std::result::Result<Event, PatchError> {
        match self {
            Self::Unavailable => Err(PatchError::Rejected(503)),
            Self::Google(client) => client.insert_event(calendar, event).await,
            Self::Fixture(path) => {
                let mut fixture = load(path).map_err(|_| PatchError::Unknown)?;
                let id = event["id"].as_str().ok_or(PatchError::Rejected(400))?;
                if fixture.events.iter().any(|existing| existing.id == id) {
                    return Err(PatchError::Conflict);
                }
                let mut object = event
                    .as_object()
                    .cloned()
                    .ok_or(PatchError::Rejected(400))?;
                object.insert("etag".into(), json!("\"fixture-v1\""));
                object.insert("status".into(), json!("confirmed"));
                let created: Event = serde_json::from_value(Value::Object(object))
                    .map_err(|_| PatchError::Rejected(400))?;
                fixture.events.push(created.clone());
                crate::auth::durable_json(path, &fixture).map_err(|_| PatchError::Unknown)?;
                Ok(created)
            }
        }
    }
}

fn fixture_patch(
    path: &Path,
    event: &Event,
    description: Option<&str>,
    properties: BTreeMap<String, String>,
    end: Option<Value>,
) -> std::result::Result<(), PatchError> {
    let mut fixture = load(path).map_err(|_| PatchError::Unknown)?;
    let current = fixture
        .events
        .iter_mut()
        .find(|e| e.id == event.id)
        .ok_or(PatchError::Rejected(404))?;
    if current.etag != event.etag {
        return Err(PatchError::Conflict);
    }
    current.extended_properties.private = properties;
    if let Some(text) = description {
        current.description = text.into();
    }
    if let Some(end) = end {
        current.extra.insert("end".into(), end);
    }
    current.etag.push('x');
    crate::auth::durable_json(path, &fixture).map_err(|_| PatchError::Unknown)
}

type BackupRoundResult = Vec<(
    String,
    std::result::Result<crate::backup::SyncSummary, String>,
)>;

/// Run calendar backups on a dedicated OS thread so blocking external-volume
/// I/O (macOS TCC prompts, unmounted disks) never stalls the scheduler's
/// single-threaded runtime.
fn spawn_backup_round(
    config: Config,
    fixture: Option<PathBuf>,
    now_ms: i64,
) -> std::io::Result<std::thread::JoinHandle<BackupRoundResult>> {
    std::thread::Builder::new()
        .name("autocal-calendar-backup".into())
        .spawn(move || {
            let calendars = config.calendar_ids();
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => {
                    return calendars
                        .into_iter()
                        .map(|calendar_id| (calendar_id, Err("backup_runtime_unavailable".into())))
                        .collect();
                }
            };
            let source = match runtime.block_on(Source::connect(&config, fixture.as_deref())) {
                Ok(source) => source,
                Err(reason) => {
                    return calendars
                        .into_iter()
                        .map(|calendar_id| (calendar_id, Err(reason.clone())))
                        .collect();
                }
            };
            calendars
                .into_iter()
                .map(|calendar_id| {
                    let result = runtime.block_on(crate::backup::sync(
                        &source,
                        &config,
                        &calendar_id,
                        now_ms,
                    ));
                    (calendar_id, result)
                })
                .collect()
        })
}

pub(crate) fn worker(
    config: Config,
    fixture: Option<PathBuf>,
    stopping: Arc<AtomicBool>,
    clock_gate: Arc<std::sync::Mutex<crate::gate::Gate>>,
) -> Result<()> {
    let ledger = Ledger::open(&config)?;
    ledger.bind_transport(if fixture.is_some() {
        "synthetic-service-v1"
    } else {
        "google-calendar-v3"
    })?;
    crate::outbox::initialize(&ledger.gate)?;
    crate::outbox::recover(&ledger.gate)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "scheduler_runtime_failed")?;
    runtime.block_on(async {
        let clock_now = || -> Result<i64> {
            let gate = clock_gate
                .lock()
                .map_err(|_| "scheduler_clock_lock_failed")?;
            let sample = crate::clock::sample().map_err(|_| "scheduler_clock_unavailable")?;
            if !gate
                .observe_time(&sample)
                .map_err(|_| "scheduler_clock_storage_failed")?
            {
                return Err("clock_fault_new_claims_paused".into());
            }
            Ok(sample.wall_ms)
        };
        let mut next_scan = 0;
        let mut next_backup = 0;
        let mut clock_fault_alerted = false;
        let mut source_fault_alerted = false;
        let mut backup_fault_alerted = false;
        let mut backup_round: Option<std::thread::JoinHandle<BackupRoundResult>> = None;
        let mut backup_blocked_logged = false;
        while !stopping.load(Ordering::Relaxed) {
            let tick = async {
                let wall = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| "delivery_clock_unavailable")?
                    .as_millis();
                let now = i64::try_from(wall).map_err(|_| "delivery_clock_overflow")?;
                if backup_round
                    .as_ref()
                    .is_some_and(|handle| handle.is_finished())
                {
                    let joined = backup_round.take().map(|handle| handle.join());
                    backup_blocked_logged = false;
                    let results = match joined {
                        Some(Ok(results)) => results,
                        _ => config
                            .calendar_ids()
                            .into_iter()
                            .map(|calendar_id| {
                                (calendar_id, Err("backup_worker_panicked".into()))
                            })
                            .collect(),
                    };
                    let mut backup_failed: Option<String> = None;
                    for (calendar_id, result) in results {
                        match result {
                            Ok(summary) => {
                                if let Some(anomaly) = &summary.anomaly {
                                    crate::ops::log_detail(
                                        &config,
                                        "calendar_backup_anomaly",
                                        &format!("{calendar_id}:{anomaly}"),
                                    );
                                }
                            }
                            Err(reason) => {
                                crate::ops::log_detail(
                                    &config,
                                    "calendar_backup_failed_per_calendar",
                                    &format!("{calendar_id}:{reason}"),
                                );
                                if backup_failed.is_none() {
                                    backup_failed = Some(reason);
                                }
                            }
                        }
                    }
                    if let Some(reason) = backup_failed {
                        if !backup_fault_alerted {
                            backup_fault_alerted = true;
                            crate::ops::log_detail(&config, "calendar_backup_failed", &reason);
                        }
                    } else {
                        if backup_fault_alerted {
                            crate::ops::log(&config, "calendar_backup_recovered");
                        }
                        backup_fault_alerted = false;
                    }
                }
                let source = match Source::connect(&config, fixture.as_deref()).await {
                    Ok(source) => {
                        if source_fault_alerted {
                            crate::ops::log(&config, "calendar_source_recovered");
                        }
                        source_fault_alerted = false;
                        source
                    }
                    Err(reason) => {
                        if !source_fault_alerted {
                            source_fault_alerted = true;
                            crate::ops::log_detail(
                                &config,
                                "calendar_claims_paused_source",
                                &reason,
                            );
                            let alert = format!(
                                "AutoCal: calendar discovery and claims are paused ({reason}).\nEvery calendar task will be skipped until the calendar credentials are fixed. Run:\nautocal auth status <config>\nautocal auth refresh <config>\nIf refresh fails, run autocal auth login <config>."
                            );
                            if crate::outbox::alert(&ledger.gate, &alert).is_err() {
                                crate::ops::log(&config, "operational_alert_not_queued");
                            }
                        }
                        Source::Unavailable
                    }
                };
                let clock = clock_now();
                // A latched clock fault blocks the scan below, so surface it once per service
                // start instead of skipping every scan interval silently.
                if let Err(reason) = &clock {
                    if !clock_fault_alerted {
                        clock_fault_alerted = true;
                        crate::ops::log_detail(&config, "calendar_claims_paused_clock", reason);
                        let alert = format!(
                            "AutoCal: calendar discovery and claims are paused ({reason}).\nEvery calendar task will be skipped until a clock fault is resolved. Stop the service, then run:\nautocal clock resolve --operator <name> --reason <reason> --evidence <evidence> --confirm-idle all-owned-executors-stopped --confirm-reanchor clock --config <config>"
                        );
                        if crate::outbox::alert(&ledger.gate, &alert).is_err() {
                            crate::ops::log(&config, "operational_alert_not_queued");
                        }
                    }
                } else {
                    clock_fault_alerted = false;
                }
                if now >= next_scan
                    && !matches!(source, Source::Unavailable)
                    && clock.is_ok()
                {
                    let mut scan_failed = false;
                    for calendar_id in config.calendar_ids() {
                        let scan = async {
                            discover(&source, &calendar_id, &config, &ledger, now).await?;
                            claim_candidates(
                                &source,
                                &calendar_id,
                                &config,
                                &ledger,
                                || clock_now(),
                            )
                            .await
                        }
                        .await;
                        if let Err(reason) = scan {
                            scan_failed = true;
                            crate::ops::log_detail(
                                &config,
                                "calendar_discovery_or_claim_failed_per_calendar",
                                &format!("{calendar_id}:{reason}"),
                            );
                        }
                    }
                    if scan_failed {
                        crate::ops::log(
                            &config,
                            "calendar_discovery_or_claim_paused_delivery_independent",
                        );
                    }
                    next_scan = now
                        + config
                            .service
                            .as_ref()
                            .ok_or("service_required")?
                            .scan_seconds as i64
                            * 1000;
                }
                if now >= next_backup && !matches!(source, Source::Unavailable) {
                    if backup_round.is_some() {
                        // A previous backup worker is still blocked (for example on a
                        // macOS TCC removable-volume prompt). Never join or await it from
                        // the scheduler loop: keep scanning, claiming and delivering while
                        // the isolated worker remains stuck, and skip overlapping rounds.
                        if !backup_blocked_logged {
                            backup_blocked_logged = true;
                            crate::ops::log(
                                &config,
                                "calendar_backup_still_blocked_scheduler_continues",
                            );
                        }
                    } else {
                        match spawn_backup_round(config.clone(), fixture.clone(), now) {
                            Ok(handle) => backup_round = Some(handle),
                            Err(_) => {
                                if !backup_fault_alerted {
                                    backup_fault_alerted = true;
                                    crate::ops::log_detail(
                                        &config,
                                        "calendar_backup_failed",
                                        "backup_worker_spawn_failed",
                                    );
                                }
                            }
                        }
                    }
                    next_backup = now.saturating_add(config.backup_interval_ms());
                }
                finalize_unexecuted(&ledger, &config, now)?;
                recover_completed(&ledger, &config, now)?;
                let synthetic = fixture.as_ref().map(|p| p.join("telegram"));
                crate::outbox::drain(&ledger.gate, &config, &source, now, synthetic.as_deref())
                    .await?;
                let progress_ms = config
                    .service
                    .as_ref()
                    .ok_or("service_required")?
                    .progress_seconds as i64
                    * 1000;
                crate::outbox::progress(&ledger.gate, &config, &source, now, progress_ms)
                    .await?;
                Ok::<_, String>(())
            }
            .await;
            if let Err(error) = tick {
                eprintln!("AutoCal scheduling/delivery paused: {error}");
                crate::ops::log(&config, "scheduling_or_delivery_paused");
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        Ok(())
    })
}

fn finalize_unexecuted(ledger: &Ledger, config: &Config, now: i64) -> Result<()> {
    let rows=ledger.gate.connection().prepare(
        "SELECT calendar_id,event_id,phase,reason FROM event_instances WHERE phase IN ('REJECTED','MISSED','CANCELLED','BLOCKED','NEEDS_REVIEW')
         AND NOT EXISTS(SELECT 1 FROM scheduled_runs s WHERE s.run_id=event_instances.run_id)")
        .map_err(|_|"unexecuted_query_failed")?
        .query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))
        .map_err(|_|"unexecuted_query_failed")?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|"unexecuted_query_failed")?;
    for (calendar_id, event, phase, reason) in rows {
        let tx = ledger
            .gate
            .connection()
            .unchecked_transaction()
            .map_err(|_| "unexecuted_transaction_failed")?;
        tx.execute("UPDATE event_instances SET run_id=coalesce(run_id,lower(hex(randomblob(16)))) WHERE calendar_id=?1 AND event_id=?2",
            rusqlite::params![calendar_id,event]).map_err(|_|"unexecuted_identity_failed")?;
        let run: String = tx
            .query_row(
                "SELECT run_id FROM event_instances WHERE calendar_id=?1 AND event_id=?2",
                rusqlite::params![calendar_id, event],
                |r| r.get(0),
            )
            .map_err(|_| "unexecuted_identity_failed")?;
        tx.execute(
            "INSERT INTO scheduled_runs(run_id,created_ms,updated_ms) VALUES(?1,?2,?2)",
            rusqlite::params![run, now],
        )
        .map_err(|_| "unexecuted_run_failed")?;
        tx.commit().map_err(|_| "unexecuted_commit_failed")?;
        crate::outbox::finish(
            &ledger.gate,
            config,
            &run,
            &json!({
                "run_id":run,"status":phase,"reason":reason,"session_id":null,"project":"unavailable",
                "stop_verified":true,"checks":[],"artifacts":[],"git":null
            }),
            now,
        )?;
    }
    Ok(())
}

fn recover_completed(ledger: &Ledger, config: &Config, now: i64) -> Result<()> {
    let rows=ledger.gate.connection().prepare(
        "SELECT s.run_id,s.evidence,c.session,c.project FROM scheduled_runs s JOIN completed_runs c ON c.run_id=s.run_id WHERE s.result IS NULL")
        .map_err(|_|"completed_query_failed")?.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))
        .map_err(|_|"completed_query_failed")?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|"completed_query_failed")?;
    for (run, evidence, session, project) in rows {
        let evidence: serde_json::Value =
            serde_json::from_str(&evidence).map_err(|_| "completed_evidence_invalid")?;
        let mut result = evidence["pending_result"].clone();
        if result.is_null() {
            result = json!({"run_id":run,"status":"UNVERIFIED","reason":"stopped_after_restart_missing_result_evidence",
                "session_id":if session.is_empty(){Value::Null}else{json!(session)},"project":project,"checks":[],"artifacts":[]});
        }
        result["stop_verified"] = json!(true);
        crate::outbox::finish(&ledger.gate, config, &run, &result, now)?;
    }
    Ok(())
}
