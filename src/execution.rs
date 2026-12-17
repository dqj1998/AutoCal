use super::*;
use crate::calendar::Calendar;
use crate::discovery::Instruction;
use rusqlite::{OptionalExtension, params};

fn failed(reason: &'static str) -> Fault {
    Fault(StatusCode::SERVICE_UNAVAILABLE, reason)
}

fn sandboxed(settings: &crate::config::Project, instruction: &Instruction) -> bool {
    !instruction.local && (settings.sandbox || instruction.project == crate::config::DIRECT_ALIAS)
}

async fn save(
    app: &App,
    run: &str,
    phase: &str,
    evidence: &Value,
) -> std::result::Result<(), Fault> {
    let (run, phase, evidence) = (run.to_owned(), phase.to_owned(), evidence.to_string());
    with_gate(app, move |gate| {
        let tx = gate
            .connection()
            .unchecked_transaction()
            .map_err(|_| storage_fault())?;
        tx.execute(
            "UPDATE scheduled_runs SET evidence=?2,updated_ms=?3 WHERE run_id=?1",
            params![run, evidence, now_ms()?],
        )
        .map_err(|_| storage_fault())?;
        tx.execute(
            "UPDATE event_instances SET phase=?2 WHERE run_id=?1",
            params![run, phase],
        )
        .map_err(|_| storage_fault())?;
        tx.commit().map_err(|_| storage_fault())
    })
    .await
}

async fn finish(app: &App, run: &str, result: Value) -> std::result::Result<(), Fault> {
    let config = app.schedule.clone().ok_or_else(storage_fault)?;
    let run = run.to_owned();
    with_gate(app, move |gate| {
        crate::outbox::finish(gate, &config, &run, &result, now_ms()?).map_err(|_| storage_fault())
    })
    .await
}

async fn generation(app: &App, project: &Project) -> std::result::Result<String, Fault> {
    Ok(app
        .supervisors
        .lock()
        .map_err(|_| storage_fault())?
        .get(&project.directory)
        .ok_or_else(storage_fault)?
        .generation()
        .to_owned())
}

/// Runs trusted local checks before an executor is allowed to start. A failed
/// browser bridge or missing login is rejected here instead of becoming an
/// unattended improvisation inside the session.
fn run_preflight(checks: &[crate::config::Preflight]) -> std::result::Result<Vec<Value>, String> {
    let mut results = Vec::new();
    for check in checks {
        let started = std::time::Instant::now();
        let mut command = std::process::Command::new(&check.program);
        command
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into()),
            )
            .args(&check.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for key in ["HOME", "BSK_HOME", "BSK_BIN"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let child = command
            .spawn()
            .map_err(|_| "preflight_spawn_failed".to_string())?;
        let pid = child.id();
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = finished.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(30));
            if !watchdog.load(std::sync::atomic::Ordering::SeqCst)
                && let Some(pid) = rustix::process::Pid::from_raw(pid as i32)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        });
        let output = child
            .wait_with_output()
            .map_err(|_| "preflight_wait_failed".to_string())?;
        finished.store(true, std::sync::atomic::Ordering::SeqCst);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let exit = output.status.code().unwrap_or(-1);
        let passed = exit == check.expected_exit
            && check
                .stdout_contains
                .iter()
                .all(|needle| stdout.contains(needle));
        results.push(json!({
            "program": check.program.to_string_lossy(),
            "args": check.args,
            "exit": exit,
            "expected_exit": check.expected_exit,
            "passed": passed,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "stdout": stdout.chars().take(4096).collect::<String>(),
            "stderr": stderr.chars().take(2048).collect::<String>()
        }));
        if !passed {
            break;
        }
    }
    Ok(results)
}

pub(super) async fn admit(app: &App) -> std::result::Result<(), Fault> {
    let config = app.schedule.as_ref().ok_or_else(storage_fault)?;
    if crate::ops::free_space(&config.state_directory).map_err(|_| storage_fault())?
        < 256 * 1024 * 1024
    {
        return Err(failed("disk_below_256_mib_new_execution_paused"));
    }
    let candidates = with_gate(app, |gate| {
        gate.connection()
            .prepare(
                "SELECT e.run_id,e.event_id,e.snapshot FROM event_instances e
                 WHERE e.phase='CLAIMED' AND NOT EXISTS(SELECT 1 FROM scheduled_runs s WHERE s.run_id=e.run_id)
                 ORDER BY e.rowid LIMIT 32",
            )
            .map_err(|_| storage_fault())?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|_| storage_fault())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| storage_fault())
    })
    .await?;
    let mut first_error = None;
    for (run, event_id, snapshot) in candidates {
        if let Err(fault) = admit_candidate(app, config, run, event_id, snapshot).await
            && first_error.is_none()
        {
            first_error = Some(fault);
        }
    }
    match first_error {
        Some(fault) => Err(fault),
        None => Ok(()),
    }
}

async fn admit_candidate(
    app: &App,
    config: &crate::config::Config,
    run: String,
    event_id: String,
    snapshot: String,
) -> std::result::Result<(), Fault> {
    let snapshot: Value = serde_json::from_str(&snapshot).map_err(|_| storage_fault())?;
    let instruction: Instruction =
        serde_json::from_value(snapshot["instruction"].clone()).map_err(|_| storage_fault())?;
    let project = app
        .projects
        .get(&instruction.project)
        .ok_or_else(storage_fault)?;
    let settings = config
        .projects
        .get(&instruction.project)
        .ok_or_else(storage_fault)?;
    if let Some(window) = &config.acceptance_window {
        window
            .instruction_allowed(
                &event_id,
                &format!(
                    "{}\n{}",
                    instruction.summary.trim(),
                    instruction.text.trim()
                ),
            )
            .map_err(|_| failed("acceptance_automatic_scope_denied"))?;
    }
    let (_, info) = upstream(app, project, Method::GET, "/api/info", Bytes::new()).await?;
    check_info(app, project, &info)?;
    let source = crate::scheduler::Source::connect(config, app.fixture.as_deref())
        .await
        .map_err(|_| failed("calendar_preflight_failed"))?;
    crate::discovery::access_allowed(
        config,
        &source
            .access()
            .await
            .map_err(|_| failed("calendar_acl_unavailable"))?,
    )
    .map_err(|_| failed("calendar_acl_changed"))?;
    let event = source
        .get(&event_id)
        .await
        .map_err(|_| failed("calendar_recheck_unavailable"))?;
    let current = crate::discovery::validate(config, &event);
    let age = now_ms()?.saturating_sub(instruction.start_ms);
    let unchanged = current.is_ok_and(|(value, project)| {
        value == instruction
            && serde_json::to_value(project).is_ok_and(|p| p == snapshot["verification"])
    });
    let own = event.extended_properties.private.get("autocal.run_id") == Some(&run)
        && event.extended_properties.private.get("autocal.claimant") == Some(&config.claimant)
        && event
            .extended_properties
            .private
            .get("autocal.state")
            .map(String::as_str)
            == Some("CLAIMED");
    if !unchanged || !own || !(0..=1_800_000).contains(&age) {
        let run = run.clone();
        return with_gate(app, move |gate| {
            gate.connection()
                .execute(
                    "UPDATE event_instances SET phase=?2,reason=?3 WHERE run_id=?1",
                    params![
                        run,
                        if age > 1_800_000 {
                            "MISSED"
                        } else {
                            "REJECTED"
                        },
                        if age > 1_800_000 {
                            "expired_before_dispatch"
                        } else {
                            "claimed_event_changed_before_dispatch"
                        }
                    ],
                )
                .map_err(|_| storage_fault())?;
            Ok(())
        })
        .await;
    }
    let (repository, alias, id) = (
        project.directory.clone(),
        instruction.project.clone(),
        run.clone(),
    );
    let budget_ms = i64::try_from(settings.run_budget_seconds)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1000))
        .ok_or_else(storage_fault)?;
    let gen_id = generation(app, project).await?;
    let browser_slots = if !config.browser_slots.is_empty() {
        Some(config.browser_slots.clone())
    } else {
        None
    };
    let admitted=with_gate(app,move|gate|{
        let slot=match gate.acquire_scheduled_with_browser(&repository,&alias,&id,now_ms()?,budget_ms,browser_slots.as_deref()).map_err(|_|storage_fault())?{
            Admission::Acquired(_) => gate.browser_slot_for_run(&id).map_err(|_|storage_fault())?,
            Admission::Busy(_) => return Ok(None),
        };
        // A crash between acquisition and binding retains the lease; never re-admit the event.
        gate.bind_generation(&gen_id,&repository).map_err(|_|storage_fault())?;
        let tx=gate.connection().unchecked_transaction().map_err(|_|storage_fault())?;
        tx.execute("INSERT INTO scheduled_runs(run_id,created_ms,updated_ms) VALUES(?1,?2,?2)",params![id,now_ms()?]).map_err(|_|storage_fault())?;
        tx.execute("UPDATE event_instances SET phase='PREPARING',reason='repository_lease_acquired' WHERE run_id=?1",[id]).map_err(|_|storage_fault())?;
        tx.commit().map_err(|_|storage_fault())?;
        Ok(Some(slot))
    }).await?;
    let Some(browser_slot) = admitted else {
        return Ok(());
    };
    let mut preflight_evidence = Vec::new();
    if !settings.preflight.is_empty() {
        let checks = settings.preflight.clone();
        let preflight = tokio::task::spawn_blocking(move || run_preflight(&checks))
            .await
            .map_err(|_| storage_fault())?;
        preflight_evidence = match preflight {
            Ok(checks) => checks,
            Err(error) => vec![json!({"passed":false,"error":error})],
        };
        let passed = preflight_evidence
            .iter()
            .all(|check| check["passed"] == true);
        if !passed {
            let reason = if preflight_evidence
                .iter()
                .any(|check| check.get("error").is_some())
            {
                "preflight_unavailable"
            } else {
                "preflight_failed"
            };
            let result = json!({"run_id":run,"status":"REJECTED","reason":reason,"session_id":null,
                "project":instruction.project,"stop_verified":false,"checks":[],"artifacts":[],"git":null,
                "preflight":preflight_evidence.clone()});
            let mut evidence = json!({
                "pending_result":result,
                "preflight": preflight_evidence
            });
            save(app, &run, "STOPPING", &evidence).await?;
            rotate(app, project, None, true).await?;
            evidence["pending_result"]["stop_verified"] = json!(true);
            return finish(app, &run, evidence["pending_result"].clone()).await;
        }
    }
    let sandboxed = sandboxed(settings, &instruction);
    let workspace = if sandboxed {
        let root = config.state_directory.join("workspaces");
        supervisor::private_directory(&root).map_err(|_| storage_fault())?;
        let destination = root.join(&run);
        let source = project.directory.clone();
        let copy_destination = destination.clone();
        match tokio::task::spawn_blocking(move || {
            crate::workspace::copy(&source, &copy_destination)
        })
        .await
        .map_err(|_| storage_fault())?
        {
            Ok(()) => destination,
            Err(reason) => {
                let result = json!({"run_id":run,"status":"REJECTED","reason":reason,"session_id":null,
                    "project":instruction.project,"stop_verified":false,"checks":[],"artifacts":[],"git":null});
                let mut evidence = json!({"pending_result":result});
                save(app, &run, "STOPPING", &evidence).await?;
                rotate(app, project, None, true).await?;
                evidence["pending_result"]["stop_verified"] = json!(true);
                return finish(app, &run, evidence["pending_result"].clone()).await;
            }
        }
    } else {
        project.directory.clone()
    };
    let git_workspace = workspace.clone();
    let require_clean = !sandboxed;
    let git = tokio::task::spawn_blocking(move || {
        if require_clean && !crate::git::clean(&git_workspace)? {
            return Err("dirty_worktree_automatic_execution_refused".into());
        }
        crate::git::head(&git_workspace)
    })
    .await
    .map_err(|_| storage_fault())?;
    let head = match git {
        Ok(head) => head,
        Err(reason) => {
            let result = json!({"run_id":run,"status":"REJECTED","reason":reason,"session_id":null,
                "project":instruction.project,"stop_verified":false,"checks":[],"artifacts":[],"git":null});
            let mut evidence = json!({"pending_result":result});
            save(app, &run, "STOPPING", &evidence).await?;
            rotate(app, project, None, true).await?;
            evidence["pending_result"]["stop_verified"] = json!(true);
            return finish(app, &run, evidence["pending_result"].clone()).await;
        }
    };
    let root = config.state_directory.join("artifacts");
    supervisor::private_directory(&root).map_err(|_| storage_fault())?;
    let run_directory = root.join(&run);
    supervisor::private_directory(&run_directory).map_err(|_| storage_fault())?;
    supervisor::private_directory(&run_directory.join("incoming")).map_err(|_| storage_fault())?;
    if let Some(publish) = &settings.publish {
        result_directory(publish, &workspace, &run).map_err(|_| storage_fault())?;
    }
    let mut evidence = json!({"checks":[],"session_creation_intent":true,"before_head":head,
        "workspace":workspace.to_string_lossy(),
        "browser_slot":browser_slot.clone(),
        "verification_version":settings.verification_version,
        "run_budget_seconds":settings.run_budget_seconds,
        "preflight":preflight_evidence,
        "coverage":settings.covered_instructions.iter().any(|text|text.trim()==format!("{}\n{}",instruction.summary,instruction.text))});
    save(app, &run, "PREPARING", &evidence).await?;
    let mut delivered = Vec::new();
    if !instruction.attachments.is_empty() {
        let attachment_directory = run_directory.join("incoming").join("attachments");
        supervisor::private_directory(&attachment_directory).map_err(|_| storage_fault())?;
        let mut statuses = Vec::new();
        let mut total_bytes = 0_u64;
        let mut failure = None;
        for (index, attachment) in instruction.attachments.iter().enumerate() {
            let name = crate::attachments::safe_filename(index, attachment);
            let destination = attachment_directory.join(&name);
            match source.download_attachment(attachment, &destination).await {
                Ok(bytes) => {
                    total_bytes = total_bytes.saturating_add(bytes);
                    if total_bytes > crate::attachments::MAX_TOTAL_BYTES {
                        let _ = tokio::fs::remove_file(&destination).await;
                        statuses.push(json!({"index":index,"status":"failed","reason":"attachment_total_too_large"}));
                        failure = Some("attachment_total_too_large");
                        break;
                    }
                    statuses.push(
                        json!({"index":index,"status":"downloaded","bytes":bytes,"file":name}),
                    );
                    delivered.push(crate::attachments::Delivered {
                        title: attachment.title.clone(),
                        mime_type: attachment.mime_type.clone(),
                        file_url: attachment.file_url.clone(),
                        file_id: attachment.file_id.clone(),
                        local: destination,
                    });
                }
                Err(reason) => {
                    statuses.push(json!({"index":index,"status":"failed","reason":reason}));
                    failure = Some("attachment_unavailable");
                    break;
                }
            }
        }
        evidence["attachments"] = json!(statuses);
        if let Some(reason) = failure {
            let result = json!({"run_id":run,"status":"REJECTED","reason":reason,"session_id":null,
                "project":instruction.project,"stop_verified":false,"checks":[],"artifacts":[],"git":null});
            let attachments = evidence["attachments"].clone();
            let mut failed = json!({"pending_result":result,"attachments":attachments});
            save(app, &run, "STOPPING", &failed).await?;
            rotate(app, project, None, true).await?;
            failed["pending_result"]["stop_verified"] = json!(true);
            return finish(app, &run, failed["pending_result"].clone()).await;
        }
    }
    let executor = settings.executor.as_ref().ok_or_else(storage_fault)?;
    let body = json!({"title":format!("AutoCal {run}"),"location":{"directory":workspace},
        "model":executor.model,"permissions":executor.permissions});
    let created = upstream(
        app,
        project,
        Method::POST,
        "/api/session",
        Bytes::from(body.to_string()),
    )
    .await;
    let session = match created
        .and_then(|(_, bytes)| json_response(&bytes))
        .and_then(|v| {
            if v["data"]["location"]["directory"].as_str() != workspace.to_str() {
                return Err(failed("created_session_directory_mismatch"));
            }
            v["data"]["id"]
                .as_str()
                .filter(|id| alias_valid(id))
                .map(str::to_owned)
                .ok_or_else(|| failed("created_session_id_missing"))
        }) {
        Ok(session) => session,
        Err(_) => {
            return uncertain(
                app,
                &run,
                &instruction.project,
                None,
                "session_creation_unknown_no_retry",
                &evidence,
            )
            .await;
        }
    };
    let (id, session_id, repository, head) = (
        run.clone(),
        session.clone(),
        workspace.clone(),
        head.clone(),
    );
    with_gate(app, move |gate| {
        let tx = gate
            .connection()
            .unchecked_transaction()
            .map_err(|_| storage_fault())?;
        tx.execute(
            "UPDATE scheduled_runs SET session=?2,before_head=?3 WHERE run_id=?1",
            params![id, session_id, head],
        )
        .map_err(|_| storage_fault())?;
        tx.execute(
            "UPDATE coordinator_runs SET session=?2 WHERE run_id=?1",
            params![id, session_id],
        )
        .map_err(|_| storage_fault())?;
        tx.execute(
            "INSERT INTO known_sessions VALUES(?1,?2,?3)",
            params![session_id, repository.to_str(), id],
        )
        .map_err(|_| storage_fault())?;
        tx.commit().map_err(|_| storage_fault())
    })
    .await?;
    // Recheck immediately before the single prompt; session creation may have taken time.
    let fresh = source.get(&event_id).await;
    if !fresh.is_ok_and(|event| {
        crate::discovery::validate(config, &event).is_ok_and(|(value, _)| value == instruction)
            && event.extended_properties.private.get("autocal.run_id") == Some(&run)
            && event.extended_properties.private.get("autocal.claimant") == Some(&config.claimant)
            && event
                .extended_properties
                .private
                .get("autocal.state")
                .map(String::as_str)
                == Some("CLAIMED")
    }) || !(0..=1_800_000).contains(&now_ms()?.saturating_sub(instruction.start_ms))
    {
        return stop_with_result(
            app,
            project,
            &run,
            &session,
            &instruction.project,
            ("REJECTED", "calendar_changed_during_preparation"),
            &mut evidence,
        )
        .await;
    }
    if let Some(window) = &config.acceptance_window {
        window
            .automatic(
                &event_id,
                &run,
                &session,
                &format!(
                    "{}\n{}",
                    instruction.summary.trim(),
                    instruction.text.trim()
                ),
            )
            .map_err(|_| failed("acceptance_automatic_slot_unavailable"))?;
    }
    evidence["prompt_intent_ms"] = json!(now_ms()?);
    save(app, &run, "DISPATCHING", &evidence).await?;
    let mut text = format!(
        "AutoCal run {run}. Work only on this registered project. Do not daemonize or leave background work. Do not send notifications or calendar requests. Task summary:\n{}\nTask instructions:\n{}\n\nThis run's artifact directory: {}\nSave PNG screenshots there, and register filenames in artifacts.json as a JSON string array. Do not include source or logs. Verification is performed independently; do not claim success as evidence.",
        instruction.summary,
        instruction.text,
        run_directory.join("incoming").display()
    );
    text.push_str(&crate::attachments::prompt_fragment(&delivered));
    if let Some(slot) = &browser_slot {
        text.push_str(&format!(
            "\n\nBrowserSkill browser selector for this run: `{slot}`. Pass `--browser \"{slot}\"` to `bsk open` or export BSK_BROWSER=\"{slot}\" before bsk or browser scripts; never use another browser profile."
        ));
    }
    if let Some(publish) = &settings.publish {
        text.push_str(&format!(
            "\n\nThis is a publishing run. Use BrowserSkill (bsk) to drive the browser that is already open and logged in. Never start another Chrome and never copy a browser profile. All bsk commands share this run's BSK_SCOPE; do not override it, and close the browser session when done. Before creating a new draft, check existing drafts and reuse a matching one. Create at most one new draft per platform, and delete any draft you create that will not be published. Every draft you create must be published or deleted before you finish; do not leave test, duplicate or empty drafts. Before your final message, write {} as JSON: {{\"finished\":true,\"published\":[],\"drafts\":[]}}. Set \"finished\" to true only when the task is complete; leave \"published\" and \"drafts\" empty when the run produced nothing to publish. When the run did publish, put each item in \"published\" as an object with its platform and URL, for example {{\"finished\":true,\"published\":[{{\"platform\":\"youtube\",\"url\":\"https://...\"}}],\"drafts\":[]}} (a bare URL string is also accepted). AutoCal reopens each URL in the same logged-in browser to verify it; do not claim success as evidence. Before listing a URL, make sure the logged-in browser opens it directly and shows the published item; Slack permalinks are resolved to the workspace's app channel page automatically.",
            publish.result_path(&workspace, &run).display()
        ));
    }
    let submitted = upstream(
        app,
        project,
        Method::POST,
        &format!("/api/session/{session}/prompt"),
        Bytes::from(json!({"text":text,"delivery":"queue"}).to_string()),
    )
    .await;
    let inbox = match submitted
        .and_then(|(_, bytes)| json_response(&bytes))
        .and_then(|v| {
            v["data"]["id"]
                .as_str()
                .filter(|id| alias_valid(id))
                .map(str::to_owned)
                .ok_or_else(|| failed("submission_identity_missing"))
        }) {
        Ok(inbox) => inbox,
        Err(_) => {
            return uncertain(
                app,
                &run,
                &instruction.project,
                Some(&session),
                "submission_delivery_unknown_no_retry",
                &evidence,
            )
            .await;
        }
    };
    let gen_id = generation(app, project).await?;
    with_gate(app, move |gate| {
        gate.generation_submission(&gen_id, &inbox)
            .map_err(|_| storage_fault())
    })
    .await?;
    save(app, &run, "EXECUTING", &evidence).await
}

async fn uncertain(
    app: &App,
    run: &str,
    project: &str,
    session: Option<&str>,
    reason: &str,
    evidence: &Value,
) -> std::result::Result<(), Fault> {
    let mut result = evidence.get("pending_result").cloned().unwrap_or_else(|| {
        json!({"run_id":run,"project":project,"session_id":session,"status":"NEEDS_REVIEW","reason":reason,
            "stop_verified":false,"checks":evidence["checks"],"artifacts":[],"git":null})
    });
    // Preserve the verified publish/artifact/git evidence gathered before the
    // stop attempt; only the stop outcome is downgraded to NEEDS_REVIEW.
    result["status"] = json!("NEEDS_REVIEW");
    result["reason"] = json!(reason);
    result["stop_verified"] = json!(false);
    finish(app, run, result).await
}

fn bsk_binary() -> Option<std::path::PathBuf> {
    std::env::var_os("BSK_BIN")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let candidate = std::path::PathBuf::from("/Users/example/.local/bin/bsk");
            candidate.is_file().then_some(candidate)
        })
}

/// Run one BrowserSkill command in the run's own scope. The publishing turn
/// uses the same scope and therefore the same logged-in Chrome profile.
fn bsk_command(
    bsk: &std::path::Path,
    scope: &str,
    browser: Option<&str>,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::result::Result<(i32, String, String), &'static str> {
    let mut command = std::process::Command::new(bsk);
    command
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        )
        .arg("--scope")
        .arg(scope);
    if let Some(browser) = browser {
        command.env("BSK_BROWSER", browser);
        if args.first() == Some(&"open") {
            command
                .arg("open")
                .arg("--browser")
                .arg(browser)
                .args(&args[1..]);
        } else {
            command.args(args);
        }
    } else {
        command.args(args);
    }
    command
        .env("BSK_SCOPE", scope)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for key in ["HOME", "BSK_HOME"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let child = command.spawn().map_err(|_| "publish_browser_unavailable")?;
    let pid = child.id();
    let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog = finished.clone();
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        if !watchdog.load(std::sync::atomic::Ordering::SeqCst)
            && let Some(pid) = rustix::process::Pid::from_raw(pid as i32)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    });
    let output = child
        .wait_with_output()
        .map_err(|_| "publish_browser_wait_failed")?;
    finished.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn close_browser_scope(repository: &std::path::Path, browser: Option<&str>) {
    let Some(bsk) = bsk_binary() else {
        return;
    };
    let mut command = std::process::Command::new(bsk);
    command
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        )
        .arg("close")
        .arg("--scope")
        .arg(supervisor::browser_scope(repository))
        .arg("--json")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(browser) = browser {
        command.env("BSK_BROWSER", browser);
    }
    for key in ["HOME", "BSK_HOME"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let _ = command.status();
}

async fn stop_with_result(
    app: &App,
    project: &Project,
    run: &str,
    session: &str,
    alias: &str,
    outcome: (&str, &str),
    evidence: &mut Value,
) -> std::result::Result<(), Fault> {
    let (status, reason) = outcome;
    evidence["pending_result"] = json!({"run_id":run,"project":alias,"session_id":session,"status":status,"reason":reason,
        "stop_verified":false,"verification_version":evidence["verification_version"],
        "checks":evidence["checks"],"artifacts":evidence.get("artifacts").cloned().unwrap_or(json!([])),
        "git":evidence["git"],"usage":null,
        "publish":evidence.get("publish").cloned().unwrap_or(json!(null))});
    save(app, run, "STOPPING", evidence).await?;
    if rotate(app, project, Some(session), true).await.is_err() {
        return uncertain(
            app,
            run,
            alias,
            Some(session),
            "owned_stop_unverified_repository_blocked",
            evidence,
        )
        .await;
    }
    close_browser_scope(&project.directory, evidence["browser_slot"].as_str());
    evidence["pending_result"]["stop_verified"] = json!(true);
    finish(app, run, evidence["pending_result"].clone()).await
}

/// The rendered page observed by re-opening the published URL in the same
/// logged-in browser that performed the publish.
struct BrowserPage {
    target_url: String,
    final_url: String,
    title: String,
    text: String,
    truncated: bool,
    status: Option<u16>,
    elapsed_ms: u64,
}

#[derive(Debug, PartialEq)]
enum SlackTarget {
    /// Already an app.slack.com URL; normalized to the stable channel page.
    App(String),
    /// A workspace archive/message permalink; needs the workspace team id.
    Archive { host: String, channel: String },
}

fn valid_slack_id(segment: &str) -> bool {
    !segment.is_empty() && segment.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Slack `/archives/...` and `/messages/...` permalinks open as a desktop-app
/// redirect interstitial instead of the message, and the web client drops a
/// `/thread/...` path when it restores a fresh tab. Both therefore fail the
/// verifier's load-event and final-URL checks even though the message exists.
/// Resolve those links to the workspace's app channel page so verification
/// still proves the logged-in browser opened the same channel.
fn slack_target(url: &str) -> Option<SlackTarget> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host == "app.slack.com" {
        let mut segments = path.split('/').filter(|segment| !segment.is_empty());
        if segments.next()? != "client" {
            return None;
        }
        let team = segments.next()?;
        let channel = segments.next()?;
        if !valid_slack_id(team) || !valid_slack_id(channel) {
            return None;
        }
        return Some(SlackTarget::App(format!(
            "https://app.slack.com/client/{team}/{channel}"
        )));
    }
    if !host.ends_with(".slack.com") {
        return None;
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    if !matches!(segments.next()?, "archives" | "messages") {
        return None;
    }
    let channel = segments.next()?;
    if !valid_slack_id(channel) {
        return None;
    }
    Some(SlackTarget::Archive {
        host,
        channel: channel.to_owned(),
    })
}

/// Discover the workspace team id by opening its logged-in root, which
/// redirects to `https://app.slack.com/client/<TEAM>/<CHANNEL>`.
fn slack_app_channel(
    bsk: &std::path::Path,
    scope: &str,
    browser: Option<&str>,
    host: &str,
    channel: &str,
) -> Option<String> {
    let root = format!("https://{host}/");
    let (exit, stdout, _) = bsk_command(
        bsk,
        scope,
        browser,
        &[
            "open",
            &root,
            "--json",
            "--max-tokens",
            "200",
            "--timeout-ms",
            "20000",
        ],
        std::time::Duration::from_secs(60),
    )
    .ok()?;
    if exit != 0 {
        return None;
    }
    let value: Value = serde_json::from_str(&stdout).ok()?;
    let app_url = value["url"].as_str()?;
    let rest = app_url.split_once("app.slack.com/client/")?.1;
    let team = rest.split('/').next()?;
    if !valid_slack_id(team) {
        return None;
    }
    Some(format!("https://app.slack.com/client/{team}/{channel}"))
}

/// Map a published URL to the URL that BrowserSkill can actually reopen. The
/// original URL stays in the evidence; this only selects a verifiable target
/// for known Slack interstitials/SPA routes.
fn browser_target_url(
    bsk: &std::path::Path,
    scope: &str,
    browser: Option<&str>,
    url: &str,
) -> String {
    match slack_target(url) {
        Some(SlackTarget::App(channel_url)) => channel_url,
        Some(SlackTarget::Archive { host, channel }) => {
            let resolved = slack_app_channel(bsk, scope, browser, &host, &channel);
            // The discovery open left a session behind; close it so the real
            // verification open starts as a fresh first action in this scope.
            let _ = bsk_command(
                bsk,
                scope,
                browser,
                &["close", "--json"],
                std::time::Duration::from_secs(15),
            );
            resolved.unwrap_or_else(|| url.to_owned())
        }
        None => url.to_owned(),
    }
}

/// Compare document URLs without query strings, fragments or a trailing slash.
fn document_key(url: &str) -> &str {
    let url = url.split('#').next().unwrap_or(url);
    let url = url.split('?').next().unwrap_or(url);
    url.trim_end_matches('/')
}

/// Read the document response status from BrowserSkill's network buffer when
/// it is still present. The rendered page is the primary evidence; the status
/// is an additional check and must not turn a missing buffer entry into a
/// failure.
fn document_status(value: &Value, final_url: &str) -> Option<u16> {
    let wanted = document_key(final_url);
    value["entries"].as_array()?.iter().find_map(|entry| {
        if entry["resource_type"] != "Document" {
            return None;
        }
        let url = entry["url"].as_str()?;
        if document_key(url) != wanted {
            return None;
        }
        entry["status"]
            .as_u64()
            .and_then(|status| u16::try_from(status).ok())
    })
}

fn browser_page(
    bsk: &std::path::Path,
    scope: &str,
    browser: Option<&str>,
    url: &str,
) -> std::result::Result<BrowserPage, (&'static str, String)> {
    // The publishing turn may leave a bound session behind. bsk requires a
    // fresh strict observation before reusing a tab, so close the run's scope
    // and start the confirmation as a new first action in the same browser.
    let _ = bsk_command(
        bsk,
        scope,
        browser,
        &["close", "--json"],
        std::time::Duration::from_secs(15),
    );
    let target_url = browser_target_url(bsk, scope, browser, url);
    let started = std::time::Instant::now();
    let (exit, stdout, stderr) = bsk_command(
        bsk,
        scope,
        browser,
        &[
            "open",
            &target_url,
            "--json",
            "--max-tokens",
            "20000",
            "--timeout-ms",
            "20000",
        ],
        std::time::Duration::from_secs(60),
    )
    .map_err(|reason| (reason, String::new()))?;
    if exit != 0 {
        return Err((
            "publish_browser_open_failed",
            stderr.chars().take(512).collect(),
        ));
    }
    let value: Value = serde_json::from_str(&stdout)
        .map_err(|_| ("publish_browser_output_invalid", String::new()))?;
    let final_url = value["url"].as_str().unwrap_or("").to_owned();
    if final_url.is_empty() {
        return Err(("publish_browser_url_missing", String::new()));
    }
    let text = value["vom"]
        .as_str()
        .or_else(|| value["observation"]["text"].as_str())
        .unwrap_or("")
        .to_owned();
    let status = bsk_command(
        bsk,
        scope,
        browser,
        &[
            "network",
            "--json",
            "--limit",
            "200",
            "--max-text-chars",
            "4096",
        ],
        std::time::Duration::from_secs(15),
    )
    .ok()
    .filter(|(exit, _, _)| *exit == 0)
    .and_then(|(_, stdout, _)| serde_json::from_str::<Value>(&stdout).ok())
    .and_then(|value| document_status(&value, &final_url));
    Ok(BrowserPage {
        target_url,
        final_url,
        title: value["title"].as_str().unwrap_or("").to_owned(),
        text,
        truncated: value["truncated"] == true,
        status,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Create the result directory before dispatch when the contract points outside
/// the workspace. A dedicated per-run file can never be read as a stale result
/// from an earlier run, unlike a single shared path.
fn result_directory(
    publish: &crate::config::Publish,
    workspace: &std::path::Path,
    run: &str,
) -> std::result::Result<(), &'static str> {
    let path = publish.result_path(workspace, run);
    if !path.is_absolute() {
        return Ok(());
    }
    let parent = path.parent().ok_or("result_path_parent_missing")?;
    let mut missing = Vec::new();
    let mut current = parent;
    while std::fs::symlink_metadata(current).is_err() {
        missing.push(current.to_path_buf());
        current = current.parent().ok_or("result_path_root_missing")?;
    }
    use std::os::unix::fs::DirBuilderExt;
    for directory in missing.iter().rev() {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(directory)
            .map_err(|_| "result_directory_create_failed")?;
    }
    supervisor::private_directory(parent).map_err(|_| "result_directory_unavailable")
}

/// Extract the published URL and platform from one `published` entry.
///
/// The documented shape is an object (`{"platform":"youtube","url":"https://..."}`),
/// but agents also naturally write bare URL strings. Accept both and infer the
/// platform from the URL host when it is omitted.
fn published_entry(entry: &Value) -> (&str, &str) {
    if let Some(url) = entry.as_str() {
        return (url, platform_for_url(url));
    }
    let url = entry["url"].as_str().unwrap_or("");
    let platform = entry["platform"]
        .as_str()
        .filter(|platform| !platform.is_empty())
        .unwrap_or_else(|| platform_for_url(url));
    (url, platform)
}

fn platform_for_url(url: &str) -> &'static str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if host == "youtu.be" || host == "youtube.com" || host.ends_with(".youtube.com") {
        "youtube"
    } else if host == "x.com" || host == "twitter.com" || host.ends_with(".twitter.com") {
        "x"
    } else if host == "bilibili.com" || host.ends_with(".bilibili.com") || host == "b23.tv" {
        "bilibili"
    } else if host == "note.com" || host.ends_with(".note.com") {
        "note"
    } else if host == "zenn.dev" {
        "zenn"
    } else if host == "qiita.com" {
        "qiita"
    } else if host == "medium.com" || host.ends_with(".medium.com") {
        "medium"
    } else if host == "github.com" || host == "gist.github.com" {
        "github"
    } else if host == "linkedin.com" || host.ends_with(".linkedin.com") {
        "linkedin"
    } else if host == "facebook.com" || host.ends_with(".facebook.com") || host == "fb.com" {
        "facebook"
    } else if host == "instagram.com" || host.ends_with(".instagram.com") {
        "instagram"
    } else if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        "tiktok"
    } else if host == "slack.com" || host.ends_with(".slack.com") {
        "slack"
    } else {
        "unknown"
    }
}

pub(crate) async fn review_publish(
    workspace: &std::path::Path,
    publish: &crate::config::Publish,
    scope: &str,
    browser: Option<&str>,
    run: &str,
) -> (Value, Option<&'static str>) {
    let path = publish.result_path(workspace, run);
    let mut entries = Vec::new();
    let mut drafts = Vec::new();
    let mut finished = false;
    let mut read_error = None;
    match tokio::fs::read(&path).await {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => {
                if value.get("published").is_none() || value.get("drafts").is_none() {
                    read_error = Some("publish_result_incomplete");
                }
                match value.get("finished") {
                    None => {}
                    Some(flag) if flag == true => finished = true,
                    Some(flag) if flag == false => {}
                    Some(_) => read_error = Some("publish_result_incomplete"),
                }
                entries = value["published"].as_array().cloned().unwrap_or_default();
                drafts = value["drafts"].as_array().cloned().unwrap_or_default();
            }
            Err(_) => read_error = Some("publish_result_invalid_json"),
        },
        Err(_) => read_error = Some("publish_result_missing"),
    }
    let drafts_left = !drafts.is_empty();
    // A finished run with nothing to publish has no URL to re-open, so it never
    // touches the browser and never claims published-URL verification.
    if read_error.is_none() && finished && entries.is_empty() && !drafts_left {
        let evidence = json!({
            "result_file": path,
            "finished": true,
            "checks": [],
            "drafts": [],
            "read_error": Value::Null
        });
        return (evidence, None);
    }
    let Some(bsk) = bsk_binary() else {
        return (
            json!({"result_file": path, "error": "publish_verifier_unavailable"}),
            Some("publish_verifier_unavailable"),
        );
    };
    let mut checks = Vec::new();
    for entry in &entries {
        let (url, platform) = published_entry(entry);
        let mut check = json!({
            "platform": platform,
            "url": url,
            "passed": false
        });
        if url.is_empty() {
            check["reason"] = json!("url_missing");
            checks.push(check);
            continue;
        }
        if !(url.starts_with("http://") || url.starts_with("https://"))
            || !publish.url_contains.iter().all(|text| url.contains(text))
        {
            check["reason"] = json!("url_mismatch");
            checks.push(check);
            continue;
        }
        let bsk = bsk.clone();
        let scope = scope.to_owned();
        let browser = browser.map(str::to_owned);
        let url = url.to_owned();
        let page_contains = publish.page_contains.clone();
        let expected_status = publish.expected_status;
        let checked = tokio::task::spawn_blocking(move || {
            let page = browser_page(&bsk, &scope, browser.as_deref(), &url)?;
            let url_ok = document_key(&page.final_url) == document_key(&page.target_url);
            let content_ok = page_contains.iter().all(|text| page.text.contains(text));
            let status_ok = page.status.is_none_or(|status| status == expected_status);
            Ok::<_, (&'static str, String)>((page, url_ok, content_ok, status_ok))
        })
        .await;
        match checked {
            Ok(Ok((page, url_ok, content_ok, status_ok))) => {
                let passed = url_ok && content_ok && status_ok;
                check["verified_url"] = json!(page.target_url);
                check["final_url"] = json!(page.final_url);
                check["title"] = json!(page.title);
                check["status"] = json!(page.status);
                check["content_ok"] = json!(content_ok);
                check["truncated"] = json!(page.truncated);
                check["elapsed_ms"] = json!(page.elapsed_ms);
                check["passed"] = json!(passed);
                if !passed {
                    check["reason"] = json!(if !url_ok {
                        "redirected"
                    } else if !content_ok {
                        "content_mismatch"
                    } else {
                        "status_mismatch"
                    });
                }
            }
            Ok(Err((reason, detail))) => {
                check["reason"] = json!(reason);
                if !detail.is_empty() {
                    check["detail"] = json!(detail);
                }
            }
            Err(_) => {
                check["reason"] = json!("publish_browser_join_failed");
            }
        }
        checks.push(check);
    }
    if let Some(bsk) = bsk_binary() {
        let scope = scope.to_owned();
        let browser = browser.map(str::to_owned);
        let _ = tokio::task::spawn_blocking(move || {
            bsk_command(
                &bsk,
                &scope,
                browser.as_deref(),
                &["close", "--json"],
                std::time::Duration::from_secs(15),
            )
        })
        .await;
    }
    let evidence = json!({
        "result_file": path,
        "finished": finished && entries.is_empty(),
        "checks": checks,
        "drafts": drafts,
        "read_error": read_error
    });
    let reason = if let Some(error) = read_error {
        Some(error)
    } else if drafts_left {
        Some("publish_drafts_left")
    } else if entries.is_empty() {
        Some("publish_result_empty")
    } else if checks.iter().all(|check| check["passed"] == true) {
        None
    } else {
        Some("published_url_verification_failed")
    };
    (evidence, reason)
}

/// Status for a verification outcome that ran the publish review. An executor
/// that declares `finished` with nothing published is recorded as FINISHED: the
/// run is over, but no URL was independently re-opened, so it is not SUCCEEDED.
fn publish_outcome(reason: Option<&'static str>, evidence: &Value) -> (&'static str, &'static str) {
    match reason {
        None if evidence["finished"] == true => ("FINISHED", "finished_without_publication"),
        None => ("SUCCEEDED", "published_urls_verified"),
        Some(reason) => ("UNVERIFIED", reason),
    }
}

async fn verify_publish(
    app: &App,
    project: &Project,
    run: &crate::gate::Run,
    workspace: &std::path::Path,
    publish: &crate::config::Publish,
    evidence: &mut Value,
) -> std::result::Result<(), Fault> {
    let browser = evidence["browser_slot"].as_str().map(str::to_owned);
    let (publish_evidence, reason) = review_publish(
        workspace,
        publish,
        &supervisor::browser_scope(&project.directory),
        browser.as_deref(),
        &run.run_id,
    )
    .await;
    evidence["publish"] = publish_evidence;
    let (status, reason) = {
        let publish = &evidence["publish"];
        publish_outcome(reason, publish)
    };
    stop_with_result(
        app,
        project,
        &run.run_id,
        &run.session,
        &run.project,
        (status, reason),
        evidence,
    )
    .await
}

pub(super) async fn reconcile(
    app: &App,
    project: &Project,
    run: &crate::gate::Run,
    inbox: Option<&str>,
) -> std::result::Result<bool, Fault> {
    let id = run.run_id.clone();
    let record=with_gate(app,move|gate|{
        gate.connection().query_row("SELECT s.evidence,s.result,e.snapshot,e.phase FROM scheduled_runs s JOIN event_instances e ON e.run_id=s.run_id WHERE s.run_id=?1",
            [id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))
            .optional().map_err(|_|storage_fault())
    }).await?;
    let Some((evidence, result, snapshot, phase)) = record else {
        return Ok(false);
    };
    let mut evidence: Value = serde_json::from_str(&evidence).map_err(|_| storage_fault())?;
    let workspace = evidence["workspace"]
        .as_str()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| project.directory.clone());
    if result.is_some() {
        if run.stop_requested {
            let _ = rotate(
                app,
                project,
                if run.session.is_empty() {
                    None
                } else {
                    Some(&run.session)
                },
                true,
            )
            .await;
        }
        return Ok(true);
    }
    if run.session.is_empty() {
        uncertain(
            app,
            &run.run_id,
            &run.project,
            None,
            "preparation_interrupted_manual_review",
            &evidence,
        )
        .await?;
        return Ok(true);
    }
    if run.stop_requested {
        stop_with_result(
            app,
            project,
            &run.run_id,
            &run.session,
            &run.project,
            ("FAILED", "deadline_or_interrupt_stop_confirmed"),
            &mut evidence,
        )
        .await?;
        return Ok(true);
    }
    let permission = data(
        app,
        project,
        &format!("/api/session/{}/permission", run.session),
    )
    .await?;
    if !array(&permission)?.is_empty() {
        stop_with_result(
            app,
            project,
            &run.run_id,
            &run.session,
            &run.project,
            ("FAILED", "unattended_permission_request_denied"),
            &mut evidence,
        )
        .await?;
        return Ok(true);
    }
    if phase == "EXECUTING" {
        // Do not fetch the full message timeline: tool outputs (PDF and image
        // reads) can be several megabytes each. `terminal_idle` falls back to
        // the prompt plus the idle-only feed when the snapshot is empty.
        let Some(terminal) = terminal_idle(app, project, run, inbox, &[]).await? else {
            return Ok(true);
        };
        evidence["model_outcome"] = terminal["outcome"].clone();
        if terminal["outcome"] != "succeeded" {
            stop_with_result(
                app,
                project,
                &run.run_id,
                &run.session,
                &run.project,
                ("FAILED", "executor_reported_failure"),
                &mut evidence,
            )
            .await?;
            return Ok(true);
        }
        let active = data(app, project, "/api/session/active").await?;
        let pending = data(app, project, &format!("/api/session/{}/inbox", run.session)).await?;
        if !active.as_object().is_some_and(|v| v.is_empty()) || !array(&pending)?.is_empty() {
            return Ok(true);
        }
        // The turn is over, so any shell still registered for this workspace is
        // abandoned background work (forbidden by the run contract). Waiting for
        // it can block finalization forever, e.g. a grep left running over a
        // large tree. Terminate it, keep the evidence and verify the delivered
        // work instead of holding the lease open indefinitely.
        let shells = data_gone(
            app,
            project,
            &format!("/api/shell?{}", location_query(&workspace)),
        )
        .await?
        .unwrap_or_else(|| json!([]));
        let shells = array(&shells)?;
        if !shells.is_empty() {
            let leftover: Vec<Value> = shells
                .iter()
                .map(|shell| {
                    json!({
                        "id": shell["id"],
                        "command": shell["command"],
                        "pid": shell["pid"],
                        "started_ms": shell["time"]["started"]
                    })
                })
                .collect();
            close_shells(app, project, &location_query(&workspace)).await?;
            evidence["leftover_shells"] = json!(leftover);
            save(app, &run.run_id, "EXECUTING", &evidence).await?;
        }
        let settings = app
            .schedule
            .as_ref()
            .and_then(|config| config.projects.get(&run.project))
            .ok_or_else(storage_fault)?;
        if let Some(publish) = &settings.publish {
            return verify_publish(app, project, run, &workspace, publish, &mut evidence)
                .await
                .map(|_| true);
        }
        save(app, &run.run_id, "VERIFYING", &evidence).await?;
    } else if phase != "VERIFYING" {
        // Durable dispatch/preparation intent never becomes a second submission after restart.
        return Ok(true);
    }
    let snapshot: Value = serde_json::from_str(&snapshot).map_err(|_| storage_fault())?;
    let mut checks: Vec<crate::config::Verification> =
        serde_json::from_value(snapshot["verification"]["verification"].clone())
            .map_err(|_| storage_fault())?;
    for check in &mut checks {
        if let Ok(relative) = check.directory.strip_prefix(&project.directory) {
            check.directory = workspace.join(relative);
        }
    }
    if !evidence["active_check"].is_null() {
        let active = &evidence["active_check"];
        // Verification shells are rare; fetch a bounded tail only when one is
        // actually in flight, instead of on every lifecycle tick.
        let timeline = data(
            app,
            project,
            &format!("/api/session/{}/message?order=desc&limit=5", run.session),
        )
        .await?;
        let messages = array(&timeline)?;
        let completed = messages.iter().find(|message| {
            message["type"] == "shell"
                && message["command"] == active["command"]
                && message["time"]["created"]
                    .as_i64()
                    .zip(active["at_ms"].as_i64())
                    .is_some_and(|(a, b)| a >= b)
                && message["status"] == "exited"
                && message["exit"].is_i64()
                && message["id"].as_str().is_some_and(alias_valid)
        });
        let Some(completed) = completed else {
            return Ok(true);
        };
        let index = active["index"].as_u64().ok_or_else(storage_fault)? as usize;
        let check = checks.get(index).ok_or_else(storage_fault)?;
        let entry = json!({"program":check.program,"args":check.args,"directory":check.directory,
            "expected_exit":check.expected_exit,"exit":completed["exit"],"tool_call_id":completed["id"],
            "command":active["command"],"observed_ms":now_ms()?});
        evidence["checks"]
            .as_array_mut()
            .ok_or_else(storage_fault)?
            .push(entry);
        evidence["active_check"] = Value::Null;
        save(app, &run.run_id, "VERIFYING", &evidence).await?;
    }
    let completed = evidence["checks"].as_array().ok_or_else(storage_fault)?;
    let failed_check = completed
        .iter()
        .any(|check| check["exit"] != check["expected_exit"]);
    if !failed_check && completed.len() < checks.len() {
        let index = completed.len();
        let check = &checks[index];
        let command = verification_command(check, &run.run_id, index)?;
        evidence["active_check"] = json!({"index":index,"command":command,"at_ms":now_ms()?});
        save(app, &run.run_id, "VERIFYING", &evidence).await?;
        if upstream(
            app,
            project,
            Method::POST,
            &format!("/api/session/{}/shell", run.session),
            Bytes::from(json!({"command":command}).to_string()),
        )
        .await
        .is_err()
        {
            // Read-only timeline reconciliation continues; never resend an ambiguous shell.
            evidence["verification_delivery_unknown"] = json!(true);
            save(app, &run.run_id, "VERIFYING", &evidence).await?;
        }
        return Ok(true);
    }
    let config = app.schedule.as_ref().ok_or_else(storage_fault)?;
    let directory = config.state_directory.join("artifacts").join(&run.run_id);
    let repository = workspace.clone();
    let before = evidence["before_head"]
        .as_str()
        .ok_or_else(storage_fault)?
        .to_owned();
    let captured = tokio::task::spawn_blocking(move || {
        (
            crate::artifact::freeze(&directory),
            crate::git::statistics(&repository, &before),
        )
    })
    .await
    .map_err(|_| storage_fault())?;
    let (images, artifact_valid) = match captured.0 {
        Ok(images) => (images, true),
        Err(_) => (vec![], false),
    };
    let git_valid = captured.1.is_ok();
    evidence["git"] = captured.1.unwrap_or(Value::Null);
    evidence["artifacts"] = serde_json::to_value(&images).map_err(|_| storage_fault())?;
    let required = checks
        .iter()
        .flat_map(|c| &c.artifacts)
        .map(|a| a.minimum as usize)
        .sum::<usize>();
    let (status, reason) = if failed_check {
        ("FAILED", "configured_verification_failed")
    } else if !artifact_valid || images.len() < required {
        ("UNVERIFIED", "required_artifacts_missing_or_invalid")
    } else if !git_valid {
        ("UNVERIFIED", "git_statistics_unavailable")
    } else if evidence["coverage"] != true {
        ("UNVERIFIED", "free_text_requirements_not_fully_covered")
    } else {
        ("SUCCEEDED", "configured_requirements_verified")
    };
    stop_with_result(
        app,
        project,
        &run.run_id,
        &run.session,
        &run.project,
        (status, reason),
        &mut evidence,
    )
    .await?;
    Ok(true)
}

/// Find the terminal idle event that proves this run's prompt finished.
///
/// The snapshot is bounded, so a long session can scroll the submission marker
/// out of it. When that happens, anchor on the prompt message itself and ask
/// for the idle-only feed instead of never detecting completion.
pub(super) async fn terminal_idle(
    app: &App,
    project: &Project,
    run: &crate::gate::Run,
    inbox: Option<&str>,
    messages: &[Value],
) -> std::result::Result<Option<Value>, Fault> {
    let Some(inbox) = inbox else {
        return Ok(None);
    };
    if let Some(index) = messages.iter().position(|message| message["id"] == inbox) {
        return Ok(newest_terminal(&messages[..index], run.started_at_ms).cloned());
    }
    let prompt = data(
        app,
        project,
        &format!("/api/session/{}/message/{inbox}", run.session),
    )
    .await?;
    let since = prompt["time"]["created"]
        .as_i64()
        .map(|created| created.max(run.started_at_ms))
        .unwrap_or(run.started_at_ms);
    let idles = data(
        app,
        project,
        &format!(
            "/api/session/{}/message?type=idle&order=desc&limit=10",
            run.session
        ),
    )
    .await?;
    Ok(newest_terminal(array(&idles)?, since).cloned())
}

fn newest_terminal(messages: &[Value], since_ms: i64) -> Option<&Value> {
    messages
        .iter()
        .find(|message| terminal_idle_at(message, since_ms))
}

fn terminal_idle_at(message: &Value, since_ms: i64) -> bool {
    message["type"] == "idle"
        && matches!(
            message["outcome"].as_str(),
            Some("succeeded" | "failed" | "interrupted")
        )
        && message["time"]["created"]
            .as_i64()
            .is_some_and(|created| created >= since_ms)
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(super) async fn fault(app: &App) -> std::result::Result<(), Fault> {
    let Some(config) = app.schedule.clone() else {
        return Ok(());
    };
    with_gate(app,move|gate|{
        let rows=gate.connection().prepare(
            "SELECT s.run_id,s.evidence,c.project,c.session,c.repository FROM scheduled_runs s
             JOIN coordinator_runs c ON c.run_id=s.run_id WHERE s.result IS NULL")
            .map_err(|_|storage_fault())?.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,
                r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?)))
            .map_err(|_|storage_fault())?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|storage_fault())?;
        for (run,evidence,project,session,repository) in rows {
            let mut evidence:Value=serde_json::from_str(&evidence).map_err(|_|storage_fault())?;
            let now=now_ms()?;
            if let Some(first)=evidence["reconcile_fault_ms"].as_i64() {
                if now.saturating_sub(first)>=30_000 {
                    gate.request_stop(Path::new(&repository),&session).map_err(|_|storage_fault())?;
                    crate::outbox::finish(gate,&config,&run,&json!({
                        "run_id":run,"project":project,"session_id":if session.is_empty(){Value::Null}else{json!(session)},
                        "status":"NEEDS_REVIEW","reason":"reconciliation_unavailable_30_seconds_stop_unverified",
                        "stop_verified":false,"checks":evidence["checks"],"artifacts":[],"git":null
                    }),now).map_err(|_|storage_fault())?;
                }
            }else{
                evidence["reconcile_fault_ms"]=json!(now);
                gate.connection().execute("UPDATE scheduled_runs SET evidence=?2 WHERE run_id=?1",params![run,evidence.to_string()])
                    .map_err(|_|storage_fault())?;
            }
        }
        Ok(())
    }).await
}

pub(super) async fn healthy(app: &App) -> std::result::Result<(), Fault> {
    with_gate(app,|gate|{
        gate.connection().execute("UPDATE scheduled_runs SET evidence=json_remove(evidence,'$.reconcile_fault_ms') WHERE result IS NULL AND json_type(evidence,'$.reconcile_fault_ms') IS NOT NULL",[])
            .map_err(|_|storage_fault())?;
        Ok(())
    }).await
}

fn verification_command(
    check: &crate::config::Verification,
    run: &str,
    index: usize,
) -> std::result::Result<String, Fault> {
    if !run.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(storage_fault());
    }
    let directory = check.directory.to_str().ok_or_else(storage_fault)?;
    let program = check.program.to_str().ok_or_else(storage_fault)?;
    let args = check
        .args
        .iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(format!(
        "cd {} && {} {} # autocal-{run}-{index}",
        quote(directory),
        quote(program),
        args
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verification_quotes_config_arguments_without_event_text() {
        let check = crate::config::Verification {
            program: "/usr/bin/printf".into(),
            args: vec!["'; touch BAD; '".into()],
            directory: "/a b".into(),
            expected_exit: 0,
            artifacts: vec![],
        };
        assert_eq!(
            verification_command(&check, "a1", 0).unwrap(),
            "cd '/a b' && '/usr/bin/printf' ''\\''; touch BAD; '\\''' # autocal-a1-0"
        );
    }

    #[test]
    fn preflight_enforces_exit_status_and_stdout() {
        let passing = crate::config::Preflight {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf 'state: ready\\n'".into()],
            expected_exit: 0,
            stdout_contains: vec!["state: ready".into()],
        };
        let result = run_preflight(&[passing]).unwrap();
        assert_eq!(result[0]["passed"], true);
        let failing = crate::config::Preflight {
            program: "/usr/bin/false".into(),
            args: vec![],
            expected_exit: 0,
            stdout_contains: vec![],
        };
        let result = run_preflight(&[failing]).unwrap();
        assert_eq!(result[0]["passed"], false);
        let wrong_output = crate::config::Preflight {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf 'no-daemon\\n'".into()],
            expected_exit: 0,
            stdout_contains: vec!["state: ready".into()],
        };
        let result = run_preflight(&[wrong_output]).unwrap();
        assert_eq!(result[0]["passed"], false);
    }

    #[test]
    fn document_key_ignores_query_fragment_and_trailing_slash() {
        assert_eq!(
            document_key("https://x.test/posts/1/?ref=feed#top"),
            "https://x.test/posts/1"
        );
        assert_eq!(
            document_key("https://x.test/posts/1"),
            "https://x.test/posts/1"
        );
    }

    #[test]
    fn document_status_matches_the_navigation_response() {
        let entries = json!({"entries":[
            {"kind":"response","resource_type":"Script","url":"https://x.test/posts/1","status":200},
            {"kind":"response","resource_type":"Document","url":"https://x.test/posts/1?ref=feed","status":200}
        ]});
        assert_eq!(
            document_status(&entries, "https://x.test/posts/1/"),
            Some(200)
        );
        assert_eq!(document_status(&entries, "https://x.test/posts/2"), None);
    }

    #[test]
    fn local_prefix_bypasses_sandbox_for_the_direct_workspace() {
        let mut project = crate::config::Project {
            directory: "/tmp/direct".into(),
            sandbox: true,
            verification_version: "direct-v1".into(),
            verification: vec![],
            covered_instructions: vec![],
            run_budget_seconds: 900,
            preflight: vec![],
            publish: None,
            executor: None,
        };
        let mut instruction = Instruction {
            start_ms: 0,
            project: crate::config::DIRECT_ALIAS.into(),
            summary: "task".into(),
            text: "task".into(),
            local: false,
            attachments: vec![],
        };
        assert!(sandboxed(&project, &instruction));
        instruction.local = true;
        assert!(!sandboxed(&project, &instruction));
        project.sandbox = false;
        instruction.local = false;
        instruction.project = "demo".into();
        assert!(!sandboxed(&project, &instruction));
        instruction.project = crate::config::DIRECT_ALIAS.into();
        assert!(sandboxed(&project, &instruction));
    }

    #[test]
    fn terminal_lookup_tolerates_a_bounded_snapshot_window() {
        let window = vec![
            serde_json::json!({"id":"idle","type":"idle","outcome":"succeeded","time":{"created":500}}),
            serde_json::json!({"id":"shell","type":"shell","time":{"created":400}}),
        ];
        assert_eq!(
            newest_terminal(&window, 100).map(|message| message["id"].clone()),
            Some(serde_json::json!("idle"))
        );
        // An idle created before this run started must not terminate it.
        assert!(newest_terminal(&window, 501).is_none());
        let non_terminal = vec![
            serde_json::json!({"id":"a","type":"assistant","time":{"created":500}}),
            serde_json::json!({"id":"b","type":"idle","outcome":null,"time":{"created":500}}),
        ];
        assert!(newest_terminal(&non_terminal, 100).is_none());
    }

    #[test]
    fn publish_outcome_separates_finished_from_verified_publication() {
        assert_eq!(
            publish_outcome(None, &json!({"finished": true})),
            ("FINISHED", "finished_without_publication")
        );
        assert_eq!(
            publish_outcome(None, &json!({"finished": false})),
            ("SUCCEEDED", "published_urls_verified")
        );
        assert_eq!(
            publish_outcome(Some("publish_result_empty"), &json!({"finished": true})),
            ("UNVERIFIED", "publish_result_empty")
        );
    }

    #[test]
    fn published_entries_accept_strings_and_objects() {
        assert_eq!(
            published_entry(&json!("https://www.youtube.com/watch?v=abc")),
            ("https://www.youtube.com/watch?v=abc", "youtube")
        );
        assert_eq!(
            published_entry(&json!({"platform":"medium","url":"https://example.com/post"})),
            ("https://example.com/post", "medium")
        );
        assert_eq!(
            published_entry(&json!({"url":"https://youtu.be/abc"})),
            ("https://youtu.be/abc", "youtube")
        );
        assert_eq!(
            published_entry(&json!({"platform":"", "url":"https://x.com/user/status/1"})),
            ("https://x.com/user/status/1", "x")
        );
        assert_eq!(published_entry(&json!({})), ("", "unknown"));
        assert_eq!(published_entry(&json!(42)), ("", "unknown"));
    }

    #[test]
    fn slack_permalinks_resolve_to_the_verifiable_app_channel() {
        assert_eq!(
            slack_target(
                "https://sales-enablement-all.slack.com/archives/C04UW3XGBQU/p1797467840x00002?thread_ts=1796236707.441359&cid=C04UW3XGBQU"
            ),
            Some(SlackTarget::Archive {
                host: "sales-enablement-all.slack.com".into(),
                channel: "C04UW3XGBQU".into(),
            })
        );
        assert_eq!(
            slack_target(
                "https://sales-enablement-all.slack.com/messages/C012N3B6800/1797467975x00002?thread_ts=1794912743.377329"
            ),
            Some(SlackTarget::Archive {
                host: "sales-enablement-all.slack.com".into(),
                channel: "C012N3B6800".into(),
            })
        );
        assert_eq!(
            slack_target(
                "https://app.slack.com/client/TLR3VDXN2/C011HFQDYEB/thread/C011HFQDYEB-1795533722.628289"
            ),
            Some(SlackTarget::App(
                "https://app.slack.com/client/TLR3VDXN2/C011HFQDYEB".into()
            ))
        );
        assert_eq!(
            slack_target("https://www.linkedin.com/feed/update/urn:li:activity:1"),
            None
        );
        assert_eq!(
            platform_for_url("https://sales-enablement-all.slack.com/archives/C1/p1"),
            "slack"
        );
    }

    #[tokio::test]
    async fn finished_result_without_published_urls_skips_the_browser() {
        let root = tempfile::tempdir().unwrap();
        let publish = crate::config::Publish {
            result_file: root
                .path()
                .join("autocal-results/{run}/autocal-result.json")
                .to_string_lossy()
                .into_owned()
                .into(),
            expected_status: 200,
            url_contains: vec![],
            page_contains: vec![],
        };
        let run = "run1";
        let directory = root.path().join("autocal-results").join(run);
        result_directory(&publish, root.path(), run).unwrap();
        std::fs::write(
            directory.join("autocal-result.json"),
            br#"{"finished":true,"published":[],"drafts":[]}"#,
        )
        .unwrap();
        let (evidence, reason) =
            review_publish(root.path(), &publish, "test-scope", None, run).await;
        assert_eq!(reason, None);
        assert_eq!(evidence["finished"], true);
        assert_eq!(evidence["checks"], json!([]));
        assert_eq!(
            evidence["result_file"].as_str().unwrap(),
            directory.join("autocal-result.json").to_str().unwrap()
        );
    }

    #[test]
    fn result_directory_is_created_private_and_outside_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let publish = crate::config::Publish {
            result_file: root
                .path()
                .join("results/{run}/autocal-result.json")
                .to_string_lossy()
                .into_owned()
                .into(),
            expected_status: 200,
            url_contains: vec![],
            page_contains: vec![],
        };
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        result_directory(&publish, &workspace, "run1").unwrap();
        let directory = root.path().join("results").join("run1");
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&directory).unwrap().permissions(),
        );
        assert_eq!(mode & 0o077, 0);
        assert!(!workspace.join("autocal-result.json").exists());
    }
}
