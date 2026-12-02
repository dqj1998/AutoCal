//! Trusted foreground lifecycle, not adversarial process containment.
use crate::gate::Gate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub executable: PathBuf,
    pub runtime_directory: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Identity {
    parent: u32,
    group: u32,
    state: String,
    start: String,
}

fn snapshot() -> Result<BTreeMap<u32, Identity>> {
    let output = Command::new("/bin/ps")
        .env("LC_ALL", "C")
        .args(["-axo", "pid=,ppid=,pgid=,stat=,lstart="])
        .output()?;
    if !output.status.success() {
        return Err("process inspection failed".into());
    }
    let mut processes = BTreeMap::new();
    for line in std::str::from_utf8(&output.stdout)?.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 9 {
            return Err("ambiguous process identity".into());
        }
        processes.insert(
            fields[0].parse()?,
            Identity {
                parent: fields[1].parse()?,
                group: fields[2].parse()?,
                state: fields[3].to_owned(),
                start: fields[4..].join(" "),
            },
        );
    }
    Ok(processes)
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::getuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err("runtime must be an owned private directory, not a symlink".into());
    }
    Ok(())
}

pub(crate) fn exclusive_lock(directory: &Path) -> Result<File> {
    private_directory(directory)?;
    let path = directory.join("supervisor.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.permissions().mode() & 0o077 != 0
    {
        return Err("invalid supervisor lock".into());
    }
    file.try_lock()?;
    Ok(file)
}

pub(crate) struct Supervisor {
    child: Child,
    generation: String,
    repository: PathBuf,
    known: BTreeMap<u32, Identity>,
    fault: bool,
    stopped: bool,
    _runtime_lock: File,
}

/// Issued only after owned process exit, or independent absence verification
/// of a durably quiescent STOPPING generation after a supervisor crash.
pub(crate) struct Stopped {
    pub(crate) generation: String,
    pub(crate) repository: PathBuf,
    pub(crate) evidence: String,
}

pub(crate) fn recover_stopped(
    generation: String,
    repository: PathBuf,
    pid: u32,
    identities: &str,
) -> Result<Option<Stopped>> {
    let known: BTreeMap<u32, Identity> = serde_json::from_str(identities)?;
    if pid <= 1 || known.get(&pid).is_none_or(|identity| identity.group != pid) {
        return Err("invalid persisted ownership evidence".into());
    }
    let live = snapshot()?;
    // Never signal a PID loaded from disk, even when its start time matches.
    // Any reuse or surviving owned group is ambiguous and retains quarantine.
    if known.keys().any(|pid| live.contains_key(pid))
        || live.values().any(|identity| identity.group == pid)
    {
        return Ok(None);
    }
    Ok(Some(Stopped {
        generation,
        repository,
        evidence: serde_json::json!({
            "contract": "trusted-foreground-v1", "recovered_after_quiescent_stop_intent": true,
            "owned_group_absent": true, "observed_descendants_absent": true,
            "observed_process_count": known.len()
        })
        .to_string(),
    }))
}

impl Supervisor {
    pub(crate) fn launch(
        config: &Config,
        repository: &Path,
        port: u16,
        password: &str,
        gate: &Gate,
    ) -> Result<Self> {
        if !config.executable.is_absolute() || !config.runtime_directory.is_absolute() {
            return Err("supervised paths must be absolute".into());
        }
        let runtime_lock = exclusive_lock(&config.runtime_directory)?;
        let runtime = config.runtime_directory.canonicalize()?;
        let executable = config.executable.canonicalize()?;
        if !gate.managed_runtime(repository, &runtime, &executable)? {
            for name in ["home", "data", "cache", "state", "tmp"] {
                let path = runtime.join(name);
                if path.exists() {
                    private_directory(&path)?;
                    if fs::read_dir(path)?.next().is_some() {
                        return Err("unmanaged executor runtime data; refuse startup or pending-work replay".into());
                    }
                }
            }
            // Credentials may be staged in the private config, never by importing
            // an unverified executor database into a newly supervised runtime.
            gate.register_runtime(repository, &runtime, &executable)?;
        }
        let mut command = Command::new(&executable);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh");
        for (variable, name) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_STATE_HOME", "state"),
            ("TMPDIR", "tmp"),
        ] {
            let directory = runtime.join(name);
            private_directory(&directory)?;
            command.env(variable, directory);
        }
        command
            .env("OPENCODE_SERVER_PASSWORD", password)
            .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(repository);
        Self::spawn(command, repository, runtime_lock, gate)
    }

    fn spawn(
        mut command: Command,
        repository: &Path,
        runtime_lock: File,
        gate: &Gate,
    ) -> Result<Self> {
        // Intent precedes spawn: even the spawn/PID-persist crash window blocks restart.
        let generation = gate.begin_generation(repository)?;
        let child = command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut owner = Self {
            child,
            generation,
            repository: repository.to_owned(),
            known: BTreeMap::new(),
            fault: false,
            stopped: false,
            _runtime_lock: runtime_lock,
        };
        let live = snapshot()?;
        let identity = live
            .get(&owner.child.id())
            .ok_or("owned child disappeared")?;
        if identity.group != owner.child.id() {
            return Err("owned process group was not established".into());
        }
        owner.known.insert(owner.child.id(), identity.clone());
        owner.observe(gate)?;
        Ok(owner)
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
    pub(crate) fn generation(&self) -> &str {
        &self.generation
    }

    pub(crate) fn observe(&mut self, gate: &Gate) -> Result<()> {
        let result = self.scan();
        if result.is_err() {
            self.fault = true;
        }
        gate.generation_observed(
            &self.generation,
            self.pid(),
            &serde_json::to_string(&self.known)?,
            self.fault,
        )?;
        result
    }

    fn scan(&mut self) -> Result<()> {
        let live = snapshot()?;
        for (&pid, identity) in &self.known {
            if let Some(current) = live.get(&pid)
                && (identity.start != current.start || identity.group != current.group)
            {
                return Err("known PID identity changed; no signalling or release".into());
            }
        }
        loop {
            let mut changed = false;
            for (&pid, identity) in &live {
                if self.known.contains_key(&pid) {
                    continue;
                }
                let descendant = self.known.get(&identity.parent).is_some_and(|parent| {
                    live.get(&identity.parent)
                        .is_some_and(|current| current.start == parent.start)
                });
                if descendant {
                    self.known.insert(pid, identity.clone());
                    changed = true;
                } else if identity.group == self.pid() {
                    // A descendant can be reparented before observation. The unreaped
                    // direct child reserves this private group ID for this generation.
                    self.known.insert(pid, identity.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn stop(&mut self, gate: &Gate) -> Result<Stopped> {
        self.observe(gate)?;
        if self.fault || self.stopped {
            return Err("ambiguous or already stopped generation".into());
        }
        gate.generation_stopping(&self.generation)?;
        // Never reap the group leader before the last signal: its reserved PID
        // prevents this group ID from being recycled under an unrelated process.
        let group = rustix::process::Pid::from_raw(self.pid() as i32).ok_or("invalid child PID")?;
        for signal in [rustix::process::Signal::TERM, rustix::process::Signal::KILL] {
            if snapshot()?
                .values()
                .all(|identity| identity.group != self.pid() || identity.state.starts_with('Z'))
            {
                break;
            }
            match rustix::process::kill_process_group(group, signal) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => {
                    return Err(format!("owned group signal {signal:?} failed: {error}").into());
                }
            }
            let until = Instant::now() + Duration::from_millis(800);
            while Instant::now() < until {
                self.observe(gate)?;
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        let reap_deadline = Instant::now() + Duration::from_secs(3);
        while self.child.try_wait()?.is_none() {
            if Instant::now() >= reap_deadline {
                return Err("captured child did not exit".into());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        self.stopped = true;
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            let live = snapshot()?;
            if live.values().all(|identity| identity.group != self.pid())
                && self.known.keys().all(|pid| !live.contains_key(pid))
            {
                return Ok(Stopped {
                    generation: self.generation.clone(),
                    repository: self.repository.clone(),
                    evidence: serde_json::json!({
                        "contract": "trusted-foreground-v1", "child_reaped": true,
                        "owned_group_absent": true, "observed_descendants_absent": true,
                        "observed_process_count": self.known.len()
                    })
                    .to_string(),
                });
            }
            if Instant::now() >= until {
                return Err(
                    "escaped, reused or surviving process; lease retained, no unowned signal"
                        .into(),
                );
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if !self.stopped {
            // The unreaped direct child still reserves this owned group. This
            // best-effort cleanup never signals other groups or issues evidence.
            if let Some(group) = rustix::process::Pid::from_raw(self.pid() as i32) {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
                std::thread::sleep(Duration::from_millis(100));
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Admission;

    #[test]
    fn refuses_unmanaged_persisted_work_and_runtime_rebinding_before_spawn() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let gate = Gate::open(&root.path().join("gate")).unwrap();
        let runtime = root.path().join("runtime");
        private_directory(&runtime).unwrap();
        private_directory(&runtime.join("data")).unwrap();
        fs::write(
            runtime.join("data/unknown-executor.db"),
            "unverified queued work",
        )
        .unwrap();
        let config = Config {
            executable: PathBuf::from("/bin/sh"),
            runtime_directory: runtime.clone(),
            mcp_servers: vec![],
        };
        assert!(Supervisor::launch(&config, &repository, 40000, "synthetic", &gate).is_err());
        assert_eq!(
            gate.inspect(&repository).unwrap()["supervisor"],
            serde_json::Value::Null
        );
        gate.register_runtime(&repository, &runtime, Path::new("/bin/sh"))
            .unwrap();
        assert!(
            gate.managed_runtime(
                &repository,
                &root.path().join("other"),
                Path::new("/bin/sh")
            )
            .is_err()
        );
    }

    fn fixture(script: &str) -> (tempfile::TempDir, Gate, Supervisor) {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let gate = Gate::open(&root.path().join("gate")).unwrap();
        let lock = exclusive_lock(&root.path().join("runtime")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).current_dir(&repository);
        let owner = Supervisor::spawn(command, &repository, lock, &gate).unwrap();
        assert!(matches!(
            gate.acquire_run(&repository, "demo", "same-session", 1_000)
                .unwrap(),
            Admission::Acquired(_)
        ));
        gate.bind_generation(owner.generation(), &repository)
            .unwrap();
        (root, gate, owner)
    }

    #[test]
    fn real_foreground_descendants_stop_before_exact_release_and_resumption() {
        let (_root, gate, mut owner) = fixture(
            "trap 'wait; exit 0' TERM; /bin/sh -c 'while :; do echo beat >> heartbeat; sleep 0.05; done' & wait",
        );
        std::thread::sleep(Duration::from_millis(180));
        owner.observe(&gate).unwrap();
        assert!(owner.known.len() >= 3);
        gate.generation_quiescent(owner.generation()).unwrap();
        let proof = owner.stop(&gate).unwrap();
        let heartbeat = fs::read(owner.repository.join("heartbeat")).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            fs::read(owner.repository.join("heartbeat")).unwrap(),
            heartbeat
        );
        gate.finish_generation(&proof).unwrap();
        assert_eq!(gate.inspect(&owner.repository).unwrap()["blocked"], false);
        assert!(matches!(
            gate.acquire_run(&owner.repository, "demo", "same-session", 2_000)
                .unwrap(),
            Admission::Acquired(_)
        ));
        assert!(gate.finish_generation(&proof).is_err());
        assert_eq!(gate.inspect(&owner.repository).unwrap()["blocked"], true);
    }

    #[test]
    fn stop_without_quiescent_state_and_unrelated_survivor_never_unlock() {
        let (_root, gate, mut owner) = fixture("exec sleep 60");
        let mut unrelated = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let identity = snapshot().unwrap()[&unrelated.id()].clone();
        owner.known.insert(unrelated.id(), identity);
        assert!(owner.stop(&gate).is_err());
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "must not signal another group"
        );
        assert_eq!(gate.inspect(&owner.repository).unwrap()["blocked"], true);
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    #[test]
    fn archive_failure_rolls_back_release_and_preserves_exact_stop_receipt() {
        let (root, gate, mut owner) = fixture("exec sleep 60");
        gate.generation_quiescent(owner.generation()).unwrap();
        let proof = owner.stop(&gate).unwrap();
        let database = rusqlite::Connection::open(root.path().join("gate/gate.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_archive BEFORE INSERT ON completed_runs
             BEGIN SELECT RAISE(FAIL, 'synthetic archive failure'); END;",
            )
            .unwrap();
        assert!(gate.finish_generation(&proof).is_err());
        assert_eq!(gate.inspect(&owner.repository).unwrap()["blocked"], true);
        database
            .execute_batch("DROP TRIGGER reject_archive")
            .unwrap();
        gate.finish_generation(&proof).unwrap();
        drop(gate);
        let reopened = Gate::open(&root.path().join("gate")).unwrap();
        let state = reopened.inspect(&owner.repository).unwrap();
        assert_eq!(state["blocked"], false);
        assert_eq!(state["last_completed"]["session"], "same-session");
        assert_eq!(state["last_completed"]["generation"], proof.generation);
    }

    #[test]
    fn restart_recovers_only_quiescent_stopping_generation_with_absent_processes() {
        let (root, gate, mut owner) = fixture("exec sleep 60");
        gate.generation_quiescent(owner.generation()).unwrap();
        gate.generation_stopping(owner.generation()).unwrap();
        let repository = owner.repository.clone();
        gate.recover().unwrap();
        assert_eq!(gate.inspect(&repository).unwrap()["blocked"], true);
        assert!(gate.begin_generation(&repository).is_err());
        owner.child.kill().unwrap();
        owner.child.wait().unwrap();
        owner.stopped = true;
        drop(gate);
        let reopened = Gate::open(&root.path().join("gate")).unwrap();
        reopened.recover().unwrap();
        assert_eq!(reopened.inspect(&repository).unwrap()["blocked"], false);
        assert!(reopened.begin_generation(&repository).is_ok());
    }

    #[test]
    fn crash_before_quiescence_and_identity_mismatch_remain_quarantined() {
        let (root, gate, mut owner) = fixture("exec sleep 60");
        owner.known.get_mut(&owner.pid()).unwrap().start = "reused".to_owned();
        assert!(owner.observe(&gate).is_err());
        assert!(owner.stop(&gate).is_err());
        assert!(owner.child.try_wait().unwrap().is_none());
        let repository = owner.repository.clone();
        drop(owner);
        drop(gate);
        let reopened = Gate::open(&root.path().join("gate")).unwrap();
        reopened.recover().unwrap();
        assert_eq!(reopened.inspect(&repository).unwrap()["blocked"], true);
        assert!(reopened.begin_generation(&repository).is_err());
    }
}
