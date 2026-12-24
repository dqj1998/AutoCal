//! Trusted foreground lifecycle, not adversarial process containment.
use crate::gate::Gate;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// BrowserSkill scope owned by one supervised repository. Runs for a repository
/// are serialized by the lease, so a stable scope lets the coordinator close
/// every tab the executor opened when the run ends.
pub(crate) fn browser_scope(repository: &Path) -> String {
    let name: String = repository
        .file_name()
        .map(|name| {
            name.to_string_lossy()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .take(40)
                .collect()
        })
        .unwrap_or_default();
    format!(
        "autocal-{}",
        if name.is_empty() { "project" } else { &name }
    )
}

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

fn snapshot_once() -> Result<BTreeMap<u32, Identity>> {
    let output = Command::new("/bin/ps")
        .env("LC_ALL", "C")
        .args(["-axo", "pid=,ppid=,pgid=,stat=,lstart="])
        .output()?;
    if !output.status.success() {
        return Err("process inspection failed".into());
    }
    let mut processes = BTreeMap::new();
    for line in std::str::from_utf8(&output.stdout)?.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 9 {
            return Err("ambiguous process identity".into());
        }
        // pid, ppid, pgid and stat are single tokens; the remaining fields are
        // the five-part start time. Joining them tolerates extra spacing or a
        // future `ps` change that adds a token without losing the identity.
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

fn snapshot() -> Result<BTreeMap<u32, Identity>> {
    match snapshot_once() {
        Ok(processes) => Ok(processes),
        Err(first) => {
            // A single `ps` failure must not abort a long-running generation.
            // Retry once before reporting the fault to the watchdog.
            std::thread::sleep(Duration::from_millis(50));
            snapshot_once().map_err(|_| first)
        }
    }
}

/// A zombie has already exited and can no longer be signalled or observed as
/// work. It occupies a process-table slot only until its parent collects it, so
/// counting it as a survivor would block every absence proof forever.
fn zombie(identity: &Identity) -> bool {
    identity.state.starts_with('Z')
}

/// Signals one confirmed owned process group.
///
/// On macOS `killpg` returns `EPERM` instead of `ESRCH` when every remaining
/// member of the target group is a zombie (already exited, not yet reaped).
/// A process can exit between the snapshot that selected this group and the
/// signal itself, so re-check the live snapshot after `EPERM`: if no non-zombie
/// process remains in the group it is already stopped. A live survivor that
/// cannot be signalled is still a verification failure.
fn signal_owned_group(group: u32, signal: rustix::process::Signal) -> Result<()> {
    let pid = rustix::process::Pid::from_raw(group as i32).ok_or("invalid owned process group")?;
    match rustix::process::kill_process_group(pid, signal) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => {
            if error == rustix::io::Errno::PERM {
                let live = snapshot()?;
                if !live
                    .values()
                    .any(|identity| identity.group == group && !zombie(identity))
                {
                    return Ok(());
                }
            }
            Err(format!("owned group signal {signal:?} failed: {error}").into())
        }
    }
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

fn link_login_keychain(runtime: &Path, login_home: &Path) -> Result<()> {
    let source = login_home.join("Library/Keychains");
    if !source.is_dir() {
        return Ok(());
    }
    let library = runtime.join("home/Library");
    fs::create_dir_all(&library)?;
    let link = library.join("Keychains");
    match fs::symlink_metadata(&link) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            if fs::read_link(&link)? != source {
                fs::remove_file(&link)?;
                std::os::unix::fs::symlink(&source, &link)?;
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(&source, &link)?;
        }
        Err(error) => return Err(error.into()),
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
    version: Option<String>,
    _runtime_lock: File,
}

/// Reads the executor's own version from `<executable> --version`.
/// The coordinator only requires the running executor to report the version of
/// the binary it launched, so a newer compatible executor no longer has to be
/// pinned to one hardcoded release.
pub(crate) fn parse_version(text: &str) -> Option<String> {
    let token = text.split_whitespace().last()?;
    let version = token.trim_start_matches('v');
    if version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c == '+')
        || !version.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(version.to_owned())
}

fn probe_version(executable: &Path) -> Option<String> {
    let output = Command::new(executable)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_version(&String::from_utf8_lossy(&output.stdout))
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
    // A zombie is already reaped-pending, not a survivor: the dead leaf is
    // collected by its own parent, and recovery does not signal it.
    if known
        .keys()
        .any(|pid| live.get(pid).is_some_and(|identity| !zombie(identity)))
        || live
            .values()
            .any(|identity| identity.group == pid && !zombie(identity))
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
        let version = probe_version(&executable);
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
        // macOS resolves the default login keychain through $HOME. Without
        // this link, tasks that launch Chrome with a fresh temporary profile
        // (e.g. headless render checks) get a "Keychain Not Found" dialog from
        // SecurityAgent on every launch. Link only the keychain directory so
        // the rest of the isolated HOME stays untouched.
        if let Some(home) = std::env::var_os("HOME") {
            link_login_keychain(&runtime, Path::new(&home))?;
        }
        // BrowserSkill publishes its daemon socket under the login home. The
        // executor keeps an isolated HOME, so point only the BrowserSkill
        // control directory at the user's daemon; browser tasks then attach to
        // the already-running Chrome instead of launching one.
        if let Some(home) = std::env::var_os("HOME") {
            let bsk_home = Path::new(&home).join(".bsk");
            if bsk_home.is_dir() {
                command.env("BSK_HOME", bsk_home);
            }
        }
        command
            .env("OPENCODE_SERVER_PASSWORD", password)
            .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("BSK_SCOPE", browser_scope(repository));
        if let Ok(Some(slot)) = gate.browser_slot_for_repository(repository) {
            command.env("BSK_BROWSER", slot);
        }
        command
            .args([
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(repository);
        Self::spawn(command, repository, runtime_lock, version, gate)
    }

    fn spawn(
        mut command: Command,
        repository: &Path,
        runtime_lock: File,
        version: Option<String>,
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
            version,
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
    pub(crate) fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub(crate) fn observe(&mut self, gate: &Gate) -> Result<()> {
        // `scan` sets `fault` only for a confirmed change of the main process
        // identity. Transient process-inspection errors stay recoverable and are
        // reported to the watchdog instead of poisoning the generation forever.
        let result = self.scan();
        gate.generation_observed(
            &self.generation,
            self.pid(),
            &serde_json::to_string(&self.known)?,
            self.fault,
        )?;
        result
    }

    fn scan(&mut self) -> Result<()> {
        let mut live = snapshot()?;
        let main = self.pid();
        if let Some(known) = self.known.get(&main)
            && live
                .get(&main)
                .is_some_and(|current| current.start != known.start || current.group != known.group)
        {
            // The unreaped direct child reserves its PID, so a main identity
            // mismatch is either a rare inspection glitch or a genuine problem.
            // Confirm with a second snapshot before quarantining the generation.
            let confirm = snapshot()?;
            if confirm
                .get(&main)
                .is_some_and(|current| current.start == known.start && current.group == known.group)
            {
                live = confirm;
            }
        }
        let referenced: BTreeSet<u32> = self
            .known
            .iter()
            .filter(|(pid, identity)| identity.parent != **pid)
            .map(|(_, identity)| identity.parent)
            .collect();
        let mut retained = BTreeMap::new();
        for (&pid, identity) in &self.known {
            match live.get(&pid) {
                Some(current)
                    if current.start == identity.start && current.group == identity.group =>
                {
                    retained.insert(pid, identity.clone());
                }
                Some(_) if pid == main => {
                    // A confirmed change of the supervised child itself is not
                    // explainable by normal descendant churn. Quarantine it so
                    // no signal can reach an unrelated process.
                    self.fault = true;
                    return Err("main process identity changed; no signalling or release".into());
                }
                Some(current) => {
                    // A descendant PID can be reused by an unrelated process
                    // (especially during heavy browser/tool churn) or a child
                    // can move to a different process group. Neither makes the
                    // whole run unsafe: the old process is gone or no longer
                    // addressable. Prune the entry instead of aborting.
                    eprintln!(
                        "AutoCal supervisor pruned descendant pid {pid} (start {:?} -> {:?}, group {} -> {})",
                        identity.start, current.start, identity.group, current.group
                    );
                }
                None if pid == main || referenced.contains(&pid) => {
                    // Keep the main identity and any dead parent that still
                    // anchors a live or recorded descendant chain.
                    retained.insert(pid, identity.clone());
                }
                None => {
                    // Dead leaf descendants cannot be signalled or escape; prune
                    // them so a multi-hour browser run does not accumulate
                    // thousands of stale PIDs.
                }
            }
        }
        self.known = retained;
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

    fn owned_groups(&self) -> BTreeSet<u32> {
        let main = self.pid();
        let mut groups = BTreeSet::new();
        groups.insert(main);
        for identity in self.known.values() {
            if identity.group <= 1 {
                continue;
            }
            if identity.group == main
                || identity.parent == main
                || self.known.contains_key(&identity.parent)
            {
                groups.insert(identity.group);
            }
        }
        groups
    }

    pub(crate) fn stop(&mut self, gate: &Gate) -> Result<Stopped> {
        let outcome = self.stop_foreground(gate);
        if outcome.is_err() && self.reapable() {
            // A failed stop must never leave the captured child unreaped. An
            // unreaped direct child keeps a process-table entry that makes every
            // later absence proof — and therefore every lease release or restart
            // recovery — fail with no signal able to clear it.
            self.reap();
        }
        outcome
    }

    fn stop_foreground(&mut self, gate: &Gate) -> Result<Stopped> {
        self.observe(gate)?;
        if self.fault {
            return Err("ambiguous or already stopped generation".into());
        }
        if self.stopped {
            // The captured child was collected by an earlier attempt but the
            // absence proof did not pass. Re-proving absence signals nothing and
            // lets a survivor that has since exited release the lease without a
            // service restart.
            return self.verify_absent();
        }
        gate.generation_stopping(&self.generation)?;
        // Never reap the group leader before the last signal: its reserved PID
        // prevents this group ID from being recycled under an unrelated process.
        for signal in [rustix::process::Signal::TERM, rustix::process::Signal::KILL] {
            let live = snapshot()?;
            let active: Vec<u32> = self
                .owned_groups()
                .into_iter()
                .filter(|group| {
                    live.values()
                        .any(|identity| identity.group == *group && !zombie(identity))
                })
                .collect();
            if active.is_empty() {
                break;
            }
            for group in active {
                signal_owned_group(group, signal)?;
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
        self.verify_absent()
    }

    /// Release proof: every owned group and every recorded identity must be gone
    /// or collected. Zombies count as gone because they can no longer run, hold a
    /// port or touch the repository.
    fn verify_absent(&self) -> Result<Stopped> {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            let live = snapshot()?;
            let groups = self.owned_groups();
            if live
                .values()
                .all(|identity| zombie(identity) || !groups.contains(&identity.group))
                && self
                    .known
                    .keys()
                    .all(|pid| live.get(pid).is_none_or(zombie))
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

    /// The captured child is still provably the process this generation launched,
    /// so collecting it cannot signal an unrelated process: no identity fault,
    /// and the live identity either matches or is already gone.
    fn reapable(&mut self) -> bool {
        if self.fault {
            return false;
        }
        let main = self.pid();
        let Some(known) = self.known.get(&main) else {
            return false;
        };
        match snapshot() {
            Ok(live) => live
                .get(&main)
                .is_none_or(|current| current.start == known.start && current.group == known.group),
            Err(_) => false,
        }
    }

    /// Collects the captured child and its private group. The unreaped direct
    /// child reserves the group ID, so these signals cannot reach an unrelated
    /// process group.
    fn reap(&mut self) {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return;
        }
        if let Some(group) = rustix::process::Pid::from_raw(self.pid() as i32) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
            std::thread::sleep(Duration::from_millis(100));
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if !self.stopped {
            // Best-effort cleanup never issues evidence.
            self.reap();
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

    #[test]
    fn runtime_home_links_login_keychain_when_present() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("login");
        fs::create_dir_all(login.join("Library/Keychains")).unwrap();
        let runtime = root.path().join("runtime");
        private_directory(&runtime).unwrap();
        private_directory(&runtime.join("home")).unwrap();
        link_login_keychain(&runtime, &login).unwrap();
        let link = runtime.join("home/Library/Keychains");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&link).unwrap(),
            login.join("Library/Keychains")
        );
        // Existing link is idempotent, and a missing login keychain is a no-op.
        link_login_keychain(&runtime, &login).unwrap();
        let bare = root.path().join("bare");
        fs::create_dir_all(bare.join("home")).unwrap();
        link_login_keychain(&bare, &root.path().join("missing")).unwrap();
        assert!(!bare.join("home/Library/Keychains").exists());
    }

    fn fixture(script: &str) -> (tempfile::TempDir, Gate, Supervisor) {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        let gate = Gate::open(&root.path().join("gate")).unwrap();
        let lock = exclusive_lock(&root.path().join("runtime")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).current_dir(&repository);
        let owner =
            Supervisor::spawn(command, &repository, lock, Some("test".into()), &gate).unwrap();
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
    fn restart_recovers_quiescent_blocked_generation_only_when_absent() {
        let (root, gate, mut owner) = fixture("exec sleep 60");
        gate.generation_quiescent(owner.generation()).unwrap();
        gate.generation_stopping(owner.generation()).unwrap();
        gate.generation_observed(
            owner.generation(),
            owner.pid(),
            &serde_json::to_string(&owner.known).unwrap(),
            true,
        )
        .unwrap();
        let repository = owner.repository.clone();
        gate.recover().unwrap();
        assert_eq!(
            gate.inspect(&repository).unwrap()["blocked"],
            true,
            "a live owned process must keep the generation quarantined"
        );
        owner.child.kill().unwrap();
        owner.child.wait().unwrap();
        owner.stopped = true;
        drop(owner);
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

    #[test]
    fn reused_or_dead_descendant_pids_are_pruned_without_faulting() {
        let (_root, gate, mut owner) = fixture("exec sleep 60");
        let mut unrelated = Command::new("/bin/sleep").arg("2").spawn().unwrap();
        let live = snapshot().unwrap();
        assert!(!owner.known.contains_key(&unrelated.id()));
        let mut reused = live.get(&unrelated.id()).unwrap().clone();
        reused.start = "reused-pid".into();
        owner.known.insert(unrelated.id(), reused);
        let dead = 999_999_u32;
        if !live.contains_key(&dead) {
            owner.known.insert(
                dead,
                Identity {
                    parent: dead,
                    group: dead,
                    state: "R".into(),
                    start: "dead".into(),
                },
            );
        }
        assert!(owner.observe(&gate).is_ok());
        assert!(!owner.known.contains_key(&unrelated.id()));
        assert!(!owner.known.contains_key(&dead));
        unrelated.kill().unwrap();
        let _ = unrelated.wait();
    }

    #[test]
    fn regrouped_descendant_is_pruned_without_faulting() {
        let (_root, gate, mut owner) = fixture("exec sleep 60");
        let mut unrelated = Command::new("/bin/sleep").arg("2").spawn().unwrap();
        let live = snapshot().unwrap();
        let mut moved = live.get(&unrelated.id()).unwrap().clone();
        // Same live process, but the recorded identity claims it belonged to
        // the supervised private group. This previously faulted the run.
        moved.group = owner.pid();
        owner.known.insert(unrelated.id(), moved);
        assert!(owner.observe(&gate).is_ok());
        assert!(!owner.known.contains_key(&unrelated.id()));
        unrelated.kill().unwrap();
        let _ = unrelated.wait();
    }

    #[test]
    fn stop_that_cannot_enter_signal_phase_still_reaps_the_captured_child() {
        let (_root, gate, mut owner) = fixture("exec sleep 60");
        // A generation that is no longer RUNNING cannot begin signalling, so the
        // stop fails before the reap loop: the exact window that used to leak an
        // unreaped zombie.
        gate.generation_quiescent(owner.generation()).unwrap();
        gate.generation_stopping(owner.generation()).unwrap();
        let pid = owner.pid();
        let mut unrelated = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        assert!(owner.stop(&gate).is_err());
        assert!(
            !snapshot().unwrap().contains_key(&pid),
            "a failed stop must not leave the captured child running or unreaped"
        );
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "must not signal another group"
        );
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    #[test]
    fn recovery_ignores_a_zombie_that_can_never_be_signalled() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        fs::create_dir_all(repository.join(".git")).unwrap();
        // A private group whose leader exits without being collected becomes the
        // zombie that this recovery proof must treat as gone.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let live = snapshot().unwrap();
            match live.get(&pid) {
                Some(identity) if zombie(identity) => break,
                _ => {}
            }
            assert!(Instant::now() < deadline, "child never became a zombie");
            std::thread::sleep(Duration::from_millis(20));
        }
        let identities: BTreeMap<u32, Identity> = snapshot()
            .unwrap()
            .into_iter()
            .filter(|(live, _)| *live == pid)
            .collect();
        assert_eq!(identities[&pid].group, pid, "private group not established");
        let proof = recover_stopped(
            "generation".into(),
            repository,
            pid,
            &serde_json::to_string(&identities).unwrap(),
        )
        .unwrap();
        assert!(
            proof.is_some(),
            "an unreaped zombie must not block generation recovery"
        );
        let _ = child.try_wait();
    }

    #[test]
    fn zombie_only_process_group_permission_error_counts_as_stopped() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let live = snapshot().unwrap();
            if live.get(&pid).is_some_and(zombie) {
                break;
            }
            assert!(Instant::now() < deadline, "child never became a zombie");
            std::thread::sleep(Duration::from_millis(20));
        }
        let live = snapshot().unwrap();
        assert_eq!(live[&pid].group, pid, "private group not established");
        // macOS returns EPERM for killpg when only unreaped zombies remain in
        // the group. That already-stopped group must verify as gone rather than
        // quarantining the generation and repository lease.
        signal_owned_group(pid, rustix::process::Signal::KILL).unwrap();
        let _ = child.try_wait();
    }

    #[test]
    fn stop_signals_each_confirmed_owned_process_group() {
        let (_root, gate, mut owner) = fixture("exec sleep 60");
        let mut separate = Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let identity = snapshot().unwrap()[&separate.id()].clone();
        owner.known.insert(
            separate.id(),
            Identity {
                parent: owner.pid(),
                ..identity
            },
        );
        let waiter = std::thread::spawn(move || {
            let _ = separate.wait();
        });
        let _proof = owner.stop(&gate).unwrap();
        waiter.join().unwrap();
    }
}
