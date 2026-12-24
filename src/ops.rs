use crate::calendar::Calendar;
use crate::config::{Config, Result};
use crate::discovery::Ledger;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

fn time() -> Result<i64> {
    crate::clock::sample()
        .map(|s| s.wall_ms)
        .map_err(|_| "clock_unavailable".into())
}

/// Refuse new execution well before the filesystem reaches saturation; SQLite
/// writes, workspace copies and the executor all need headroom.
pub(crate) const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Automatic best-effort cleanup watermarks for the running service.
pub(crate) const DISK_CLEANUP_LOW_WATER_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub(crate) const DISK_CLEANUP_TARGET_BYTES: u64 = 12 * 1024 * 1024 * 1024;
pub(crate) const EMERGENCY_WORKSPACE_AGE_MS: i64 = 24 * 60 * 60 * 1000;
pub(crate) const STALE_TMP_AGE_MS: i64 = 3 * 24 * 60 * 60 * 1000;
pub(crate) const STALE_CACHE_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const DISK_CLEANUP_MAX_TREE_DELETES: usize = 5_000;

fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0_u64;
    for entry in entries.flatten() {
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            total = total.saturating_add(directory_size(&entry.path()));
        } else {
            total = total.saturating_add(metadata.len());
        }
    }
    total
}

/// Remove one run's private intermediate directory only when it is a real
/// directory with a valid 32-hex run id; symlinks are refused.
pub(crate) fn remove_run_tree(root: &Path, run: &str) -> std::result::Result<u64, String> {
    if run.len() != 32 || !run.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid_cleanup_run_id".into());
    }
    let path = root.join(run);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err("cleanup_symlink_refused".into());
            }
            let bytes = directory_size(&path);
            std::fs::remove_dir_all(&path).map_err(|_| "cleanup_remove_failed".to_owned())?;
            Ok(bytes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(_) => Err("cleanup_metadata_failed".into()),
    }
}

/// Delete regular files/symlinks under `root` older than `before_ms`, then
/// prune empty subdirectories. Never follows symlinked directories or removes
/// `root`. Bounded by `max_deletes` entries per call.
pub(crate) fn purge_stale_tree(root: &Path, before_ms: i64, max_deletes: usize) -> (u64, usize) {
    let Ok(root_metadata) = std::fs::symlink_metadata(root) else {
        return (0, 0);
    };
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return (0, 0);
    }
    let before = std::time::UNIX_EPOCH
        + std::time::Duration::from_millis(u64::try_from(before_ms).unwrap_or(0));
    let mut bytes = 0_u64;
    let mut deleted = 0_usize;

    fn walk(
        directory: &Path,
        before: std::time::SystemTime,
        max_deletes: usize,
        bytes: &mut u64,
        deleted: &mut usize,
    ) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            if *deleted >= max_deletes {
                return;
            }
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                walk(&path, before, max_deletes, bytes, deleted);
                let _ = std::fs::remove_dir(&path);
            } else {
                let old = metadata
                    .modified()
                    .ok()
                    .is_some_and(|modified| modified < before);
                if old && std::fs::remove_file(&path).is_ok() {
                    *deleted += 1;
                    *bytes = bytes.saturating_add(metadata.len());
                }
            }
        }
    }

    walk(root, before, max_deletes, &mut bytes, &mut deleted);
    (bytes, deleted)
}

pub(crate) fn free_space(path: &Path) -> Result<u64> {
    let stats = rustix::fs::statvfs(path).map_err(|_| "disk_space_unavailable")?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let position = args
        .iter()
        .position(|v| v == "--config")
        .ok_or("operations_require_--config")?;
    let path = args.get(position + 1).ok_or("config_path_missing")?;
    let config = Config::load(Path::new(path))?;
    let mut args = args.to_vec();
    args.drain(position..position + 2);
    if args.first().is_some_and(|a| a == "doctor") {
        return doctor(&config);
    }
    if let [command, directory] = args.as_slice()
        && command == "install"
    {
        return install(&config, Path::new(path), Path::new(directory));
    }
    let ledger = Ledger::open(&config)?;
    crate::outbox::initialize(&ledger.gate)?;
    match args.as_slice() {
        [backup, rest @ ..] if backup == "backup" => crate::backup::cli(rest, &config, &ledger),
        [outbox,retry,id,rest @ ..] if outbox=="outbox" && retry=="retry"=>{
            let operator=option(rest,"--operator")?;
            let reason=option(rest,"--reason")?;
            let channel=option(rest,"--channel")?;
            let part:i64=option(rest,"--part")?.parse().map_err(|_|"invalid_delivery_part")?;
            if !matches!(channel,"calendar"|"telegram") || part<0
                || option(rest,"--confirm-run")?!=id || option(rest,"--accept-duplicate-risk")?!=id {
                return Err("delivery_retry_requires_part_and_two_confirmations".into());
            }
            let _lock=crate::supervisor::exclusive_lock(&config.state_directory).map_err(|_|"stop_service_before_delivery_retry")?;
            let tx=ledger.gate.connection().unchecked_transaction().map_err(|_|"delivery_retry_transaction_failed")?;
            let changed=tx.execute("UPDATE delivery_outbox SET phase='PENDING',attempts=0,next_ms=0,receipt='operator_authorized_possible_duplicate' WHERE run_id=?1 AND channel=?2 AND part=?3 AND phase IN ('FAILED','UNKNOWN')",
                params![id,channel,part]).map_err(|_|"delivery_retry_failed")?;
            if changed!=1 {return Err("only_failed_or_unknown_delivery_parts_can_be_retried".into());}
            tx.execute("INSERT INTO operation_audit(run_id,operator,action,reason,evidence,at_ms) VALUES(?1,?2,'delivery_retry',?3,?4,?5)",
                params![id,operator,reason,format!("{channel}:{part}:duplicate_risk_explicitly_accepted"),time()?]).map_err(|_|"delivery_retry_audit_failed")?;
            tx.commit().map_err(|_|"delivery_retry_commit_failed")?;
            println!("{}",json!({"run_id":id,"channel":channel,"part":part,"delivery_queued":true,"execution_retried":false}));
            Ok(())
        }
        [clock,resolve,rest @ ..] if clock=="clock" && resolve=="resolve"=>{
            let operator=option(rest,"--operator")?;
            let reason=option(rest,"--reason")?;
            let evidence=option(rest,"--evidence")?;
            if option(rest,"--confirm-idle")?!="all-owned-executors-stopped"
                || option(rest,"--confirm-reanchor")?!="clock" {return Err("clock_resolution_requires_two_confirmations".into());}
            let _lock=crate::supervisor::exclusive_lock(&config.state_directory).map_err(|_|"stop_service_before_clock_resolution")?;
            let first=crate::clock::sample().map_err(|_|"clock_sample_failed")?;
            std::thread::sleep(std::time::Duration::from_millis(250));
            let second=crate::clock::sample().map_err(|_|"clock_sample_failed")?;
            if first.boot_id!=second.boot_id || second.continuous_ms<first.continuous_ms
                || ((second.wall_ms-first.wall_ms)-(second.continuous_ms-first.continuous_ms)).abs()>2000 {
                return Err("clock_not_stable".into());
            }
            let tx=ledger.gate.connection().unchecked_transaction().map_err(|_|"clock_resolution_transaction_failed")?;
            let busy:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM repository_leases) OR EXISTS(SELECT 1 FROM coordinator_runs) OR EXISTS(SELECT 1 FROM supervisor_generations WHERE phase!='STOPPED')",[],|r|r.get(0))
                .map_err(|_|"clock_resolution_gate_failed")?;
            if busy{return Err("clock_reanchor_requires_all_owned_generations_verified_stopped".into());}
            tx.execute("INSERT INTO coordinator_clock(id,high_water_ms,faulted) VALUES(1,?1,0) ON CONFLICT(id) DO UPDATE SET high_water_ms=excluded.high_water_ms,faulted=0",
                [second.wall_ms]).map_err(|_|"clock_resolution_failed")?;
            tx.execute("INSERT INTO elapsed_clock VALUES(1,?1,?2,?3) ON CONFLICT(id) DO UPDATE SET boot_id=excluded.boot_id,wall_ms=excluded.wall_ms,continuous_ms=excluded.continuous_ms",
                params![second.boot_id,second.wall_ms,second.continuous_ms]).map_err(|_|"clock_anchor_failed")?;
            tx.execute("INSERT INTO operation_audit(run_id,operator,action,reason,evidence,at_ms) VALUES('clock',?1,'reanchor',?2,?3,?4)",
                params![operator,reason,evidence,second.wall_ms]).map_err(|_|"clock_audit_failed")?;
            tx.commit().map_err(|_|"clock_resolution_commit_failed")?;
            println!("{}",json!({"clock_reanchored":true,"repository_leases_released":0}));Ok(())
        }
        [command] if command=="cleanup"=>cleanup(&config,&ledger),
        [runs,list] if runs=="runs" && list=="list"=>{
            let now=time()?;
            let rows=ledger.gate.connection().prepare(
                "SELECT e.run_id,e.event_id,e.phase,e.reason,s.session,s.updated_ms FROM event_instances e
                 LEFT JOIN scheduled_runs s ON s.run_id=e.run_id ORDER BY e.rowid DESC LIMIT 200")
                .map_err(|_|"runs_query_failed")?.query_map([],|r|{
                    let phase:String=r.get(2)?;
                    let updated_ms:Option<i64>=r.get(5)?;
                    let age_ms=updated_ms.map(|ms|now.saturating_sub(ms));
                    let stalled=age_ms.is_some_and(|age|crate::coordinator::execution::stalled_phase(&phase,age));
                    Ok(json!({
                        "run_id":r.get::<_,Option<String>>(0)?,"event_id":r.get::<_,String>(1)?,
                        "phase":phase,"reason":r.get::<_,String>(3)?,
                        "session_id":r.get::<_,Option<String>>(4)?,"updated_ms":updated_ms,
                        "phase_age_ms":age_ms,"stalled":stalled
                    }))
                }).map_err(|_|"runs_query_failed")?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|"runs_query_failed")?;
            println!("{}",json!({"runs":rows}));Ok(())
        }
        [runs,show,id] if runs=="runs" && show=="show"=>{
            let record=ledger.gate.connection().query_row(
                "SELECT e.event_id,e.phase,e.reason,e.snapshot,s.session,s.evidence,s.result,e.calendar_id FROM event_instances e
                 LEFT JOIN scheduled_runs s ON s.run_id=e.run_id WHERE e.run_id=?1",[id],|r|Ok(json!({
                    "event_id":r.get::<_,String>(0)?,"phase":r.get::<_,String>(1)?,"reason":r.get::<_,String>(2)?,
                    "snapshot":r.get::<_,Option<String>>(3)?,"session_id":r.get::<_,Option<String>>(4)?,
                    "evidence":r.get::<_,Option<String>>(5)?,"result":r.get::<_,Option<String>>(6)?,
                    "calendar_id":r.get::<_,String>(7)?
                 }))).optional().map_err(|_|"run_query_failed")?.ok_or("run_not_found")?;
            let mut record=record;
            // Deliberately omit user instructions and executor/password configuration from CLI summaries.
            let snapshot:Value=serde_json::from_str(record["snapshot"].as_str().unwrap_or("{}")).map_err(|_|"snapshot_invalid")?;
            record.as_object_mut().ok_or("record_invalid")?.remove("snapshot");
            record["repository"]=snapshot["verification"]["directory"].clone();
            record["project"]=snapshot["instruction"]["project"].clone();
            record["run_id"]=json!(id);
            record["rerun_of"]=json!(ledger.gate.connection().query_row(
                "SELECT old_run FROM rerun_links WHERE calendar_id=?1 AND event_id=?2",
                params![record["calendar_id"].as_str(),record["event_id"].as_str()],|r|r.get::<_,String>(0))
                .optional().map_err(|_|"rerun_link_query_failed")?);
            for key in ["evidence","result"] {
                record[key]=serde_json::from_str(record[key].as_str().unwrap_or("null")).map_err(|_|"run_evidence_invalid")?;
            }
            let deliveries=ledger.gate.connection().prepare("SELECT channel,part,phase,attempts,next_ms,receipt FROM delivery_outbox WHERE run_id=?1 ORDER BY channel,part")
                .map_err(|_|"deliveries_query_failed")?.query_map([id],|r|Ok(json!({
                    "channel":r.get::<_,String>(0)?,"part":r.get::<_,i64>(1)?,"phase":r.get::<_,String>(2)?,
                    "attempts":r.get::<_,i64>(3)?,"next_ms":r.get::<_,i64>(4)?,"receipt":r.get::<_,Option<String>>(5)?
                }))).map_err(|_|"deliveries_query_failed")?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|"deliveries_query_failed")?;
            record["deliveries"]=json!(deliveries);
            println!("{record}");Ok(())
        }
        [runs,action,id,rest @ ..] if runs=="runs" && action=="resolve"=>{
            let operator=option(rest,"--operator")?;
            let reason=option(rest,"--reason")?;
            let evidence=option(rest,"--evidence")?;
            if option(rest,"--confirm-run")?!=id || option(rest,"--confirm-stopped")?!=id {
                return Err("resolution_requires_two_matching_confirmations".into());
            }
            let _lock=crate::supervisor::exclusive_lock(&config.state_directory).map_err(|_|"stop_service_before_resolution")?;
            ledger.gate.recover().map_err(|_|"supervisor_recovery_failed")?;
            let verified:bool=ledger.gate.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM completed_runs c WHERE c.run_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM coordinator_runs r WHERE r.run_id=?1)",[id],|r|r.get(0)).map_err(|_|"stop_evidence_query_failed")?;
            if !verified {return Err("no_independent_supervisor_stop_receipt_cannot_unlock_from_operator_assertion".into());}
            audit(&ledger,id,operator,"resolve",reason,evidence)?;
            println!("{}",json!({"run_id":id,"resolved":true,"original_result_preserved":true,"stop_receipt_verified":true}));Ok(())
        }
        [runs,action,id,rest @ ..] if runs=="runs" && action=="accept"=>{
            let operator=option(rest,"--operator")?;
            let operator_reason=option(rest,"--reason")?;
            let evidence=option(rest,"--evidence")?;
            if option(rest,"--confirm-run")?!=id || option(rest,"--confirm-verified")?!=id {
                return Err("accept_requires_run_and_verification_confirmations".into());
            }
            let _lock=crate::supervisor::exclusive_lock(&config.state_directory).map_err(|_|"stop_service_before_accept")?;
            ledger.gate.recover().map_err(|_|"supervisor_recovery_failed")?;
            let stopped:bool=ledger.gate.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM completed_runs c WHERE c.run_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM coordinator_runs r WHERE r.run_id=?1)",[id],|r|r.get(0)).map_err(|_|"stop_evidence_query_failed")?;
            if !stopped {return Err("no_independent_supervisor_stop_receipt_cannot_accept".into());}
            let (result_text,run_evidence):(String,String)=ledger.gate.connection().query_row(
                "SELECT s.result,s.evidence FROM scheduled_runs s WHERE s.run_id=?1",
                [id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|_|"accepted_run_not_found")?;
            let result:Value=serde_json::from_str(&result_text).map_err(|_|"run_result_invalid")?;
            if result["status"]=="SUCCEEDED" {return Err("run_already_succeeded".into());}
            let project=result["project"].as_str().ok_or("accepted_project_unknown")?.to_owned();
            let run_evidence:Value=serde_json::from_str(&run_evidence).map_err(|_|"run_evidence_invalid")?;
            let settings=config.projects.get(&project).ok_or("accepted_project_unknown")?;
            let publish=settings.publish.as_ref().ok_or("project_has_no_publish_contract")?;
            let workspace=run_evidence["workspace"].as_str().ok_or("run_workspace_missing")?;
            let browser=run_evidence["browser_slot"].as_str().map(str::to_owned);
            let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_|"verification_runtime_failed")?;
            let scope=crate::supervisor::browser_scope(&settings.directory);
            let (publish_evidence,verify_reason)=runtime.block_on(async{
                crate::coordinator::execution::review_publish(Path::new(workspace),publish,&scope,browser.as_deref(),id).await
            });
            if let Some(reason)=verify_reason {return Err(format!("publish_verification_failed:{reason}"));}
            let verified=publish_evidence["checks"].as_array().is_some_and(|checks|{
                !checks.is_empty() && checks.iter().all(|check| check["passed"]==true)
            });
            if !verified {return Err("publish_verification_failed:no_verified_published_url".into());}
            let mut accepted=result.clone();
            accepted["status"]=json!("SUCCEEDED");
            accepted["reason"]=json!("operator_verified_publication");
            accepted["stop_verified"]=json!(true);
            accepted["publish"]=publish_evidence;
            accepted["reviewed_by"]=json!(operator);
            accepted["reviewed_at_ms"]=json!(time()?);
            let now=time()?;
            let tx=ledger.gate.connection().unchecked_transaction().map_err(|_|"accept_transaction_failed")?;
            let (calendar_id,event_id,event_json):(String,String,String)=tx.query_row(
                "SELECT calendar_id,event_id,event_json FROM event_instances WHERE run_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
                .map_err(|_|"accept_event_query_failed")?;
            accepted["task"]=json!(crate::outbox::task_name(&event_json));
            tx.execute("UPDATE scheduled_runs SET result=?2,updated_ms=?3 WHERE run_id=?1",
                params![id,accepted.to_string(),now]).map_err(|_|"accept_result_failed")?;
            tx.execute("UPDATE event_instances SET phase='SUCCEEDED',reason='operator_verified_publication' WHERE run_id=?1",
                [id]).map_err(|_|"accept_phase_failed")?;
            tx.execute("INSERT INTO operation_audit(run_id,operator,action,reason,evidence,at_ms) VALUES(?1,?2,'accept',?3,?4,?5)",
                params![id,operator,operator_reason,evidence,now]).map_err(|_|"accept_audit_failed")?;
            let next_part:i64=tx.query_row(
                "SELECT coalesce(max(part),-1)+1 FROM delivery_outbox WHERE run_id=?1 AND channel='telegram'",
                [id],|r|r.get(0)).map_err(|_|"accept_delivery_query_failed")?;
            let calendar_part:i64=tx.query_row(
                "SELECT coalesce(max(part),-1)+1 FROM delivery_outbox WHERE run_id=?1 AND channel='calendar'",
                [id],|r|r.get(0)).map_err(|_|"accept_calendar_query_failed")?;
            let text=crate::outbox::summary(&accepted);
            tx.execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,attempts,next_ms,payload) VALUES(?1,'calendar',?2,'PENDING',0,0,?3)",
                params![id,calendar_part,json!({"calendar":calendar_id,"event":event_id,"result":accepted.clone(),"summary":text.clone()}).to_string()])
                .map_err(|_|"accept_calendar_delivery_failed")?;
            tx.execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,attempts,next_ms,payload) VALUES(?1,'telegram',?2,'PENDING',0,0,?3)",
                params![id,next_part,json!({"method":"sendMessage","text":text}).to_string()]).map_err(|_|"accept_delivery_failed")?;
            tx.commit().map_err(|_|"accept_commit_failed")?;
            println!("{}",json!({"run_id":id,"accepted":true,"status":"SUCCEEDED","calendar_part":calendar_part,"telegram_part":next_part,"publish":accepted["publish"]}));Ok(())
        }
        [runs,action,id,rest @ ..] if runs=="runs" && action=="rerun"=>{
            let event_id=option(rest,"--event")?;
            let operator=option(rest,"--operator")?;
            if option(rest,"--confirm-original")?!=id || option(rest,"--confirm-event")?!=event_id {
                return Err("rerun_requires_original_and_new_event_confirmation".into());
            }
            let _lock=crate::supervisor::exclusive_lock(&config.state_directory).map_err(|_|"stop_service_before_rerun_link")?;
            let original:String=ledger.gate.connection().query_row("SELECT event_id FROM event_instances WHERE run_id=?1",[id],|r|r.get(0)).map_err(|_|"original_run_not_found")?;
            if original==event_id {return Err("rerun_requires_a_new_event_instance".into());}
            let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_|"rerun_runtime_failed")?;
            let (calendar_id,event)=runtime.block_on(async{
                let source=crate::scheduler::Source::connect(&config,None).await?;
                for calendar_id in config.calendar_ids() {
                    let Ok(event)=source.get(&calendar_id,event_id).await else {continue;};
                    crate::discovery::access_allowed(&config,&calendar_id,&source.access(&calendar_id).await?)?;
                    return Ok::<_,String>((calendar_id,event));
                }
                Err("rerun_event_not_found_in_configured_calendars".into())
            })?;
            let (instruction,_)=crate::discovery::validate(&config,&calendar_id,&event)?;
            let age=time()?.saturating_sub(instruction.start_ms);
            if age>1_800_000 || event.extended_properties.private.keys().any(|k|k.starts_with("autocal.")) {
                return Err("rerun_event_expired_or_already_claimed".into());
            }
            let tx=ledger.gate.connection().unchecked_transaction().map_err(|_|"rerun_transaction_failed")?;
            tx.execute("INSERT INTO rerun_links(old_run,calendar_id,event_id) VALUES(?1,?2,?3) ON CONFLICT(calendar_id,event_id) DO NOTHING",
                params![id,calendar_id,event_id]).map_err(|_|"rerun_link_failed")?;
            let linked:String=tx.query_row("SELECT old_run FROM rerun_links WHERE calendar_id=?1 AND event_id=?2",params![calendar_id,event_id],|r|r.get(0)).map_err(|_|"rerun_link_failed")?;
            if linked!=*id {return Err("new_event_already_linked_to_another_run".into());}
            tx.execute("INSERT INTO operation_audit(run_id,operator,action,reason,evidence,at_ms) VALUES(?1,?2,'rerun','new_event_link',?3,?4)",
                params![id,operator,event_id,time()?]).map_err(|_|"rerun_audit_failed")?;
            tx.commit().map_err(|_|"rerun_commit_failed")?;
            println!("{}",json!({"original_run":id,"new_event":event_id,"linked":true,"execution":"normal_discovery_claim_and_admission_only"}));Ok(())
        }
        _=>Err("Usage: autocal doctor|cleanup --config FILE; install OUTPUT --config FILE; runs list|show ID|resolve ID ...|rerun ID ... --config FILE".into()),
    }
}

fn option<'a>(args: &'a [String], key: &str) -> Result<&'a str> {
    let positions: Vec<_> = args
        .iter()
        .enumerate()
        .filter(|(_, value)| *value == key)
        .collect();
    if positions.len() != 1 {
        return Err(format!("exactly_one_{key}_required"));
    }
    let value = args
        .get(positions[0].0 + 1)
        .filter(|v| !v.is_empty() && v.len() <= 1024)
        .ok_or("operation_value_invalid")?;
    Ok(value)
}

fn audit(
    ledger: &Ledger,
    run: &str,
    operator: &str,
    action: &str,
    reason: &str,
    evidence: &str,
) -> Result<()> {
    ledger.gate.connection().execute("INSERT INTO operation_audit(run_id,operator,action,reason,evidence,at_ms) VALUES(?1,?2,?3,?4,?5,?6)",
        params![run,operator,action,reason,evidence,time()?]).map_err(|_|"audit_write_failed")?;
    Ok(())
}

fn doctor(config: &Config) -> Result<()> {
    let ledger = Ledger::open(config)?;
    let mut projects = Vec::new();
    for (alias, project) in &config.projects {
        let version = if let Some(executor) = &project.executor {
            std::process::Command::new(&executor.supervisor.executable)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| {
                    crate::supervisor::parse_version(&String::from_utf8_lossy(&output.stdout))
                })
        } else {
            None
        };
        projects.push(json!({"project":alias,"git_clean":crate::git::clean(&project.directory)?,
            "executor_version":version,"executor_version_ok":version.is_some(),"coordinator":ledger.gate.inspect(&project.directory).map_err(|_|"gate_inspection_failed")?}));
    }
    let free_bytes = free_space(&config.state_directory)?;
    println!(
        "{}",
        json!({"autocal_version":env!("CARGO_PKG_VERSION"),"architecture":std::env::consts::ARCH,
        "execution_mode":config.execution_mode,"configuration_valid":true,"calendar_ids":config.calendar_ids(),"projects":projects,
        "oauth":config.oauth.as_ref().map(|o|o.status().unwrap_or(json!({"configured":false}))),
        "live_release_gates":"see_deployment_receipt_Apple_Silicon_sleep_and_applicable_live_acceptance",
        "production_services_modified":false,"free_bytes":free_bytes,"disk_admission_ready":free_bytes>=MIN_FREE_BYTES,
        "calendar_backup":crate::backup::doctor_status(config)})
    );
    Ok(())
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn install(config: &Config, config_file: &Path, directory: &Path) -> Result<()> {
    if config.service.is_none() || config.oauth.is_none() {
        return Err("package_requires_complete_service_and_oauth_configuration".into());
    }
    crate::supervisor::private_directory(directory)
        .map_err(|_| "private_package_directory_required")?;
    let directory = directory
        .canonicalize()
        .map_err(|_| "package_path_invalid")?;
    let binary = directory.join("autocal");
    if binary.exists() || directory.join("com.autocal.scheduler.plist").exists() {
        return Err("package_output_exists_refuse_overwrite".into());
    }
    let source = std::env::current_exe().map_err(|_| "current_executable_unavailable")?;
    std::fs::copy(source, &binary).map_err(|_| "package_copy_failed")?;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| "package_mode_failed")?;
    std::fs::File::open(&binary)
        .and_then(|f| f.sync_all())
        .map_err(|_| "package_sync_failed")?;
    let config_file = config_file
        .canonicalize()
        .map_err(|_| "config_path_invalid")?;
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.autocal.scheduler</string><key>ProgramArguments</key><array><string>{}</string><string>serve</string><string>{}</string></array><key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>ThrottleInterval</key><integer>30</integer><key>ExitTimeOut</key><integer>90</integer><key>ProcessType</key><string>Background</string><key>WorkingDirectory</key><string>{}</string><key>StandardOutPath</key><string>{}/service.stdout.log</string><key>StandardErrorPath</key><string>{}/service.stderr.log</string></dict></plist>\n",
        xml(&binary.to_string_lossy()),
        xml(&config_file.to_string_lossy()),
        xml(&config.state_directory.to_string_lossy()),
        xml(&config.state_directory.to_string_lossy()),
        xml(&config.state_directory.to_string_lossy())
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("com.autocal.scheduler.plist"))
        .map_err(|_| "plist_create_failed")?;
    file.write_all(plist.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| "plist_write_failed")?;
    println!(
        "{}",
        json!({"package":directory,"installed_or_loaded":false,"approval_required":"launchctl_bootstrap_or_production_switch"})
    );
    Ok(())
}

fn cleanup(config: &Config, ledger: &Ledger) -> Result<()> {
    let _lock = crate::supervisor::exclusive_lock(&config.state_directory)
        .map_err(|_| "stop_service_before_cleanup")?;
    let busy: bool = ledger
        .gate
        .connection()
        .query_row("SELECT EXISTS(SELECT 1 FROM repository_leases)", [], |r| {
            r.get(0)
        })
        .map_err(|_| "cleanup_gate_query_failed")?;
    if busy {
        return Err("cleanup_refuses_unresolved_repository_leases".into());
    }
    let days = config.service.as_ref().map_or(30, |s| s.retention_days);
    let before = time()?.saturating_sub(i64::from(days) * 86_400_000);
    let runs=ledger.gate.connection().prepare(
        "SELECT run_id FROM scheduled_runs s WHERE result IS NOT NULL AND updated_ms<?1
         AND NOT EXISTS(SELECT 1 FROM delivery_outbox d WHERE d.run_id=s.run_id AND d.phase NOT IN ('DELIVERED','DISABLED','NOT_CLAIMED'))")
        .map_err(|_|"cleanup_query_failed")?.query_map([before],|r|r.get::<_,String>(0))
        .map_err(|_|"cleanup_query_failed")?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|"cleanup_query_failed")?;
    let mut count = 0;
    let mut workspaces = 0;
    for run in runs {
        if run.len() != 32 || !run.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid_cleanup_run_id".into());
        }
        let directory = config.state_directory.join("artifacts").join(&run);
        if let Ok(metadata) = std::fs::symlink_metadata(&directory) {
            if !metadata.is_dir() {
                return Err("artifact_cleanup_symlink_refused".into());
            }
            std::fs::remove_dir_all(directory).map_err(|_| "artifact_cleanup_failed")?;
            count += 1;
        }
        let workspace = config.state_directory.join("workspaces").join(&run);
        if let Ok(metadata) = std::fs::symlink_metadata(&workspace) {
            if !metadata.is_dir() {
                return Err("workspace_cleanup_symlink_refused".into());
            }
            std::fs::remove_dir_all(workspace).map_err(|_| "workspace_cleanup_failed")?;
            workspaces += 1;
        }
    }
    println!(
        "{}",
        json!({"artifact_directories_removed":count,"workspace_directories_removed":workspaces,"ledger_retained":true,"unknown_or_failed_deliveries_retained":true})
    );
    Ok(())
}

pub(crate) fn log(config: &Config, event: &str) {
    write_log(config, json!({"at_ms":time().ok(),"event":event}));
}

pub(crate) fn log_detail(config: &Config, event: &str, detail: &str) {
    write_log(
        config,
        json!({"at_ms":time().ok(),"event":event,"detail":detail}),
    );
}

fn write_log(config: &Config, record: Value) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let Ok(_guard) = LOCK.lock() else {
        return;
    };
    let result = (|| -> std::io::Result<()> {
        let path = config.state_directory.join("service.jsonl");
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            if !metadata.is_file() {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            if metadata.len() > 1024 * 1024 {
                let oldest = config.state_directory.join("service.jsonl.3");
                if oldest.exists() {
                    std::fs::remove_file(oldest)?;
                }
                for n in (1..=2).rev() {
                    let old = config.state_directory.join(format!("service.jsonl.{n}"));
                    if old.exists() {
                        std::fs::rename(
                            old,
                            config
                                .state_directory
                                .join(format!("service.jsonl.{}", n + 1)),
                        )?;
                    }
                }
                std::fs::rename(&path, config.state_directory.join("service.jsonl.1"))?;
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        writeln!(file, "{}", record)?;
        Ok(())
    })();
    if result.is_err() {
        eprintln!("AutoCal private operational log unavailable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_tree_purge_removes_only_old_files_and_refuses_symlink_runs() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("tmp");
        let nested = tree.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let old = nested.join("old.bin");
        let fresh = nested.join("fresh.bin");
        std::fs::write(&old, b"old-data").unwrap();
        std::fs::write(&fresh, b"fresh-data").unwrap();
        let now = std::time::SystemTime::now();
        let old_time = now - std::time::Duration::from_secs(10 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let before_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - 3 * 86_400_000;
        let (bytes, deleted) = purge_stale_tree(&tree, before_ms, 10);
        assert_eq!(deleted, 1);
        assert_eq!(bytes, 8);
        assert!(!old.exists());
        assert!(fresh.exists(), "fresh temp files stay");
        assert_eq!(purge_stale_tree(&tree, before_ms, 0).0, 0);

        let workspace_root = root.path().join("workspaces");
        std::fs::create_dir_all(&workspace_root).unwrap();
        let run = "a".repeat(32);
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, workspace_root.join(&run)).unwrap();
        assert_eq!(
            remove_run_tree(&workspace_root, &run),
            Err("cleanup_symlink_refused".into())
        );
        assert!(outside.join("keep").exists());
        assert_eq!(
            remove_run_tree(&workspace_root, "../bad"),
            Err("invalid_cleanup_run_id".into())
        );
        let real = workspace_root.join("b".repeat(32));
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("file"), b"12345").unwrap();
        assert_eq!(remove_run_tree(&workspace_root, &"b".repeat(32)), Ok(5));
        assert!(!real.exists());
    }
}
