use super::*;
use crate::calendar::{AccessScope, EventTime, Identity, Page};
use crate::config::Verification;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

const NOW: i64 = 1_800_000_000_000;

#[test]
fn acceptance_scope_cannot_be_removed_or_changed_on_restart() {
    let (_root, mut config, ledger) = fixture();
    drop(ledger);
    config.acceptance_window = Some(crate::window::Window {
        approval_directory: config.state_directory.clone(),
        nonce: "a".repeat(32),
        event_ids: vec!["one".into(), "two".into()],
        execution_event: "one".into(),
        project: "demo".into(),
    });
    assert!(
        matches!(Ledger::open(&config),Err(reason) if reason=="acceptance_scope_cannot_change_for_existing_state")
    );
    let mut scoped = event("one", NOW);
    assert!(validate(&config, &config.calendar_id, &scoped).is_err());
    scoped
        .extended_properties
        .private
        .insert("autocal.a9_nonce".into(), "a".repeat(32));
    assert!(validate(&config, &config.calendar_id, &scoped).is_ok());
    scoped.id = "two".into();
    assert!(
        matches!(validate(&config,&config.calendar_id,&scoped),Err(reason) if reason=="acceptance_report_only_event")
    );
    scoped.id = "unrelated".into();
    assert!(validate(&config, &config.calendar_id, &scoped).is_err());
}

#[test]
fn attachment_metadata_is_carried_into_the_instruction() {
    let (_root, config, _ledger) = fixture();
    let mut event = event("attachment", NOW);
    event.attachments = vec![
        crate::calendar::Attachment {
            file_url: "https://drive.example/plan".into(),
            title: "plan.pdf".into(),
            mime_type: "application/pdf".into(),
            file_id: "abc_123".into(),
        },
        crate::calendar::Attachment::default(),
    ];
    let (instruction, _) = validate(&config, &config.calendar_id, &event).unwrap();
    assert_eq!(instruction.attachments.len(), 1);
    assert_eq!(instruction.attachments[0].file_id, "abc_123");
    assert_eq!(instruction.attachments[0].title, "plan.pdf");
}

#[test]
fn events_without_an_alias_route_to_the_direct_workspace() {
    let (_root, mut config, _ledger) = fixture();
    let mut direct = config.projects.get("demo").cloned().unwrap();
    direct.sandbox = true;
    config
        .projects
        .insert(crate::config::DIRECT_ALIAS.into(), direct);
    let mut event = event("direct", NOW);
    event.summary = "Write a generic report".into();
    let (instruction, project) = validate(&config, &config.calendar_id, &event).unwrap();
    assert_eq!(instruction.project, crate::config::DIRECT_ALIAS);
    assert_eq!(instruction.summary, "Write a generic report");
    assert!(project.sandbox);
}

#[test]
fn empty_description_falls_back_to_the_title() {
    let (_root, config, _ledger) = fixture();
    let mut event = event("title-only", NOW);
    event.summary = "[demo] 清理HDD路径下及各个项目的旧发布包".into();
    event.description = String::new();
    let (instruction, project) = validate(&config, &config.calendar_id, &event).unwrap();
    assert_eq!(instruction.project, "demo");
    assert_eq!(instruction.summary, "清理HDD路径下及各个项目的旧发布包");
    assert_eq!(instruction.text, "清理HDD路径下及各个项目的旧发布包");
    assert_eq!(project.directory, config.projects["demo"].directory);

    event.summary = "Write a generic report".into();
    let mut direct = config.projects.get("demo").cloned().unwrap();
    direct.sandbox = true;
    let mut direct_config = config.clone();
    direct_config
        .projects
        .insert(crate::config::DIRECT_ALIAS.into(), direct);
    let (instruction, project) =
        validate(&direct_config, &direct_config.calendar_id, &event).unwrap();
    assert_eq!(instruction.project, crate::config::DIRECT_ALIAS);
    assert_eq!(instruction.text, "Write a generic report");
    assert!(project.sandbox);
}

#[test]
fn description_with_only_a_report_block_falls_back_to_the_title() {
    let (_root, config, _ledger) = fixture();
    let mut event = event("report-only", NOW);
    event.description = format!("{REPORT_START}old result{REPORT_END}");
    let (instruction, _) = validate(&config, &config.calendar_id, &event).unwrap();
    assert_eq!(instruction.text, "Test configured checks");
}

#[test]
fn local_prefix_is_case_insensitive_and_routes_to_unsandboxed_direct() {
    let (_root, config, _ledger) = fixture();
    let mut direct = config.projects.get("demo").cloned().unwrap();
    direct.sandbox = true;
    let mut direct_config = config.clone();
    direct_config
        .projects
        .insert(crate::config::DIRECT_ALIAS.into(), direct);
    for prefix in ["[local]", "[LOCAL]", "[Local]"] {
        let mut evt = event("local", NOW);
        evt.summary = format!("{prefix} 继续开发 AutoCal");
        evt.description = String::new();
        let (instruction, project) =
            validate(&direct_config, &direct_config.calendar_id, &evt).unwrap();
        assert_eq!(instruction.project, crate::config::DIRECT_ALIAS);
        assert_eq!(instruction.summary, "继续开发 AutoCal");
        assert_eq!(instruction.text, "继续开发 AutoCal");
        assert!(instruction.local);
        assert!(project.sandbox); // direct workspace still defaults sandboxed without [local]
    }
    let mut evt = event("local-with-description", NOW);
    evt.summary = "[LOCAL] 开发任务".into();
    evt.description = "Implement the change".into();
    let (instruction, _) = validate(&direct_config, &direct_config.calendar_id, &evt).unwrap();
    assert_eq!(instruction.summary, "开发任务");
    assert_eq!(instruction.text, "Implement the change");
    assert!(instruction.local);

    // The marker is not a normal project alias and requires the direct block.
    let mut evt = event("local-without-direct", NOW);
    evt.summary = "[local] 开发任务".into();
    assert!(matches!(
        validate(&config, &config.calendar_id, &evt),
        Err(reason) if reason == "unknown_project_alias"
    ));
    // A named alias never inherits local execution.
    let mut evt = event("named", NOW);
    evt.summary = "[demo] 开发任务".into();
    let (instruction, project) = validate(&config, &config.calendar_id, &evt).unwrap();
    assert!(!instruction.local);
    assert!(!project.sandbox);
}

#[test]
fn malformed_alias_still_requires_a_registered_alias() {
    let (_root, mut config, _ledger) = fixture();
    let direct = config.projects.get("demo").cloned().unwrap();
    config
        .projects
        .insert(crate::config::DIRECT_ALIAS.into(), direct);
    let mut event = event("malformed", NOW);
    event.summary = "[demo Write a report".into();
    assert!(
        matches!(validate(&config, &config.calendar_id, &event), Err(reason) if reason == "title_requires_registered_alias")
    );
}

#[test]
fn too_many_attachments_are_rejected_instead_of_silently_truncated() {
    let (_root, config, _ledger) = fixture();
    let mut event = event("attachments", NOW);
    event.attachments = (0..=crate::attachments::MAX_ATTACHMENTS)
        .map(|index| crate::calendar::Attachment {
            file_url: format!("https://drive.example/{index}"),
            title: format!("file-{index}.pdf"),
            mime_type: "application/pdf".into(),
            file_id: format!("id-{index}"),
        })
        .collect();
    assert!(
        matches!(validate(&config, &config.calendar_id, &event), Err(reason) if reason == "too_many_attachments")
    );
}

#[test]
fn explicitly_marked_acceptance_event_cannot_execute_even_with_valid_project_and_source() {
    let (_root, config, _ledger) = fixture();
    let mut event = event("acceptance", NOW);
    assert!(validate(&config, &config.calendar_id, &event).is_ok());
    event
        .extended_properties
        .private
        .insert("autocal.acceptance".into(), "non-executing".into());
    assert!(
        matches!(validate(&config,&config.calendar_id,&event),Err(reason) if reason=="acceptance_events_are_never_executable")
    );
}

#[test]
fn calendar_self_owner_requires_a_separate_approved_writer() {
    let (_root, config, _ledger) = fixture();
    let self_owner = AccessRule {
        role: "owner".into(),
        scope: AccessScope {
            kind: "user".into(),
            value: Some(config.calendar_id.clone()),
        },
    };
    assert!(
        access_allowed(
            &config,
            &config.calendar_id,
            std::slice::from_ref(&self_owner)
        )
        .is_err()
    );
    let human = AccessRule {
        role: "owner".into(),
        scope: AccessScope {
            kind: "user".into(),
            value: Some(config.allowed_writers[0].clone()),
        },
    };
    assert!(
        access_allowed(
            &config,
            &config.calendar_id,
            &[self_owner.clone(), human.clone()]
        )
        .is_ok()
    );
    let foreign = AccessRule {
        scope: AccessScope {
            kind: "user".into(),
            value: Some("foreign@example.com".into()),
        },
        ..self_owner.clone()
    };
    assert!(access_allowed(&config, &config.calendar_id, &[self_owner, human, foreign]).is_err());
}

#[tokio::test]
async fn additional_calendar_events_use_their_own_identity_and_ledger_key() {
    let (_root, mut config, ledger) = fixture();
    let second = "second@example.com".to_owned();
    config.additional_calendar_ids = vec![second.clone()];
    config.validate().unwrap();
    let mut scoped = event("second-event", NOW);
    scoped.organizer.email = second.clone();
    let fake = Fake::new(vec![scoped]);
    discover(&fake, &second, &config, &ledger, NOW)
        .await
        .unwrap();
    // The primary calendar's progress/ledger must remain untouched by the second calendar.
    assert!(
        ledger.report(&config.calendar_id).unwrap()["events"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    claim_candidates(&fake, &second, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    let recorded: String = ledger
        .gate
        .connection()
        .query_row(
            "SELECT phase FROM event_instances WHERE calendar_id=?1 AND event_id=?2",
            params![second, "second-event"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, "CLAIMED");
    // An event from one calendar is rejected if discovered on the other calendar.
    let mut wrong = event("wrong-calendar", NOW + 1_000);
    wrong.organizer.email = second;
    assert!(
        matches!(validate(&config, &config.calendar_id, &wrong), Err(reason) if reason == "event_source_not_allowed")
    );
}

fn event(id: &str, start: i64) -> Event {
    Event {
        id: id.into(),
        etag: "\"v1\"".into(),
        status: "confirmed".into(),
        summary: "[demo] Test configured checks".into(),
        description: "Run the checks".into(),
        start: EventTime {
            date_time: Some(
                chrono::DateTime::from_timestamp_millis(start)
                    .unwrap()
                    .to_rfc3339(),
            ),
            ..Default::default()
        },
        organizer: Identity {
            email: "tasks@example.com".into(),
            is_self: true,
        },
        creator: Identity {
            email: "owner@example.com".into(),
            is_self: false,
        },
        event_type: "default".into(),
        ..Default::default()
    }
}

fn fixture() -> (tempfile::TempDir, Config, Ledger) {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--quiet"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    let mut config = Config {
        oauth: None,
        service: None,
        acceptance_window: None,
        handoff_regression: None,
        backup: None,
        execution_mode: "trusted-account".into(),
        calendar_id: "tasks@example.com".into(),
        additional_calendar_ids: vec![],
        claimant: "test-machine".into(),
        state_directory: root.path().join("state"),
        allowed_writers: vec!["owner@example.com".into()],
        direct: None,
        browser_slots: vec![],
        projects: BTreeMap::from([(
            "demo".into(),
            Project {
                covered_instructions: vec![],
                executor: None,
                directory: repository.clone(),
                sandbox: false,
                verification_version: "v1".into(),
                run_budget_seconds: 900,
                preflight: vec![],
                publish: None,
                verification: vec![Verification {
                    program: "/usr/bin/true".into(),
                    args: vec![],
                    directory: repository,
                    expected_exit: 0,
                    artifacts: vec![],
                }],
            },
        )]),
    };
    config.validate().unwrap();
    let ledger = Ledger::open(&config).unwrap();
    (root, config, ledger)
}

struct Fake {
    events: RefCell<Vec<Event>>,
    listed: RefCell<Vec<Event>>,
    queries: RefCell<Vec<(i64, i64, Option<String>)>>,
    patches: Cell<usize>,
    mode: Cell<u8>,
    fail_page: Cell<bool>,
    fail_get: Cell<bool>,
    unapproved_writer: Cell<bool>,
}

impl Fake {
    fn new(events: Vec<Event>) -> Self {
        Self {
            listed: RefCell::new(events.clone()),
            events: RefCell::new(events),
            queries: RefCell::default(),
            patches: Cell::new(0),
            mode: Cell::new(0),
            fail_page: Cell::new(false),
            fail_get: Cell::new(false),
            unapproved_writer: Cell::new(false),
        }
    }
}

impl Calendar for Fake {
    async fn access(&self, _calendar: &str) -> Result<Vec<AccessRule>> {
        Ok(vec![AccessRule {
            role: "owner".into(),
            scope: AccessScope {
                kind: "user".into(),
                value: Some(
                    if self.unapproved_writer.get() {
                        "outsider@example.com"
                    } else {
                        "owner@example.com"
                    }
                    .into(),
                ),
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
        self.queries
            .borrow_mut()
            .push((lower, upper, page.map(str::to_owned)));
        let index = page
            .map(|value| value.parse::<usize>().unwrap())
            .unwrap_or(0);
        if index > 0 && self.fail_page.get() {
            return Err("synthetic_page_failure".into());
        }
        let listed = self.listed.borrow();
        Ok(Page {
            items: listed.get(index).cloned().into_iter().collect(),
            next_page_token: (index + 1 < listed.len()).then(|| (index + 1).to_string()),
        })
    }

    async fn get(&self, _calendar: &str, id: &str) -> Result<Event> {
        if self.fail_get.get() {
            return Err("synthetic_unknown_read".into());
        }
        self.events
            .borrow()
            .iter()
            .find(|event| event.id == id)
            .cloned()
            .ok_or_else(|| "missing".into())
    }

    async fn claim(
        &self,
        _calendar: &str,
        event: &Event,
        properties: BTreeMap<String, String>,
        description: &str,
    ) -> std::result::Result<(), PatchError> {
        self.patches.set(self.patches.get() + 1);
        match self.mode.get() {
            1 => return Err(PatchError::Conflict),
            2 => return Err(PatchError::Rejected(403)),
            3 => {
                self.fail_get.set(true);
                return Err(PatchError::Unknown);
            }
            _ => {}
        }
        let mut events = self.events.borrow_mut();
        let server = events
            .iter_mut()
            .find(|server| server.id == event.id)
            .unwrap();
        assert_eq!(server.etag, event.etag);
        server.description = description.into();
        server.extended_properties.private = properties;
        server.etag = "\"v2\"".into();
        if self.mode.get() == 5 {
            server.description = "edited after conditional patch".into();
        }
        if self.mode.get() == 6 {
            self.fail_get.set(true);
            return Err(PatchError::Unknown);
        }
        if self.mode.get() == 4 {
            Err(PatchError::Unknown)
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn post_claim_user_or_config_changes_never_clear_review_or_repatch() {
    for mode in [5, 6] {
        let (_root, mut config, ledger) = fixture();
        let fake = Fake::new(vec![event("original", NOW)]);
        discover(&fake, &config.calendar_id, &config, &ledger, NOW)
            .await
            .unwrap();
        fake.mode.set(mode);
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
            .await
            .unwrap();
        assert_eq!(phase(&ledger, &config, "original"), "NEEDS_REVIEW");
        fake.fail_get.set(false);
        if mode == 6 {
            config
                .projects
                .get_mut("demo")
                .unwrap()
                .verification_version = "v2".into();
        }
        drop(ledger);
        let ledger = Ledger::open(&config).unwrap();
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW + 1))
            .await
            .unwrap();
        assert_eq!(phase(&ledger, &config, "original"), "NEEDS_REVIEW");
        assert_eq!(fake.patches.get(), 1);
    }
}

fn phase(ledger: &Ledger, config: &Config, id: &str) -> String {
    ledger.report(&config.calendar_id).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["event_id"] == id)
        .unwrap()["phase"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn pagination_restart_boundaries_overlap_and_long_event_filter() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![
        event("due", NOW),
        event("boundary", NOW - LATE_MS),
        event("future", NOW + 1000),
        event("old_long", NOW - LATE_MS - 1),
    ]);
    fake.fail_page.set(true);
    assert!(
        discover(&fake, &config.calendar_id, &config, &ledger, NOW)
            .await
            .is_err()
    );
    assert_eq!(ledger.progress(&config.calendar_id).unwrap(), None);
    drop(ledger);
    let ledger = Ledger::open(&config).unwrap();
    fake.fail_page.set(false);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(
        ledger.report(&config.calendar_id).unwrap()["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(phase(&ledger, &config, "due"), "CLAIMED");
    assert_eq!(phase(&ledger, &config, "boundary"), "CLAIMED");
    {
        let claimed = fake.events.borrow();
        let due = claimed.iter().find(|event| event.id == "due").unwrap();
        assert!(due.description.starts_with("Run the checks"));
        assert!(due.description.contains("AutoCal CLAIMED"));
        assert!(due.description.contains("Project: demo"));
    }
    assert_eq!(
        fake.queries.borrow()[0],
        (NOW - LATE_MS - 1000, NOW + 1000, None)
    );
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(fake.patches.get(), 2);
}

#[tokio::test]
async fn waking_preserves_unscanned_history_and_discovers_late_created_events() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    let after_sleep = NOW + 45 * 60 * 1000;
    let events = vec![
        event("during_sleep", NOW + 1000),
        event("late_created", after_sleep - 5 * 60 * 1000),
    ];
    *fake.events.borrow_mut() = events.clone();
    *fake.listed.borrow_mut() = events;
    discover(&fake, &config.calendar_id, &config, &ledger, after_sleep)
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "during_sleep"), "MISSED");
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || {
        Ok(after_sleep)
    })
    .await
    .unwrap();
    assert_eq!(phase(&ledger, &config, "late_created"), "CLAIMED");
    assert_eq!(fake.queries.borrow()[1].0, NOW - 1000);
}

#[tokio::test]
async fn multiday_backlog_segments_and_recurring_instance_ids_remain_independent() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    fake.queries.borrow_mut().clear();
    let later = NOW + 3 * SEGMENT_MS;
    let mut cancelled = event("series_cancelled_instance", later);
    cancelled.status = "cancelled".into();
    let events = vec![
        event("series_old_instance", NOW + 1000),
        event("series_due_instance", later),
        cancelled,
    ];
    *fake.events.borrow_mut() = events.clone();
    *fake.listed.borrow_mut() = events;
    discover(&fake, &config.calendar_id, &config, &ledger, later)
        .await
        .unwrap();
    let bounds: Vec<_> = fake
        .queries
        .borrow()
        .iter()
        .filter(|(_, _, page)| page.is_none())
        .map(|(lower, upper, _)| (*lower, *upper))
        .collect();
    assert_eq!(
        bounds,
        vec![
            (NOW - 1000, NOW + SEGMENT_MS + 1000),
            (NOW + SEGMENT_MS - 1000, NOW + 2 * SEGMENT_MS + 1000),
            (NOW + 2 * SEGMENT_MS - 1000, later + 1000),
        ]
    );
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(later))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "series_old_instance"), "MISSED");
    assert_eq!(phase(&ledger, &config, "series_due_instance"), "CLAIMED");
    assert_eq!(
        phase(&ledger, &config, "series_cancelled_instance"),
        "CANCELLED"
    );
    assert_eq!(fake.patches.get(), 1);
}

#[tokio::test]
async fn blank_cancelled_series_tombstones_are_ignored() {
    let (_root, config, ledger) = fixture();
    let mut ghost = event("series_ghost", NOW);
    ghost.status = "cancelled".into();
    ghost.summary = "CANCELLED".into();
    ghost.description = String::new();
    let mut real = event("series_real_cancel", NOW);
    real.status = "cancelled".into();
    let fake = Fake::new(vec![ghost, real]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    let report = ledger.report(&config.calendar_id).unwrap();
    let events = report["events"].as_array().unwrap();
    assert!(!events.iter().any(|row| row["event_id"] == "series_ghost"));
    assert_eq!(phase(&ledger, &config, "series_real_cancel"), "CANCELLED");
}

#[tokio::test]
async fn lost_claim_response_is_verified_but_ambiguous_intent_is_never_repatched() {
    for mode in [3, 4] {
        let (_root, config, ledger) = fixture();
        let fake = Fake::new(vec![event("original", NOW)]);
        discover(&fake, &config.calendar_id, &config, &ledger, NOW)
            .await
            .unwrap();
        fake.mode.set(mode);
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
            .await
            .unwrap();
        assert_eq!(
            phase(&ledger, &config, "original"),
            if mode == 3 { "NEEDS_REVIEW" } else { "CLAIMED" }
        );
        drop(ledger);
        let ledger = Ledger::open(&config).unwrap();
        fake.fail_get.set(false);
        fake.mode.set(0);
        discover(&fake, &config.calendar_id, &config, &ledger, NOW + 1)
            .await
            .unwrap();
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW + 1))
            .await
            .unwrap();
        assert_eq!(fake.patches.get(), 1);
    }
}

#[tokio::test]
async fn etag_conflict_and_unwritable_calendar_never_claim_and_user_edits_are_refreshed() {
    for mode in [1, 2] {
        let (_root, config, ledger) = fixture();
        let fake = Fake::new(vec![event("original", NOW)]);
        discover(&fake, &config.calendar_id, &config, &ledger, NOW)
            .await
            .unwrap();
        fake.mode.set(mode);
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
            .await
            .unwrap();
        assert_eq!(phase(&ledger, &config, "original"), "CANDIDATE");
        fake.events.borrow_mut()[0].description =
            format!("New user instruction\n{REPORT_START}old result{REPORT_END}");
        fake.events.borrow_mut()[0]
            .extended_properties
            .private
            .insert("user.key".into(), "preserved".into());
        fake.mode.set(0);
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW + 1))
            .await
            .unwrap();
        assert_eq!(phase(&ledger, &config, "original"), "CLAIMED");
        assert_eq!(
            fake.events.borrow()[0].extended_properties.private["user.key"],
            "preserved"
        );
        let snapshot: String = ledger
            .gate
            .connection()
            .query_row("SELECT snapshot FROM event_instances", [], |row| row.get(0))
            .unwrap();
        assert!(snapshot.contains("New user instruction"));
        assert!(!snapshot.contains("old result"));
    }
}

#[tokio::test]
async fn reread_blocks_reschedule_cancellation_queue_expiry_and_foreign_claim() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![
        event("reschedule", NOW),
        event("cancel", NOW),
        event("expiry", NOW - LATE_MS),
        event("foreign", NOW),
    ]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    {
        let mut events = fake.events.borrow_mut();
        events[0].start = event("unused", NOW + 60_000).start;
        events[1].status = "cancelled".into();
        events[3]
            .extended_properties
            .private
            .insert("autocal.run_id".into(), "foreign".into());
    }
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW + 1))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "reschedule"), "CANDIDATE");
    assert_eq!(phase(&ledger, &config, "cancel"), "REJECTED");
    assert_eq!(phase(&ledger, &config, "expiry"), "MISSED");
    assert_eq!(phase(&ledger, &config, "foreign"), "BLOCKED");
    assert_eq!(fake.patches.get(), 0);
}

#[tokio::test]
async fn missed_event_is_revived_only_when_its_start_changes() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![event("retry", NOW)]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    ledger
        .gate
        .connection()
        .execute(
            "UPDATE event_instances SET phase='MISSED',reason='late_over_30_minutes',
           run_id='previous-run' WHERE event_id='retry'",
            [],
        )
        .unwrap();

    // Editing only the instruction must not resurrect a missed run.
    fake.events.borrow_mut()[0].description = "Edited instruction".into();
    *fake.listed.borrow_mut() = fake.events.borrow().clone();
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "retry"), "MISSED");
    let prior_run: String = ledger
        .gate
        .connection()
        .query_row(
            "SELECT run_id FROM event_instances WHERE event_id='retry'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(prior_run, "previous-run");

    // Moving the same event to a new start re-arms it under a fresh run.
    fake.events.borrow_mut()[0].start = event("unused", NOW - 60_000).start;
    *fake.listed.borrow_mut() = fake.events.borrow().clone();
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "retry"), "CANDIDATE");
    let cleared: Option<String> = ledger
        .gate
        .connection()
        .query_row(
            "SELECT run_id FROM event_instances WHERE event_id='retry'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cleared, None);

    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "retry"), "CLAIMED");
}

#[tokio::test]
async fn moved_event_with_own_terminal_markers_is_rearmed_and_cleaned() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![event("moved", NOW - 60_000)]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    ledger
        .gate
        .connection()
        .execute(
            "UPDATE event_instances SET phase='FAILED',reason='operator_retry',
           run_id='old-run' WHERE event_id='moved'",
            [],
        )
        .unwrap();
    {
        let mut events = fake.events.borrow_mut();
        let moved = &mut events[0];
        moved.start = event("unused", NOW).start;
        let private = &mut moved.extended_properties.private;
        private.insert("autocal.run_id".into(), "old-run".into());
        private.insert("autocal.claimant".into(), "test-machine".into());
        private.insert("autocal.state".into(), "FAILED".into());
        private.insert("autocal.result_run".into(), "old-run".into());
        private.insert("user.key".into(), "preserved".into());
    }
    *fake.listed.borrow_mut() = fake.events.borrow().clone();
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "moved"), "CANDIDATE");
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "moved"), "CLAIMED");
    let events = fake.events.borrow();
    let private = &events[0].extended_properties.private;
    assert_eq!(
        private.get("autocal.state").map(String::as_str),
        Some("CLAIMED")
    );
    assert_eq!(
        private.get("user.key").map(String::as_str),
        Some("preserved")
    );
    assert!(private.get("autocal.result_run").is_none());
    assert_ne!(
        private.get("autocal.run_id").map(String::as_str),
        Some("old-run")
    );
    assert_eq!(fake.patches.get(), 1);
}

#[tokio::test]
async fn moved_event_with_foreign_markers_stays_blocked() {
    let (_root, config, ledger) = fixture();
    let fake = Fake::new(vec![event("foreign-moved", NOW - 60_000)]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    {
        let mut events = fake.events.borrow_mut();
        let moved = &mut events[0];
        moved.start = event("unused", NOW).start;
        moved
            .extended_properties
            .private
            .insert("autocal.run_id".into(), "foreign-run".into());
        moved
            .extended_properties
            .private
            .insert("autocal.claimant".into(), "foreign-machine".into());
        moved
            .extended_properties
            .private
            .insert("autocal.state".into(), "CLAIMED".into());
    }
    *fake.listed.borrow_mut() = fake.events.borrow().clone();
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "foreign-moved"), "BLOCKED");
    assert_eq!(fake.patches.get(), 0);
}

#[tokio::test]
async fn moved_event_rearms_from_any_terminal_phase() {
    for prior_phase in [
        "MISSED",
        "REJECTED",
        "CANCELLED",
        "BLOCKED",
        "SUCCEEDED",
        "UNVERIFIED",
        "FAILED",
        "FINISHED",
        "NEEDS_REVIEW",
    ] {
        let (_root, config, ledger) = fixture();
        let fake = Fake::new(vec![event("terminal-moved", NOW - 60_000)]);
        discover(&fake, &config.calendar_id, &config, &ledger, NOW)
            .await
            .unwrap();
        ledger
            .gate
            .connection()
            .execute(
                "UPDATE event_instances SET phase=?1,reason='previous_terminal',
               run_id='previous-run' WHERE event_id='terminal-moved'",
                [prior_phase],
            )
            .unwrap();
        fake.events.borrow_mut()[0].start = event("unused", NOW).start;
        *fake.listed.borrow_mut() = fake.events.borrow().clone();
        discover(&fake, &config.calendar_id, &config, &ledger, NOW)
            .await
            .unwrap();
        assert_eq!(
            phase(&ledger, &config, "terminal-moved"),
            "CANDIDATE",
            "phase {prior_phase}"
        );
    }
}

#[tokio::test]
async fn source_acl_and_invalid_inputs_fail_closed_with_visible_records() {
    let (_root, config, ledger) = fixture();
    let mut events = vec![
        event("valid", NOW),
        event("invite", NOW),
        event("allday", NOW),
        event("unknown", NOW),
    ];
    events[1].organizer.is_self = false;
    events[2].start = EventTime {
        date: Some("2027-01-15".into()),
        ..Default::default()
    };
    events[3].summary = "[/outside] task".into();
    let fake = Fake::new(events);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    fake.unapproved_writer.set(true);
    assert!(
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
            .await
            .is_err()
    );
    assert_eq!(fake.patches.get(), 0);
    for id in ["invite", "allday", "unknown"] {
        assert_eq!(phase(&ledger, &config, id), "REJECTED");
    }
}

#[tokio::test]
async fn durable_intent_write_failure_prevents_network_mutation_and_live_state_is_separate() {
    let (_root, config, ledger) = fixture();
    ledger.bind_transport("synthetic-local").unwrap();
    assert!(ledger.bind_transport("google-calendar-v3").is_err());
    let fake = Fake::new(vec![event("original", NOW)]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    ledger
        .gate
        .connection()
        .execute_batch(
            "CREATE TRIGGER reject_intent BEFORE UPDATE ON event_instances
         WHEN NEW.phase='CLAIMING' BEGIN SELECT RAISE(ABORT, 'synthetic disk full'); END;",
        )
        .unwrap();
    assert!(
        claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
            .await
            .is_err()
    );
    assert_eq!(fake.patches.get(), 0);
    assert_eq!(phase(&ledger, &config, "original"), "CANDIDATE");
}

#[tokio::test]
async fn new_occurrence_reclaims_inherited_terminal_markers_from_another_event() {
    let (_root, config, ledger) = fixture();
    crate::outbox::initialize(&ledger.gate).unwrap();
    let old = event("old-occurrence", NOW - 60_000);
    let fake = Fake::new(vec![old]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "old-occurrence"), "CLAIMED");
    let old_run: String = ledger
        .gate
        .connection()
        .query_row(
            "SELECT run_id FROM event_instances WHERE event_id='old-occurrence'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    ledger
        .gate
        .connection()
        .execute(
            "INSERT INTO scheduled_runs(run_id,result,created_ms,updated_ms) VALUES(?1,'{}',?2,?2)",
            rusqlite::params![old_run, NOW],
        )
        .unwrap();

    let mut next = event("new-occurrence", NOW);
    {
        let private = &mut next.extended_properties.private;
        private.insert("autocal.claimant".into(), config.claimant.clone());
        private.insert("autocal.run_id".into(), old_run.clone());
        private.insert("autocal.result_run".into(), old_run.clone());
        private.insert("autocal.state".into(), "UNVERIFIED".into());
        private.insert("autocal.progress".into(), "EXECUTING".into());
        private.insert("user.key".into(), "preserved".into());
    }
    fake.events.borrow_mut().push(next.clone());
    fake.listed.borrow_mut().push(next);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "new-occurrence"), "CANDIDATE");
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "new-occurrence"), "CLAIMED");
    let events = fake.events.borrow();
    let private = &events
        .iter()
        .find(|event| event.id == "new-occurrence")
        .unwrap()
        .extended_properties
        .private;
    assert_eq!(
        private.get("autocal.state").map(String::as_str),
        Some("CLAIMED")
    );
    assert_eq!(
        private.get("autocal.claimant").map(String::as_str),
        Some(config.claimant.as_str())
    );
    assert_ne!(private.get("autocal.run_id"), Some(&old_run));
    assert_eq!(
        private.get("user.key").map(String::as_str),
        Some("preserved")
    );
    assert!(private.get("autocal.result_run").is_none());
    assert!(private.get("autocal.progress").is_none());
}

#[tokio::test]
async fn new_occurrence_keeps_inherited_live_markers_blocked() {
    let (_root, config, ledger) = fixture();
    crate::outbox::initialize(&ledger.gate).unwrap();
    let old = event("live-source", NOW - 60_000);
    let fake = Fake::new(vec![old]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    let old_run: String = ledger
        .gate
        .connection()
        .query_row(
            "SELECT run_id FROM event_instances WHERE event_id='live-source'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let mut next = event("copied-live", NOW);
    {
        let private = &mut next.extended_properties.private;
        private.insert("autocal.claimant".into(), config.claimant.clone());
        private.insert("autocal.run_id".into(), old_run);
        private.insert("autocal.state".into(), "CLAIMED".into());
    }
    fake.events.borrow_mut().push(next.clone());
    fake.listed.borrow_mut().push(next);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "copied-live"), "BLOCKED");
    assert_eq!(fake.patches.get(), 1);
}

#[tokio::test]
async fn same_event_terminal_markers_stay_blocked_without_reschedule() {
    let (_root, config, ledger) = fixture();
    crate::outbox::initialize(&ledger.gate).unwrap();
    let fake = Fake::new(vec![event("same-terminal", NOW)]);
    discover(&fake, &config.calendar_id, &config, &ledger, NOW)
        .await
        .unwrap();
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    let run: String = ledger
        .gate
        .connection()
        .query_row(
            "SELECT run_id FROM event_instances WHERE event_id='same-terminal'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    ledger
        .gate
        .connection()
        .execute(
            "INSERT INTO scheduled_runs(run_id,result,created_ms,updated_ms) VALUES(?1,'{}',?2,?2)",
            rusqlite::params![run, NOW],
        )
        .unwrap();
    ledger
        .gate
        .connection()
        .execute(
            "UPDATE event_instances SET phase='CANDIDATE',reason='rediscovered' WHERE event_id='same-terminal'",
            [],
        )
        .unwrap();
    {
        let mut events = fake.events.borrow_mut();
        let private = &mut events[0].extended_properties.private;
        private.insert("autocal.claimant".into(), config.claimant.clone());
        private.insert("autocal.run_id".into(), run.clone());
        private.insert("autocal.result_run".into(), run);
        private.insert("autocal.state".into(), "UNVERIFIED".into());
    }
    claim_candidates(&fake, &config.calendar_id, &config, &ledger, || Ok(NOW))
        .await
        .unwrap();
    assert_eq!(phase(&ledger, &config, "same-terminal"), "BLOCKED");
    assert_eq!(fake.patches.get(), 1);
}
