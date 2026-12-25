//! Explicitly bounded, non-executing Calendar acceptance; never a general scanner.
use crate::calendar::{Calendar, GoogleCalendar, PatchError};
use crate::config::{Config, Result};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) fn run(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    let credentials = config
        .oauth
        .as_ref()
        .ok_or("oauth_configuration_required")?;
    let directory = credentials
        .token_file
        .parent()
        .ok_or("oauth_parent_missing")?;
    let created: Value = serde_json::from_slice(&crate::config::private_file(
        &directory.join("calendar-created.json"),
    )?)
    .map_err(|_| "permanent_calendar_receipt_invalid")?;
    if created["calendar_id"] != config.calendar_id {
        return Err("only_previously_created_selected_calendar_is_approved".into());
    }
    let _lock = crate::supervisor::exclusive_lock(&directory.join("acceptance-lock"))
        .map_err(|_| "calendar_acceptance_busy")?;
    let receipt_path = directory.join("calendar-event-acceptance.json");
    let mut receipt: Value = if receipt_path.exists() {
        serde_json::from_slice(&crate::config::private_file(&receipt_path)?)
            .map_err(|_| "calendar_acceptance_receipt_invalid")?
    } else {
        let ledger = crate::discovery::Ledger::open(&config)?;
        let mut events = vec![];
        for index in 0..3 {
            let nonce: String = ledger
                .gate
                .connection()
                .query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))
                .map_err(|_| "acceptance_nonce_failed")?;
            events.push(json!({"id":format!("autocal{nonce}"),"nonce":nonce,"index":index,"creation":"NOT_STARTED","checks":"PENDING"}));
        }
        let receipt = json!({"calendar_id":config.calendar_id,"budget":3,"events":events,"status":"IN_PROGRESS","execution_permitted":false});
        crate::auth::durable_json(&receipt_path, &receipt)?;
        receipt
    };
    if receipt["calendar_id"] != config.calendar_id
        || receipt["budget"] != 3
        || receipt["events"]
            .as_array()
            .is_none_or(|events| events.len() != 3)
    {
        return Err("calendar_acceptance_budget_or_identity_mismatch".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "acceptance_runtime_failed")?;
    runtime.block_on(async{
        let token=credentials.access_token().await?;
        let calendar=GoogleCalendar::new(token)?;
        crate::discovery::access_allowed(&config,&config.calendar_id,&calendar.access(&config.calendar_id).await?)?;
        for index in 0..3 {
            let id=receipt["events"][index]["id"].as_str().ok_or("acceptance_id_missing")?.to_owned();
            let nonce=receipt["events"][index]["nonce"].as_str().ok_or("acceptance_nonce_missing")?.to_owned();
            if id!=format!("autocal{nonce}") || nonce.len()!=32 || !nonce.bytes().all(|b|b.is_ascii_hexdigit()) {
                return Err("acceptance_allowlist_invalid".into());
            }
            if receipt["events"][index]["creation"]=="NOT_STARTED" {
                receipt["events"][index]["creation"]=json!("INTENT");
                crate::auth::durable_json(&receipt_path,&receipt)?;
                let now=crate::clock::sample().map_err(|_|"acceptance_clock_failed")?.wall_ms;
                let start=chrono::DateTime::from_timestamp_millis(now-60_000).ok_or("acceptance_time_invalid")?.to_rfc3339();
                let end=chrono::DateTime::from_timestamp_millis(now+240_000).ok_or("acceptance_time_invalid")?.to_rfc3339();
                calendar.insert_acceptance(&config.calendar_id,&json!({
                    "id":id,"summary":format!("AUTOCAL NON-EXECUTING ACCEPTANCE {}",index+1),
                    "description":format!("Synthetic authorized API acceptance only. Never execute. Nonce: {nonce}"),
                    "start":{"dateTime":start,"timeZone":"Asia/Tokyo"},
                    "end":{"dateTime":end,"timeZone":"Asia/Tokyo"},
                    "reminders":{"useDefault":false,"overrides":[]},
                    "extendedProperties":{"private":{"autocal.acceptance":"non-executing","autocal.acceptance_nonce":nonce}}
                })).await?;
            }
            let event=calendar.get(&config.calendar_id,&id).await?;
            if event.extended_properties.private.get("autocal.acceptance_nonce")!=Some(&nonce)
                || event.extended_properties.private.get("autocal.acceptance").map(String::as_str)!=Some("non-executing")
                || !event.attendees.is_empty()
                || event.organizer.email!=config.calendar_id
                || !event.organizer.is_self
                || !config.allowed_writers.contains(&event.creator.email) {
                return Err("acceptance_event_identity_or_origin_not_verified_no_write".into());
            }
            receipt["events"][index]["creation"]=json!("CONFIRMED");
            crate::auth::durable_json(&receipt_path,&receipt)?;
            if receipt["events"][index]["checks"]=="PASSED" {continue;}
            // A stopped prior attempt is GET-only: no ambiguous claim/result write is replayed.
            if receipt["events"][index]["checks"]!="PENDING" {
                return Err("acceptance_write_previously_attempted_inspect_receipt_no_resubmit".into());
            }
            receipt["events"][index]["checks"]=json!("CLAIM_INTENT");
            crate::auth::durable_json(&receipt_path,&receipt)?;
            let mut props=event.extended_properties.private.clone();
            props.extend(BTreeMap::from([
                ("autocal.run_id".into(),nonce.clone()),("autocal.claimant".into(),config.claimant.clone()),
                ("autocal.state".into(),"CLAIMED".into())
            ]));
            let claim=calendar.claim(&config.calendar_id,&event,props.clone(),&event.description).await;
            if !matches!(claim,Ok(())|Err(PatchError::Unknown)) {return Err("acceptance_claim_rejected".into());}
            let claimed=calendar.get(&config.calendar_id,&id).await?;
            if claimed.extended_properties.private.get("autocal.run_id")!=Some(&nonce)
                || claimed.description!=event.description {return Err("acceptance_claim_readback_mismatch".into());}
            receipt["events"][index]["claim_verified"]=json!(true);
            // The stale If-Match is intentionally sent only to this owned, allowlisted test ID.
            if !matches!(calendar.claim(&config.calendar_id,&event,props,&event.description).await,Err(PatchError::Conflict)) {
                return Err("acceptance_expected_stale_etag_412".into());
            }
            receipt["events"][index]["stale_etag_412"]=json!(true);
            let current=calendar.get(&config.calendar_id,&id).await?;
            let mut props=current.extended_properties.private.clone();
            props.insert("autocal.state".into(),"ACCEPTANCE_COMPLETE_NON_EXECUTING".into());
            let report="API acceptance complete: conditional claim/readback and stale ETag 412 verified. No task, model or Telegram execution. This marked event is intentionally retained.";
            let description=crate::outbox::merge_description(&current.description,report)?;
            receipt["events"][index]["checks"]=json!("RESULT_INTENT");
            crate::auth::durable_json(&receipt_path,&receipt)?;
            match calendar.result(&config.calendar_id,&current,&description,props,None).await {
                Ok(())|Err(PatchError::Unknown)=>{},
                _=>return Err("acceptance_terminal_result_rejected".into()),
            }
            let terminal=calendar.get(&config.calendar_id,&id).await?;
            if terminal.description!=description || terminal.extended_properties.private.get("autocal.state").map(String::as_str)!=Some("ACCEPTANCE_COMPLETE_NON_EXECUTING") {
                return Err("acceptance_result_readback_unconfirmed".into());
            }
            receipt["events"][index]["checks"]=json!("PASSED");
            crate::auth::durable_json(&receipt_path,&receipt)?;
        }
        receipt["status"]=json!("PASSED_BOUNDED_API_ONLY");
        crate::auth::durable_json(&receipt_path,&receipt)?;
        println!("{}",json!({"status":"PASSED_BOUNDED_API_ONLY","events_created_or_reconciled":3,
            "events_deleted":0,"calendar_deleted":false,"model_calls":0,"telegram_calls":0,
            "claims_readback_stale_etag_result_preservation":true,
            "recurrence_shared_invitation_live_acceptance":"not_performed"}));
        Ok(())
    })
}
