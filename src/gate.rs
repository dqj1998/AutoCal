use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::error::Error;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// Wall-clock versus sleep-inclusive clock may drift by a few ppm over long uptimes
// (measured 4.8 ppm on Apple silicon), so the tolerance grows with the elapsed span.
// A steady oscillator rate below the allowance can never trip it, while a wall-clock
// step is still caught once it exceeds the allowance accrued over that span.
const CLOCK_DRIFT_FLOOR_MS: i128 = 2_000;
const CLOCK_DRIFT_RATE_PPM: i128 = 20;

fn clock_drift_allowance(elapsed_ms: i128) -> i128 {
    CLOCK_DRIFT_FLOOR_MS + elapsed_ms.abs() * CLOCK_DRIFT_RATE_PPM / 1_000_000
}

pub(crate) struct Gate(Connection);

pub(crate) struct Lease {
    repository: PathBuf,
    owner: String,
    token: String,
}

pub(crate) enum Admission {
    Acquired(Lease),
    Busy(String),
}

#[derive(Clone, Serialize)]
pub(crate) struct Run {
    pub run_id: String,
    pub repository: PathBuf,
    pub project: String,
    pub session: String,
    pub started_at_ms: i64,
    pub deadline_at_ms: i64,
    pub phase: String,
    pub reason: String,
    pub stop_requested: bool,
}

impl Gate {
    pub(crate) fn connection(&self) -> &Connection {
        &self.0
    }

    /// Leases and generations are keyed by the canonical repository path.
    /// Callers can still hold an equivalent path with symlinked prefixes (for
    /// example macOS `/var` -> `/private/var`), so every lookup resolves it the
    /// same way `acquire` does. A vanished path falls back to the given form so
    /// inspection of removed repositories still reports the stored state.
    fn repository_key(repository: &Path) -> Result<String> {
        let resolved = repository
            .canonicalize()
            .unwrap_or_else(|_| repository.to_path_buf());
        resolved
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| "repository path must be UTF-8".into())
    }

    pub(crate) fn fault_clock(&self) -> Result<()> {
        self.0.execute(
            "INSERT INTO coordinator_clock (id, high_water_ms, faulted) VALUES (1, 0, 1)
             ON CONFLICT(id) DO UPDATE SET faulted = 1",
            [],
        )?;
        Ok(())
    }

    pub(crate) fn open(state: &Path) -> Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(state) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = fs::symlink_metadata(state)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err("gate state must be a private directory, not a symlink".into());
        }
        let database = state.join("gate.sqlite");
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&database)
        {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = fs::symlink_metadata(&database)?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err("gate database must be a private regular file".into());
        }
        let connection = Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let journal: String =
            connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        if journal != "wal" {
            return Err("gate database could not enable WAL".into());
        }
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS repository_leases (
                repository TEXT PRIMARY KEY NOT NULL,
                owner TEXT NOT NULL,
                token TEXT UNIQUE NOT NULL,
                acquired_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE IF NOT EXISTS browser_leases (
                slot TEXT PRIMARY KEY NOT NULL,
                run_id TEXT UNIQUE NOT NULL,
                acquired_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS coordinator_runs (
                run_id TEXT PRIMARY KEY NOT NULL,
                repository TEXT UNIQUE NOT NULL,
                project TEXT NOT NULL,
                session TEXT NOT NULL,
                started_at_ms INTEGER NOT NULL,
                deadline_at_ms INTEGER NOT NULL,
                phase TEXT NOT NULL,
                reason TEXT NOT NULL,
                stop_requested INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS coordinator_clock (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                high_water_ms INTEGER NOT NULL,
                faulted INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS elapsed_clock (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                boot_id TEXT NOT NULL,
                wall_ms INTEGER NOT NULL,
                continuous_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS supervisor_generations (
                generation TEXT PRIMARY KEY NOT NULL,
                repository TEXT NOT NULL,
                phase TEXT NOT NULL,
                pid INTEGER,
                identities TEXT,
                run_id TEXT,
                lease_token TEXT,
                inbox_id TEXT,
                quiescent INTEGER NOT NULL DEFAULT 0,
                evidence TEXT
            );
            CREATE TABLE IF NOT EXISTS supervisor_runtimes (
                repository TEXT PRIMARY KEY NOT NULL,
                runtime TEXT UNIQUE NOT NULL,
                executable TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS completed_runs (
                run_id TEXT PRIMARY KEY NOT NULL,
                generation TEXT NOT NULL,
                repository TEXT NOT NULL,
                project TEXT NOT NULL,
                session TEXT NOT NULL,
                started_at_ms INTEGER NOT NULL,
                deadline_at_ms INTEGER NOT NULL,
                stop_requested INTEGER NOT NULL,
                evidence TEXT NOT NULL,
                completed_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );",
        )?;
        Ok(Self(connection))
    }

    pub(crate) fn acquire(&self, repository: &Path, owner: &str) -> Result<Admission> {
        self.acquire_inner(repository, owner, None)
    }

    pub(crate) fn acquire_run(
        &self,
        repository: &Path,
        project: &str,
        session: &str,
        now_ms: i64,
    ) -> Result<Admission> {
        self.acquire_inner(
            repository,
            &format!("session:{session}"),
            Some((project, session, now_ms, None, 900_000)),
        )
    }

    pub(crate) fn acquire_scheduled_with_browser(
        &self,
        repository: &Path,
        project: &str,
        run_id: &str,
        now: i64,
        budget_ms: i64,
        browser_slots: Option<&[String]>,
    ) -> Result<Admission> {
        self.acquire_inner_with_browser(
            repository,
            &format!("scheduled:{run_id}"),
            Some((project, "", now, Some(run_id), budget_ms)),
            browser_slots,
        )
    }

    pub(crate) fn browser_slot_for_run(&self, run_id: &str) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row(
                "SELECT slot FROM browser_leases WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn browser_slot_for_repository(&self, repository: &Path) -> Result<Option<String>> {
        let key = Self::repository_key(repository)?;
        Ok(self
            .0
            .query_row(
                "SELECT b.slot FROM browser_leases b JOIN coordinator_runs c ON c.run_id = b.run_id
                 WHERE c.repository = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn acquire_inner(
        &self,
        repository: &Path,
        owner: &str,
        run: Option<(&str, &str, i64, Option<&str>, i64)>,
    ) -> Result<Admission> {
        self.acquire_inner_with_browser(repository, owner, run, None)
    }

    fn acquire_inner_with_browser(
        &self,
        repository: &Path,
        owner: &str,
        run: Option<(&str, &str, i64, Option<&str>, i64)>,
        browser_slots: Option<&[String]>,
    ) -> Result<Admission> {
        if owner.trim().is_empty() {
            return Err("lease owner must not be empty".into());
        }
        let repository = repository.canonicalize()?;
        if !fs::metadata(repository.join(".git"))?.is_dir() {
            return Err("M0 gate requires a repository root with a .git directory; worktrees are not yet supported".into());
        }
        let key = repository.to_str().ok_or("repository path must be UTF-8")?;
        let transaction = self.0.unchecked_transaction()?;
        if let Some((_, _, now, _, _)) = run
            && !Self::observe_clock(&transaction, now)?
        {
            transaction.commit()?;
            return Err("wall clock regressed; new execution is blocked pending review".into());
        }
        let selected_slot = if let Some(slots) = browser_slots {
            let mut free = None;
            for slot in slots {
                let used: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM browser_leases WHERE slot = ?1)",
                    [slot],
                    |row| row.get(0),
                )?;
                if !used {
                    free = Some(slot.clone());
                    break;
                }
            }
            match free {
                Some(slot) => Some(slot),
                None => {
                    transaction.commit()?;
                    return Ok(Admission::Busy("browser_slots_busy".into()));
                }
            }
        } else {
            None
        };
        let token: String =
            transaction.query_row("SELECT lower(hex(randomblob(32)))", [], |row| row.get(0))?;
        let inserted = transaction.execute(
            "INSERT INTO repository_leases (repository, owner, token) VALUES (?1, ?2, ?3)
             ON CONFLICT(repository) DO NOTHING",
            params![key, owner, token],
        )?;
        if inserted == 1 {
            if let Some((project, session, now, run_id, budget_ms)) = run {
                let deadline = now.checked_add(budget_ms).ok_or("deadline overflow")?;
                transaction.execute(
                    "INSERT INTO coordinator_runs
                     (run_id, repository, project, session, started_at_ms, deadline_at_ms, phase, reason)
                     VALUES (coalesce(?6, lower(hex(randomblob(16)))), ?1, ?2, ?3, ?4, ?5,
                             'DISPATCHING', 'delivery_may_have_started')",
                    params![key, project, session, now, deadline, run_id],
                )?;
                if let Some(slot) = selected_slot {
                    let actual: String = transaction.query_row(
                        "SELECT run_id FROM coordinator_runs WHERE repository = ?1",
                        [key],
                        |row| row.get(0),
                    )?;
                    transaction.execute(
                        "INSERT INTO browser_leases(slot,run_id,acquired_ms) VALUES(?1,?2,?3)",
                        params![slot, actual, now],
                    )?;
                }
            }
            transaction.commit()?;
            return Ok(Admission::Acquired(Lease {
                repository,
                owner: owner.to_owned(),
                token,
            }));
        }
        let holder: String = transaction.query_row(
            "SELECT owner FROM repository_leases WHERE repository = ?1",
            [key],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(Admission::Busy(holder))
    }

    pub(crate) fn inspect(&self, repository: &Path) -> Result<serde_json::Value> {
        let key = Self::repository_key(repository)?;
        let key = key.as_str();
        let blocked: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM repository_leases WHERE repository = ?1)",
            [key],
            |row| row.get(0),
        )?;
        let run = self
            .0
            .query_row(
                "SELECT run_id, repository, project, session, started_at_ms, deadline_at_ms,
                    phase, reason, stop_requested FROM coordinator_runs WHERE repository = ?1",
                [key],
                Self::read_run,
            )
            .optional()?;
        let clock_faulted: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_clock WHERE faulted = 1)",
            [],
            |row| row.get(0),
        )?;
        let supervisor = self
            .0
            .query_row(
                "SELECT generation, phase, evidence FROM supervisor_generations
             WHERE repository = ?1 ORDER BY rowid DESC LIMIT 1",
                [key],
                |row| {
                    Ok(serde_json::json!({
                        "generation": row.get::<_, String>(0)?, "phase": row.get::<_, String>(1)?,
                        "evidence": row.get::<_, Option<String>>(2)?
                    }))
                },
            )
            .optional()?;
        let last_completed = self.0.query_row(
            "SELECT run_id, generation, session, started_at_ms, stop_requested, evidence, completed_at
             FROM completed_runs WHERE repository = ?1 ORDER BY rowid DESC LIMIT 1", [key],
            |row| Ok(serde_json::json!({
                "run_id": row.get::<_, String>(0)?, "generation": row.get::<_, String>(1)?,
                "session": row.get::<_, String>(2)?, "started_at_ms": row.get::<_, i64>(3)?,
                "stop_requested": row.get::<_, bool>(4)?, "evidence": row.get::<_, String>(5)?,
                "completed_at": row.get::<_, String>(6)?
            }))).optional()?;
        Ok(serde_json::json!({
            "blocked": blocked, "run": run, "release_supported": false,
            "clock_faulted": clock_faulted, "supervisor": supervisor, "last_completed": last_completed
        }))
    }

    fn read_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
        Ok(Run {
            run_id: row.get(0)?,
            repository: PathBuf::from(row.get::<_, String>(1)?),
            project: row.get(2)?,
            session: row.get(3)?,
            started_at_ms: row.get(4)?,
            deadline_at_ms: row.get(5)?,
            phase: row.get(6)?,
            reason: row.get(7)?,
            stop_requested: row.get(8)?,
        })
    }

    pub(crate) fn note(&self, repository: &Path, session: &str, reason: &str) -> Result<()> {
        self.0.execute(
            "UPDATE coordinator_runs SET phase = 'NEEDS_REVIEW', reason = ?3
             WHERE repository = ?1 AND session = ?2 AND stop_requested = 0",
            params![Self::repository_key(repository)?, session, reason],
        )?;
        Ok(())
    }

    pub(crate) fn request_stop(&self, repository: &Path, session: &str) -> Result<()> {
        self.0.execute(
            "UPDATE coordinator_runs SET phase = 'NEEDS_REVIEW',
             reason = 'interrupt_intent_persisted', stop_requested = 1
             WHERE repository = ?1 AND session = ?2",
            params![Self::repository_key(repository)?, session],
        )?;
        Ok(())
    }

    pub(crate) fn stop_result(
        &self,
        repository: &Path,
        session: &str,
        acknowledged: bool,
    ) -> Result<()> {
        self.0.execute(
            "UPDATE coordinator_runs SET reason = ?3
             WHERE repository = ?1 AND session = ?2 AND stop_requested = 1",
            params![
                Self::repository_key(repository)?,
                session,
                if acknowledged {
                    "interrupt_acknowledged_stop_unverified"
                } else {
                    "interrupt_delivery_unknown"
                }
            ],
        )?;
        Ok(())
    }

    pub(crate) fn recover(&self) -> Result<()> {
        self.0.execute(
            "UPDATE coordinator_runs SET phase = 'NEEDS_REVIEW', reason = 'restart_delivery_unknown'
             WHERE phase = 'DISPATCHING'",
            [],
        )?;
        let recoverable = {
            let mut query = self.0.prepare(
                "SELECT generation, repository, pid, identities FROM supervisor_generations
                 WHERE phase IN ('STOPPING', 'BLOCKED') AND quiescent = 1",
            )?;
            query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PathBuf::from(row.get::<_, String>(1)?),
                        row.get::<_, u32>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (generation, repository, pid, identities) in recoverable {
            if let Some(proof) =
                crate::supervisor::recover_stopped(generation, repository, pid, &identities)?
            {
                self.finish_generation(&proof)?;
            }
        }
        Ok(())
    }

    pub(crate) fn begin_generation(&self, repository: &Path) -> Result<String> {
        let repository = Self::repository_key(repository)?;
        let transaction = self.0.unchecked_transaction()?;
        let pending: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM supervisor_generations WHERE repository = ?1 AND phase != 'STOPPED')",
            [&repository], |row| row.get(0))?;
        if pending {
            return Err("unverified prior generation; restart quarantined".into());
        }
        let generation: String =
            transaction.query_row("SELECT lower(hex(randomblob(32)))", [], |row| row.get(0))?;
        transaction.execute("INSERT INTO supervisor_generations(generation, repository, phase) VALUES (?1, ?2, 'STARTING')",
            params![generation, repository])?;
        transaction.commit()?;
        Ok(generation)
    }

    pub(crate) fn managed_runtime(
        &self,
        repository: &Path,
        runtime: &Path,
        executable: &Path,
    ) -> Result<bool> {
        let repository = Self::repository_key(repository)?;
        let binding: Option<(String, String)> = self
            .0
            .query_row(
                "SELECT runtime, executable FROM supervisor_runtimes WHERE repository = ?1",
                [&repository],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((saved_runtime, saved_executable)) = binding {
            if Path::new(&saved_runtime) != runtime || Path::new(&saved_executable) != executable {
                return Err(
                    "supervised runtime/executable binding changed; quarantine retained".into(),
                );
            }
            return Ok(self.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM supervisor_generations WHERE repository = ?1)",
                [&repository],
                |row| row.get(0),
            )?);
        }
        Ok(false)
    }

    pub(crate) fn register_runtime(
        &self,
        repository: &Path,
        runtime: &Path,
        executable: &Path,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO supervisor_runtimes(repository, runtime, executable) VALUES (?1, ?2, ?3)
                 ON CONFLICT(repository) DO NOTHING",
            params![
                Self::repository_key(repository)?,
                runtime.to_str().ok_or("invalid runtime")?,
                executable.to_str().ok_or("invalid executable")?
            ],
        )?;
        Ok(())
    }
    pub(crate) fn generation_observed(
        &self,
        generation: &str,
        pid: u32,
        identities: &str,
        fault: bool,
    ) -> Result<()> {
        let updated = self.0.execute(
            "UPDATE supervisor_generations SET pid = ?2, identities = ?3,
             phase = CASE WHEN ?4 OR phase = 'BLOCKED' THEN 'BLOCKED'
                WHEN phase = 'STARTING' THEN 'RUNNING' ELSE phase END
             WHERE generation = ?1 AND phase != 'STOPPED'",
            params![generation, pid, identities, fault],
        )?;
        if updated != 1 {
            return Err("generation observation mismatch".into());
        }
        Ok(())
    }

    pub(crate) fn bind_generation(&self, generation: &str, repository: &Path) -> Result<()> {
        let updated = self.0.execute(
            "UPDATE supervisor_generations SET
               run_id = (SELECT run_id FROM coordinator_runs WHERE repository = ?2),
               lease_token = (SELECT token FROM repository_leases WHERE repository = ?2)
             WHERE generation = ?1 AND repository = ?2 AND phase = 'RUNNING' AND run_id IS NULL",
            params![generation, Self::repository_key(repository)?],
        )?;
        if updated != 1 {
            return Err("generation cannot bind run".into());
        }
        Ok(())
    }

    pub(crate) fn generation_quiescent(&self, generation: &str) -> Result<()> {
        let updated = self.0.execute(
            "UPDATE supervisor_generations SET quiescent = 1 WHERE generation = ?1 AND phase = 'RUNNING'",
            [generation])?;
        if updated != 1 {
            return Err("generation cannot record quiescence".into());
        }
        Ok(())
    }

    pub(crate) fn generation_submission(&self, generation: &str, inbox: &str) -> Result<()> {
        let updated = self.0.execute(
            "UPDATE supervisor_generations SET inbox_id = ?2
             WHERE generation = ?1 AND phase = 'RUNNING' AND run_id IS NOT NULL AND inbox_id IS NULL",
            params![generation, inbox])?;
        if updated != 1 {
            return Err("submission generation mismatch".into());
        }
        Ok(())
    }

    pub(crate) fn generation_run(&self, generation: &str) -> Result<Option<(Run, Option<String>)>> {
        Ok(self.0.query_row(
            "SELECT r.run_id, r.repository, r.project, r.session, r.started_at_ms, r.deadline_at_ms,
                r.phase, r.reason, r.stop_requested, g.inbox_id FROM coordinator_runs r
             JOIN supervisor_generations g ON g.run_id = r.run_id AND g.repository = r.repository
             WHERE g.generation = ?1 AND g.phase = 'RUNNING'",
            [generation], |row| Ok((Self::read_run(row)?, row.get(9)?))).optional()?)
    }

    pub(crate) fn generation_stopping(&self, generation: &str) -> Result<()> {
        let updated = self.0.execute(
            "UPDATE supervisor_generations SET phase = 'STOPPING' WHERE generation = ?1 AND phase = 'RUNNING'",
            [generation])?;
        if updated != 1 {
            return Err("generation cannot stop".into());
        }
        Ok(())
    }

    pub(crate) fn finish_generation(&self, stopped: &crate::supervisor::Stopped) -> Result<()> {
        let transaction = self.0.unchecked_transaction()?;
        let repository = Self::repository_key(&stopped.repository)?;
        let (run, token): (Option<String>, Option<String>) = transaction.query_row(
            "SELECT run_id, lease_token FROM supervisor_generations
             WHERE generation = ?1 AND repository = ?2 AND phase IN ('STOPPING', 'BLOCKED') AND quiescent = 1",
            params![stopped.generation, &repository],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if let (Some(run), Some(token)) = (&run, &token) {
            let deleted = transaction.execute(
                "DELETE FROM repository_leases WHERE repository = ?1 AND token = ?2
                 AND EXISTS(SELECT 1 FROM coordinator_runs WHERE repository = ?1 AND run_id = ?3)",
                params![&repository, token, run],
            )?;
            if deleted != 1 {
                return Err("stale generation/run/lease proof".into());
            }
            let archived = transaction.execute(
                "INSERT INTO completed_runs(run_id, generation, repository, project, session,
                    started_at_ms, deadline_at_ms, stop_requested, evidence)
                 SELECT run_id, ?3, repository, project, session, started_at_ms, deadline_at_ms,
                    stop_requested, ?4 FROM coordinator_runs WHERE repository = ?1 AND run_id = ?2",
                params![repository, run, stopped.generation, stopped.evidence],
            )?;
            if archived != 1 {
                return Err("run archive mismatch; release rolled back".into());
            }
            transaction.execute("DELETE FROM browser_leases WHERE run_id = ?1", [run])?;
            transaction.execute(
                "DELETE FROM coordinator_runs WHERE repository = ?1 AND run_id = ?2",
                params![repository, run],
            )?;
        } else if run.is_some() || token.is_some() {
            return Err("incomplete generation binding".into());
        }
        transaction.execute(
            "UPDATE supervisor_generations SET phase = 'STOPPED', evidence = ?2 WHERE generation = ?1",
            params![stopped.generation, stopped.evidence])?;
        transaction.commit()?;
        Ok(())
    }

    // Persist intent before returning work. A crash must not retry an ambiguous stop.
    pub(crate) fn claim_expired(&self, now_ms: i64) -> Result<Vec<Run>> {
        let transaction = self.0.unchecked_transaction()?;
        let clock_ok = Self::observe_clock(&transaction, now_ms)?;
        let runs = {
            let mut query = transaction.prepare(
                "SELECT run_id, repository, project, session, started_at_ms, deadline_at_ms,
                        phase, reason, stop_requested FROM coordinator_runs
                 WHERE stop_requested = 0 AND (deadline_at_ms <= ?1 OR ?2 = 0)",
            )?;
            query
                .query_map(params![now_ms, clock_ok], Self::read_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for run in &runs {
            transaction.execute(
                "UPDATE coordinator_runs SET phase = 'NEEDS_REVIEW',
                 reason = 'deadline_interrupt_intent_persisted', stop_requested = 1 WHERE run_id = ?1",
                [&run.run_id],
            )?;
        }
        transaction.commit()?;
        Ok(runs)
    }

    pub(crate) fn observe_time(&self, sample: &crate::clock::Sample) -> Result<bool> {
        let transaction = self.0.unchecked_transaction()?;
        let previous = transaction
            .query_row(
                "SELECT boot_id, wall_ms, continuous_ms FROM elapsed_clock WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let active: bool =
            transaction.query_row("SELECT EXISTS(SELECT 1 FROM coordinator_runs)", [], |row| {
                row.get(0)
            })?;
        let changed_boot = previous
            .as_ref()
            .is_some_and(|(boot, _, _)| *boot != sample.boot_id);
        let unreliable = match &previous {
            Some((boot, wall, continuous)) if *boot == sample.boot_id => {
                let elapsed = i128::from(sample.continuous_ms) - i128::from(*continuous);
                let utc = i128::from(sample.wall_ms) - i128::from(*wall);
                elapsed < 0 || (elapsed - utc).abs() > clock_drift_allowance(elapsed)
            }
            _ => active,
        };
        let wall_ok = Self::observe_clock(&transaction, sample.wall_ms)?;
        if unreliable {
            transaction.execute("UPDATE coordinator_clock SET faulted = 1 WHERE id = 1", [])?;
        }
        // Retain the original anchor across process restarts: small drift must not accumulate unnoticed.
        if previous.is_none() || (changed_boot && !active && wall_ok) {
            transaction.execute(
                "INSERT INTO elapsed_clock VALUES (1, ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET boot_id = excluded.boot_id,
                    wall_ms = excluded.wall_ms, continuous_ms = excluded.continuous_ms",
                params![sample.boot_id, sample.wall_ms, sample.continuous_ms],
            )?;
        }
        transaction.commit()?;
        Ok(wall_ok && !unreliable)
    }

    fn observe_clock(transaction: &rusqlite::Transaction<'_>, now: i64) -> Result<bool> {
        transaction.execute(
            "INSERT INTO coordinator_clock (id, high_water_ms) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET
               faulted = (faulted = 1 OR excluded.high_water_ms < high_water_ms),
               high_water_ms = max(high_water_ms, excluded.high_water_ms)",
            [now],
        )?;
        Ok(transaction.query_row(
            "SELECT faulted = 0 FROM coordinator_clock WHERE id = 1",
            [],
            |row| row.get(0),
        )?)
    }

    // The coordinator must confirm execution and descendants stopped before calling this.
    fn release(&self, lease: &Lease) -> Result<()> {
        let deleted = self.0.execute(
            "DELETE FROM repository_leases WHERE repository = ?1 AND owner = ?2 AND token = ?3",
            params![
                lease
                    .repository
                    .to_str()
                    .ok_or("repository path must be UTF-8")?,
                lease.owner,
                lease.token
            ],
        )?;
        if deleted != 1 {
            return Err("lease release rejected: owner/token is stale or does not match".into());
        }
        Ok(())
    }
}

pub fn worker(state: &Path, repository: &Path, owner: &str) -> Result<u8> {
    let gate = Gate::open(state)?;
    match gate.acquire(repository, owner)? {
        Admission::Busy(holder) => {
            println!(
                "{}",
                serde_json::json!({"status": "busy", "holder": holder})
            );
            Ok(3)
        }
        Admission::Acquired(lease) => {
            println!(
                "{}",
                serde_json::json!({
                    "status": "acquired", "owner": lease.owner,
                    "repository": lease.repository, "token": lease.token
                })
            );
            std::io::stdout().flush()?;
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            if input.trim() != "release-stopped-probe" {
                return Err(
                    "probe worker interrupted; persistent lease deliberately retained".into(),
                );
            }
            // This worker runs no external task; only the synthetic lease is held.
            gate.release(&lease)?;
            Ok(0)
        }
    }
}

struct Worker(Child);

impl Worker {
    fn start(state: &Path, repository: &Path, owner: &str) -> Result<Self> {
        Ok(Self(
            Command::new(std::env::current_exe()?)
                .args(["m0", "gate-worker"])
                .arg(state)
                .arg(repository)
                .arg(owner)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()?,
        ))
    }

    fn admission(&mut self) -> Result<serde_json::Value> {
        let stdout = self.0.stdout.take().ok_or("worker stdout unavailable")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            if sender.send(result).is_err() {
                eprintln!("M0 worker admission arrived after its receiver stopped");
            }
        });
        let line = receiver.recv_timeout(Duration::from_secs(10))??;
        Ok(serde_json::from_str(&line)?)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        match self.0.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = self.0.kill() {
                    eprintln!("Could not stop M0 worker {}: {error}", self.0.id());
                }
                if let Err(error) = self.0.wait() {
                    eprintln!("Could not reap M0 worker {}: {error}", self.0.id());
                }
            }
            Err(error) => eprintln!("Could not inspect M0 worker {}: {error}", self.0.id()),
        }
    }
}

fn acquired(admission: Admission) -> Result<Lease> {
    match admission {
        Admission::Acquired(lease) => Ok(lease),
        Admission::Busy(owner) => Err(format!("unexpected repository contention: {owner}").into()),
    }
}

fn check_workers(root: &Path) -> Result<()> {
    let repository = root.join("repository");
    let alias = root.join("alias");
    let other = root.join("other-repository");
    fs::create_dir_all(repository.join(".git"))?;
    fs::create_dir_all(other.join(".git"))?;
    symlink(&repository, &alias)?;
    let state = root.join("coordinator");
    let gate = Gate::open(&state)?;
    let mut automatic = Worker::start(&state, &repository, "automatic")?;
    let mut manual = Worker::start(&state, &alias, "manual")?;
    let first = automatic.admission()?;
    let second = manual.admission()?;
    let (winner, loser, record) = match (first["status"].as_str(), second["status"].as_str()) {
        (Some("acquired"), Some("busy")) => (&mut automatic, &mut manual, first),
        (Some("busy"), Some("acquired")) => (&mut manual, &mut automatic, second),
        _ => {
            return Err(
                "two clients did not produce exactly one admission and one rejection".into(),
            );
        }
    };
    if loser.0.wait()?.code() != Some(3) {
        return Err("contending worker did not report the busy exit status".into());
    }
    let held = Lease {
        repository: repository.canonicalize()?,
        owner: record["owner"]
            .as_str()
            .ok_or("worker owner missing")?
            .to_owned(),
        token: record["token"]
            .as_str()
            .ok_or("worker token missing")?
            .to_owned(),
    };
    let other_lease = acquired(gate.acquire(&other, "independent")?)?;
    gate.release(&other_lease)?;
    winner.0.kill()?;
    winner.0.wait()?;
    drop(gate);

    let reopened = Gate::open(&state)?;
    if !matches!(reopened.acquire(&alias, "after-crash")?, Admission::Busy(_)) {
        return Err("owner crash or coordinator reopening released the repository".into());
    }
    reopened.release(&held)?;
    let next = acquired(reopened.acquire(&alias, "after-confirmed-stop")?)?;
    if reopened.release(&held).is_ok() {
        return Err("a stale owner was able to release a new lease".into());
    }
    if !matches!(reopened.acquire(&repository, "third")?, Admission::Busy(_)) {
        return Err("a stale release disturbed the new lease".into());
    }
    reopened.release(&next)?;
    Ok(())
}

pub fn probe() -> Result<()> {
    let temporary = tempfile::Builder::new()
        .prefix("autocal-m0-gate-")
        .tempdir()?;
    let result = check_workers(&temporary.path().canonicalize()?);
    if let Err(error) = temporary.close() {
        eprintln!("M0 gate fixture cleanup failed: {error}");
        if result.is_ok() {
            return Err(error.into());
        }
    }
    result?;
    println!(
        "PASS: cross-process admission, canonical aliases, independent repositories, crash retention and stale-release rejection"
    );
    println!(
        "NOT VERIFIED: Bot integration, executor stop detection or production coordinator transport"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_inclusive_elapsed_time_survives_restart_and_expires_once() {
        let temporary = tempfile::tempdir().unwrap();
        let state = temporary.path().join("state");
        let repository = temporary.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let gate = Gate::open(&state).unwrap();
        let mut sample = crate::clock::Sample {
            wall_ms: 10_000,
            continuous_ms: 5_000,
            boot_id: "boot-a".into(),
        };
        assert!(gate.observe_time(&sample).unwrap());
        gate.acquire_run(&repository, "demo", "ses_original", sample.wall_ms)
            .unwrap();
        drop(gate);
        let gate = Gate::open(&state).unwrap();
        sample.wall_ms += 900_000;
        sample.continuous_ms += 900_000;
        assert!(gate.observe_time(&sample).unwrap());
        assert_eq!(gate.claim_expired(sample.wall_ms).unwrap().len(), 1);
        assert!(gate.claim_expired(sample.wall_ms).unwrap().is_empty());
        assert_eq!(gate.inspect(&repository).unwrap()["blocked"], true);
    }

    #[test]
    fn oscillator_drift_over_long_uptime_does_not_latch() {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let gate = Gate::open(&temporary.path().join("state")).unwrap();
        let mut sample = crate::clock::Sample {
            wall_ms: 1_796_615_036_130,
            continuous_ms: 957_393_297,
            boot_id: "boot-a".into(),
        };
        assert!(gate.observe_time(&sample).unwrap());
        // 5.04 days of uptime at 4.8 ppm: the sleep-inclusive clock runs 2103 ms behind UTC.
        sample.continuous_ms += 435_794_509;
        sample.wall_ms += 435_796_612;
        assert!(gate.observe_time(&sample).unwrap());
        assert_eq!(gate.inspect(&repository).unwrap()["clock_faulted"], false);
    }

    #[test]
    fn wall_step_over_long_uptime_still_latches() {
        let gate = Gate::open(&tempfile::tempdir().unwrap().path().join("state")).unwrap();
        let mut sample = crate::clock::Sample {
            wall_ms: 1_796_615_036_130,
            continuous_ms: 957_393_297,
            boot_id: "boot-a".into(),
        };
        assert!(gate.observe_time(&sample).unwrap());
        sample.continuous_ms += 435_794_509;
        sample.wall_ms += 435_794_509;
        assert!(gate.observe_time(&sample).unwrap());
        // A ten-minute manual/NTP step must never be excused by accumulated drift allowance.
        sample.wall_ms += 600_000;
        assert!(!gate.observe_time(&sample).unwrap());
    }

    #[test]
    fn wall_jumps_or_reboot_latch_fault_and_stop_without_unlock() {
        for (wall_delta, continuous_delta, boot) in [
            (30_000, 1_000, "boot-a"),
            (1_000, 30_000, "boot-a"),
            (1_000, 1_000, "boot-b"),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let repository = temporary.path().join("repository");
            fs::create_dir_all(repository.join(".git")).unwrap();
            let state = temporary.path().join("state");
            let gate = Gate::open(&state).unwrap();
            let mut sample = crate::clock::Sample {
                wall_ms: 10_000,
                continuous_ms: 5_000,
                boot_id: "boot-a".into(),
            };
            assert!(gate.observe_time(&sample).unwrap());
            gate.acquire_run(&repository, "demo", "ses_original", sample.wall_ms)
                .unwrap();
            sample.wall_ms += wall_delta;
            sample.continuous_ms += continuous_delta;
            sample.boot_id = boot.into();
            assert!(!gate.observe_time(&sample).unwrap());
            assert_eq!(gate.claim_expired(sample.wall_ms).unwrap().len(), 1);
            drop(gate);
            let gate = Gate::open(&state).unwrap();
            assert!(
                gate.acquire_run(&repository, "demo", "ses_new", sample.wall_ms)
                    .is_err()
            );
            assert_eq!(gate.inspect(&repository).unwrap()["clock_faulted"], true);
        }
    }

    #[test]
    fn lifecycle_recovers_without_resubmitting_or_releasing_and_stops_once() {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let repository = repository.canonicalize().unwrap();
        let state = temporary.path().join("state");
        let gate = Gate::open(&state).unwrap();
        assert!(matches!(
            gate.acquire_run(&repository, "demo", "ses_original", 1000)
                .unwrap(),
            Admission::Acquired(_)
        ));
        let original = gate.inspect(&repository).unwrap();
        assert_eq!(original["run"]["deadline_at_ms"], 901000);
        drop(gate);
        let gate = Gate::open(&state).unwrap();
        gate.recover().unwrap();
        assert_eq!(
            gate.inspect(&repository).unwrap()["run"]["phase"],
            "NEEDS_REVIEW"
        );
        assert!(gate.claim_expired(900999).unwrap().is_empty());
        assert_eq!(gate.claim_expired(901000).unwrap().len(), 1);
        drop(gate);
        let gate = Gate::open(&state).unwrap();
        assert!(gate.claim_expired(901001).unwrap().is_empty());
        gate.stop_result(&repository, "ses_original", true).unwrap();
        gate.note(&repository, "ses_original", "submission_delivery_unknown")
            .unwrap();
        let observed = gate.inspect(&repository).unwrap();
        assert_eq!(observed["blocked"], true);
        assert_eq!(observed["run"]["run_id"], original["run"]["run_id"]);
        assert_eq!(
            observed["run"]["reason"],
            "interrupt_acknowledged_stop_unverified"
        );
        assert!(matches!(
            gate.acquire_run(&repository, "alias", "ses_second", 901002)
                .unwrap(),
            Admission::Busy(_)
        ));
    }

    #[test]
    fn backwards_clock_latches_block_and_requests_stop_without_unlock() {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("repository");
        let other = temporary.path().join("other");
        fs::create_dir_all(repository.join(".git")).unwrap();
        fs::create_dir_all(other.join(".git")).unwrap();
        let repository = repository.canonicalize().unwrap();
        let gate = Gate::open(&temporary.path().join("state")).unwrap();
        gate.acquire_run(&repository, "demo", "ses_original", 1000)
            .unwrap();
        assert!(gate.claim_expired(2000).unwrap().is_empty());
        assert_eq!(gate.claim_expired(1999).unwrap().len(), 1);
        assert!(gate.acquire_run(&other, "other", "ses_new", 3000).is_err());
        assert_eq!(gate.inspect(&repository).unwrap()["clock_faulted"], true);
        assert_eq!(gate.inspect(&repository).unwrap()["blocked"], true);
    }

    #[test]
    fn failed_intent_write_rolls_back_admission() {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let repository = repository.canonicalize().unwrap();
        let gate = Gate::open(&temporary.path().join("state")).unwrap();
        gate.0
            .execute_batch(
                "CREATE TRIGGER reject_run BEFORE INSERT ON coordinator_runs
             BEGIN SELECT RAISE(ABORT, 'synthetic disk failure'); END;",
            )
            .unwrap();
        assert!(
            gate.acquire_run(&repository, "demo", "ses_original", 1000)
                .is_err()
        );
        assert_eq!(gate.inspect(&repository).unwrap()["blocked"], false);
        assert_eq!(
            gate.inspect(&repository).unwrap()["run"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn refuses_shared_or_redirected_state_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let state = temporary.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Gate::open(&state).is_err());
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let alias = temporary.path().join("alias");
        symlink(&state, &alias).unwrap();
        assert!(Gate::open(&alias).is_err());
    }

    #[test]
    fn different_repositories_admit_in_parallel_but_browser_slots_are_bounded() {
        let temporary = tempfile::tempdir().unwrap();
        let repos: Vec<PathBuf> = (0..3)
            .map(|index| {
                let repo = temporary.path().join(format!("repository-{index}"));
                fs::create_dir_all(repo.join(".git")).unwrap();
                repo.canonicalize().unwrap()
            })
            .collect();
        let gate = Gate::open(&temporary.path().join("state")).unwrap();
        let slots = vec!["profile-1".to_owned(), "profile-2".to_owned()];
        assert!(matches!(
            gate.acquire_scheduled_with_browser(
                &repos[0],
                "one",
                "run-one",
                1000,
                900_000,
                Some(&slots)
            )
            .unwrap(),
            Admission::Acquired(_)
        ));
        assert_eq!(
            gate.browser_slot_for_run("run-one").unwrap().as_deref(),
            Some("profile-1")
        );
        assert!(matches!(
            gate.acquire_scheduled_with_browser(
                &repos[0],
                "one",
                "run-same-repo",
                1000,
                900_000,
                Some(&slots)
            )
            .unwrap(),
            Admission::Busy(_)
        ));
        assert!(matches!(
            gate.acquire_scheduled_with_browser(
                &repos[1],
                "two",
                "run-two",
                1000,
                900_000,
                Some(&slots)
            )
            .unwrap(),
            Admission::Acquired(_)
        ));
        assert_eq!(
            gate.browser_slot_for_run("run-two").unwrap().as_deref(),
            Some("profile-2")
        );
        assert!(matches!(
            gate.acquire_scheduled_with_browser(
                &repos[2],
                "three",
                "run-three",
                1000,
                900_000,
                Some(&slots)
            )
            .unwrap(),
            Admission::Busy(holder) if holder == "browser_slots_busy"
        ));
        assert_eq!(gate.inspect(&repos[2]).unwrap()["blocked"], false);
    }

    #[test]
    fn rejects_worktree_pointer_instead_of_granting_a_distinct_lock() {
        let temporary = tempfile::tempdir().unwrap();
        let repository = temporary.path().join("worktree");
        fs::create_dir(&repository).unwrap();
        fs::write(repository.join(".git"), "gitdir: ../common/worktrees/test").unwrap();
        let gate = Gate::open(&temporary.path().join("state")).unwrap();
        assert!(gate.acquire(&repository, "automatic").is_err());
    }
}
