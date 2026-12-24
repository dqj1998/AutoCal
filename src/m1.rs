use crate::calendar::{AccessRule, Calendar, Event, Page, PatchError};
use crate::config::Config;
use crate::discovery::{Ledger, claim_candidates, discover};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    events: Vec<Event>,
    access: Vec<AccessRule>,
}

struct LocalCalendar(RefCell<Fixture>);

impl Calendar for LocalCalendar {
    async fn access(&self, _calendar: &str) -> Result<Vec<AccessRule>, String> {
        Ok(self.0.borrow().access.clone())
    }

    async fn list(&self, _calendar: &str, _: i64, _: i64, _: Option<&str>) -> Result<Page, String> {
        Ok(Page {
            items: self.0.borrow().events.clone(),
            next_page_token: None,
        })
    }

    async fn get(&self, _calendar: &str, id: &str) -> Result<Event, String> {
        self.0
            .borrow()
            .events
            .iter()
            .find(|event| event.id == id)
            .cloned()
            .ok_or_else(|| "fixture_event_missing".into())
    }

    async fn claim(
        &self,
        _calendar: &str,
        event: &Event,
        properties: BTreeMap<String, String>,
        description: &str,
    ) -> Result<(), PatchError> {
        let mut fixture = self.0.borrow_mut();
        let current = fixture
            .events
            .iter_mut()
            .find(|item| item.id == event.id)
            .ok_or(PatchError::Rejected(404))?;
        if current.etag != event.etag {
            return Err(PatchError::Conflict);
        }
        current.description = description.into();
        current.extended_properties.private = properties;
        current.etag.push_str("-claimed");
        Ok(())
    }
}

pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let (command, config_path) = match args {
        [command, config, ..] => (command.as_str(), config),
        _ => return Err(usage().into()),
    };
    let config = Config::load(Path::new(config_path))?;
    if command == "check" && args.len() == 2 {
        println!("M1 configuration valid; no credentials read, network requests or execution.");
        return Ok(());
    }
    let _lock = crate::supervisor::exclusive_lock(&config.state_directory)
        .map_err(|_| "M1 state unavailable or another instance owns it")?;
    let ledger = Ledger::open(&config)?;
    if command == "inspect" && args.len() == 2 {
        println!("{}", ledger.report(&config.calendar_id)?);
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "M1 runtime unavailable")?;
    match (command, args) {
        ("simulate", [_, _, fixture, now]) => {
            ledger.bind_transport("synthetic-local")?;
            let now: i64 = now
                .parse()
                .map_err(|_| "simulate requires UTC milliseconds")?;
            let metadata = std::fs::metadata(fixture).map_err(|_| "fixture unavailable")?;
            if metadata.len() > 8 * 1024 * 1024 {
                return Err("fixture too large".into());
            }
            let fixture: Fixture =
                serde_json::from_slice(&std::fs::read(fixture).map_err(|_| "fixture read failed")?)
                    .map_err(|_| "invalid fixture")?;
            let calendar = LocalCalendar(RefCell::new(fixture));
            runtime.block_on(async {
                for calendar_id in config.calendar_ids() {
                    discover(&calendar, &calendar_id, &config, &ledger, now).await?;
                    claim_candidates(&calendar, &calendar_id, &config, &ledger, || Ok(now)).await?;
                }
                Ok::<_, String>(())
            })?;
        }
        ("scan-claim", [_, _, approval, token_file])
            if approval == "--calendar-access-approved" =>
        {
            ledger.bind_transport("google-calendar-v3")?;
            let token = String::from_utf8(crate::config::private_file(Path::new(token_file))?)
                .map_err(|_| "access token must be UTF-8")?;
            let calendar = crate::calendar::GoogleCalendar::new(token.trim().to_owned())?;
            runtime.block_on(async {
                for calendar_id in config.calendar_ids() {
                    discover(
                        &calendar,
                        &calendar_id,
                        &config,
                        &ledger,
                        ledger.clock_now()?,
                    )
                    .await?;
                    claim_candidates(&calendar, &calendar_id, &config, &ledger, || {
                        ledger.clock_now()
                    })
                    .await?;
                }
                Ok::<_, String>(())
            })?;
        }
        ("scan-claim", [_, _, approval]) if approval == "--calendar-access-approved" => {
            ledger.bind_transport("google-calendar-v3")?;
            runtime.block_on(async {
                let token = config
                    .oauth
                    .as_ref()
                    .ok_or("oauth_configuration_required")?
                    .access_token()
                    .await?;
                let calendar = crate::calendar::GoogleCalendar::new(token)?;
                for calendar_id in config.calendar_ids() {
                    discover(
                        &calendar,
                        &calendar_id,
                        &config,
                        &ledger,
                        ledger.clock_now()?,
                    )
                    .await?;
                    claim_candidates(&calendar, &calendar_id, &config, &ledger, || {
                        ledger.clock_now()
                    })
                    .await?;
                }
                Ok::<_, String>(())
            })?;
        }
        _ => return Err(usage().into()),
    }
    println!("{}", ledger.report(&config.calendar_id)?);
    Ok(())
}

fn usage() -> &'static str {
    "Usage: autocal m1 check|inspect <private-config.json> | simulate <private-config.json> <fixture.json> <utc-ms> | scan-claim <private-config.json> --calendar-access-approved <private-access-token-file>"
}
