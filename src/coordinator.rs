use crate::gate::{Admission, Gate};
use crate::supervisor::{self, Supervisor};
use axum::body::{Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[path = "execution.rs"]
pub(crate) mod execution;

const BODY_LIMIT: usize = 1024 * 1024;
// Executor message snapshots include tool outputs (PDF/image reads, logs), so a
// 4 MiB cap rejects otherwise healthy long runs. Message reads below are
// bounded to a small tail; this larger cap is a safety net for one large tool
// result, not a reason to fetch the whole session.
const RESPONSE_LIMIT: usize = 64 * 1024 * 1024;
// A graceful stop must finish within this budget; otherwise the owned executor
// is force-stopped and its lease released instead of blocking later runs.
const QUIESCE_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_PAGE_LIMIT: usize = 100;
const SESSION_PAGE_MAX: usize = 200;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    execution_mode: String,
    listen: SocketAddr,
    token: String,
    state_directory: PathBuf,
    projects: BTreeMap<String, Project>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    directory: PathBuf,
    executor_url: String,
    executor_password: String,
    #[serde(default)]
    supervisor: Option<supervisor::Config>,
}

struct App {
    token: String,
    projects: BTreeMap<String, Project>,
    gate: Arc<Mutex<Gate>>,
    client: reqwest::Client,
    supervisors: Arc<Mutex<BTreeMap<PathBuf, Supervisor>>>,
    schedule: Option<crate::config::Config>,
    fixture: Option<PathBuf>,
    lifecycle: tokio::sync::Mutex<()>,
    _state_lock: fs::File,
}

#[derive(Debug)]
struct Fault(StatusCode, &'static str);

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        eprintln!("M0 coordinator: HTTP {} {}", self.0.as_u16(), self.1);
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

fn alias_valid(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 64
        && alias.as_bytes()[0].is_ascii_alphanumeric()
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn load(path: &Path) -> Result<Config> {
    let uid = rustix::process::getuid();
    if uid.is_root() || uid != rustix::process::geteuid() {
        return Err("coordinator refuses root or a changed effective UID".into());
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file()
        || metadata.uid() != uid.as_raw()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > 65536
    {
        return Err(
            "coordinator config must be an owned private regular file, at most 64 KiB".into(),
        );
    }
    let config: Config = serde_json::from_slice(&fs::read(path)?).map_err(|error| {
        format!(
            "invalid coordinator config at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    Ok(config)
}

fn prepare(config: Config) -> Result<(SocketAddr, Arc<App>)> {
    prepare_service(config, None)
}

fn prepare_service(
    mut config: Config,
    schedule: Option<crate::config::Config>,
) -> Result<(SocketAddr, Arc<App>)> {
    if config.execution_mode != "trusted-account" {
        return Err("explicit trusted-account mode is required".into());
    }
    if !config.listen.ip().is_loopback() {
        return Err("coordinator must listen on a loopback address".into());
    }
    if config.token.len() < 32 || !config.token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(
            "coordinator token must contain at least 32 header-safe ASCII characters".into(),
        );
    }
    if !config.state_directory.is_absolute() || config.projects.is_empty() {
        return Err("an absolute state directory and registered projects are required".into());
    }
    for (alias, project) in &mut config.projects {
        if !alias_valid(alias) || !project.directory.is_absolute() {
            return Err("invalid project alias or non-absolute project directory".into());
        }
        project.directory = project.directory.canonicalize()?;
        if !fs::symlink_metadata(project.directory.join(".git"))?.is_dir() {
            return Err("M0 coordinator requires .git directories; worktrees/gitdir symlinks are unsupported".into());
        }
        let url =
            reqwest::Url::parse(&project.executor_url).map_err(|_| "invalid executor origin")?;
        let ip = url
            .host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok());
        if url.scheme() != "http"
            || !ip.is_some_and(|ip| ip.is_loopback())
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || project.executor_password.is_empty()
        {
            return Err("executor must be a password-authenticated loopback HTTP origin".into());
        }
        project.executor_url = url.origin().ascii_serialization();
        if let Some(supervisor) = &project.supervisor {
            if url.host_str() != Some("127.0.0.1") || url.port().is_none() {
                return Err("supervised executor requires explicit IPv4 loopback port".into());
            }
            if supervisor.mcp_servers.iter().any(|name| !alias_valid(name)) {
                return Err("invalid known MCP server name".into());
            }
        }
    }
    let supervised: Vec<_> = config
        .projects
        .values()
        .filter(|project| project.supervisor.is_some())
        .collect();
    if schedule.is_none() && !supervised.is_empty() && config.projects.len() != 1 {
        return Err("M0 supervised lifecycle requires one dedicated project/executor".into());
    }
    let state_lock = supervisor::exclusive_lock(&config.state_directory)?;
    let gate = Gate::open(&config.state_directory)?;
    gate.recover()?;
    // The supervised prompt path resolves a session location through
    // `known_sessions`, so the schema must exist even for the M0 coordinator
    // that never dispatches Calendar runs.
    crate::outbox::initialize(&gate)?;
    let mut owned = BTreeMap::new();
    for project in supervised.into_iter().filter(|_| schedule.is_none()) {
        if !owned.contains_key(&project.directory) {
            owned.insert(project.directory.clone(), launch(project, &gate)?);
        }
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .http1_only()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(10))
        .build()?;
    Ok((
        config.listen,
        Arc::new(App {
            token: config.token,
            projects: config.projects,
            gate: Arc::new(Mutex::new(gate)),
            client,
            supervisors: Arc::new(Mutex::new(owned)),
            schedule,
            fixture: None,
            lifecycle: tokio::sync::Mutex::new(()),
            _state_lock: state_lock,
        }),
    ))
}

fn launch(project: &Project, gate: &Gate) -> Result<Supervisor> {
    let port = reqwest::Url::parse(&project.executor_url)?
        .port()
        .ok_or("missing port")?;
    // Never adopt or stop an existing listener. /api/info PID is also checked after launch.
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    drop(listener);
    Supervisor::launch(
        project.supervisor.as_ref().ok_or("missing supervisor")?,
        &project.directory,
        port,
        &project.executor_password,
        gate,
    )
}

fn supervised_identity(
    app: &App,
    project: &Project,
) -> std::result::Result<Option<(u32, Option<String>)>, Fault> {
    if project.supervisor.is_none() {
        return Ok(None);
    }
    app.supervisors
        .lock()
        .map_err(storage_fault_detail)?
        .get(&project.directory)
        .map(|owner| Some((owner.pid(), owner.version().map(str::to_owned))))
        .ok_or(Fault(
            StatusCode::SERVICE_UNAVAILABLE,
            "owned executor unavailable",
        ))
}

fn check_info(app: &App, project: &Project, info: &[u8]) -> std::result::Result<(), Fault> {
    let value = json_response(info)?;
    // The executor is checked against the version reported by the binary that
    // was actually launched, not a pinned release. A read-only/external executor
    // has no owned process to compare against and is left unverified (legacy mode).
    if let Some((pid, expected_version)) = supervised_identity(app, project)?
        && (value["pid"].as_u64() != Some(u64::from(pid))
            || expected_version.is_some_and(|version| value["version"] != version))
    {
        return Err(Fault(
            StatusCode::BAD_GATEWAY,
            "executor version or owned PID mismatch",
        ));
    }
    Ok(())
}

fn one_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(value)
}

fn authenticated(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) =
        one_header(headers, "authorization").and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    value.len() == token.len()
        && value
            .bytes()
            .zip(token.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Read,
    Messages,
    Prompt,
    Interrupt,
}

fn operation(method: &Method, path: &str) -> std::result::Result<(Operation, String), Fault> {
    let segments: Vec<_> = path.split('/').collect();
    if segments.len() < 4
        || !segments[0].is_empty()
        || segments[1] != "api"
        || segments[2] != "session"
    {
        return Err(Fault(
            StatusCode::NOT_IMPLEMENTED,
            "API route is not enabled by the M0 coordinator",
        ));
    }
    let session = segments[3];
    if session.is_empty()
        || session.len() > 128
        || !session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Fault(StatusCode::BAD_REQUEST, "invalid session ID"));
    }
    let action = match (method, &segments[4..]) {
        (&Method::GET, []) => Operation::Read,
        (&Method::GET, ["message"]) => Operation::Messages,
        (&Method::POST, ["prompt"]) => Operation::Prompt,
        (&Method::POST, ["interrupt"]) => Operation::Interrupt,
        _ => {
            return Err(Fault(
                StatusCode::NOT_IMPLEMENTED,
                "API route is not enabled by the M0 coordinator",
            ));
        }
    };
    Ok((action, session.to_owned()))
}

async fn upstream(
    app: &App,
    project: &Project,
    method: Method,
    path: &str,
    body: Bytes,
) -> std::result::Result<(StatusCode, Bytes), Fault> {
    if app.schedule.is_some() && project.supervisor.is_some() {
        let gate = app.gate.clone();
        let owners = app.supervisors.clone();
        let target = project.clone();
        let launched = tokio::task::spawn_blocking(move || {
            let gate = gate.lock().map_err(storage_fault_detail)?;
            let mut owners = owners.lock().map_err(storage_fault_detail)?;
            if owners.contains_key(&target.directory) {
                return Ok(false);
            }
            owners.insert(
                target.directory.clone(),
                launch(&target, &gate).map_err(storage_fault_detail)?,
            );
            Ok::<_, Fault>(true)
        })
        .await
        .map_err(storage_fault_detail)??;
        if launched {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            loop {
                // Only readiness reads may repeat; the caller's mutation is never retried.
                match tokio::time::timeout_at(
                    deadline,
                    upstream_request(app, project, Method::GET, "/api/info", Bytes::new()),
                )
                .await
                {
                    Ok(Ok((_, info))) => {
                        check_info(app, project, &info)?;
                        break;
                    }
                    _ if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    _ => {
                        return Err(Fault(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "owned executor startup timed out",
                        ));
                    }
                }
            }
        }
    }
    upstream_request(app, project, method, path, body).await
}

async fn upstream_request(
    app: &App,
    project: &Project,
    method: Method,
    path: &str,
    body: Bytes,
) -> std::result::Result<(StatusCode, Bytes), Fault> {
    let mut response = app
        .client
        .request(method, format!("{}{path}", project.executor_url))
        .basic_auth("opencode", Some(&project.executor_password))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| {
            Fault(
                StatusCode::BAD_GATEWAY,
                "executor request failed; no retry or automatic unlock",
            )
        })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(Fault(StatusCode::BAD_GATEWAY, "executor redirect refused"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        Fault(
            StatusCode::BAD_GATEWAY,
            "executor response lost; no retry or automatic unlock",
        )
    })? {
        if bytes.len() + chunk.len() > RESPONSE_LIMIT {
            return Err(Fault(
                StatusCode::BAD_GATEWAY,
                "executor response exceeds limit",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(Fault(
            if status.is_client_error() {
                status
            } else {
                StatusCode::BAD_GATEWAY
            },
            "executor rejected request; submitted leases remain blocked",
        ));
    }
    Ok((status, Bytes::from(bytes)))
}

fn json_response(bytes: &[u8]) -> std::result::Result<Value, Fault> {
    serde_json::from_slice(bytes)
        .map_err(|_| Fault(StatusCode::BAD_GATEWAY, "invalid executor JSON response"))
}

fn now_ms() -> std::result::Result<i64, Fault> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
        .ok_or(Fault(
            StatusCode::SERVICE_UNAVAILABLE,
            "wall clock unavailable",
        ))
}

async fn with_gate<T: Send + 'static>(
    app: &App,
    action: impl FnOnce(&Gate) -> std::result::Result<T, Fault> + Send + 'static,
) -> std::result::Result<T, Fault> {
    let gate = app.gate.clone();
    tokio::task::spawn_blocking(move || {
        let gate = gate.lock().map_err(storage_fault_detail)?;
        observed_now(&gate)?;
        action(&gate)
    })
    .await
    .map_err(storage_fault_detail)?
}

fn observed_now(gate: &Gate) -> std::result::Result<i64, Fault> {
    match crate::clock::sample() {
        Ok(sample) => {
            gate.observe_time(&sample).map_err(storage_fault_detail)?;
            Ok(sample.wall_ms)
        }
        Err(_) => {
            gate.fault_clock().map_err(storage_fault_detail)?;
            // A latched fault requests stop for every in-flight run regardless of its UTC deadline.
            Ok(0)
        }
    }
}

fn storage_fault() -> Fault {
    Fault(
        StatusCode::SERVICE_UNAVAILABLE,
        "durable lifecycle storage unavailable",
    )
}

static LAST_STORAGE_DETAIL: std::sync::Mutex<Option<(std::time::Instant, String)>> =
    std::sync::Mutex::new(None);

/// Preserve the underlying storage/SQLite/clock error for diagnostics while
/// keeping the stable public fault code. Details are bounded and never include
/// credentials or event text.
fn storage_fault_detail(error: impl std::fmt::Display) -> Fault {
    let detail: String = error.to_string().chars().take(400).collect();
    eprintln!("AutoCal durable lifecycle storage detail: {detail}");
    if let Ok(mut slot) = LAST_STORAGE_DETAIL.lock() {
        *slot = Some((std::time::Instant::now(), detail));
    }
    storage_fault()
}

fn take_storage_detail() -> Option<String> {
    let mut slot = LAST_STORAGE_DETAIL.lock().ok()?;
    slot.take()
        .filter(|(at, _)| at.elapsed() <= std::time::Duration::from_secs(5))
        .map(|(_, detail)| detail)
}

async fn reserve(
    app: &App,
    project: &Project,
    alias: &str,
    session: &str,
) -> std::result::Result<bool, Fault> {
    let directory = project.directory.clone();
    let alias = alias.to_owned();
    let session = session.to_owned();
    with_gate(app, move |gate| {
        match gate
            .acquire_run(&directory, &alias, &session, now_ms()?)
            .map_err(storage_fault_detail)?
        {
            // Dropping the receipt does not release the durable lease.
            Admission::Acquired(_) => Ok(true),
            Admission::Busy(_) => Ok(false),
        }
    })
    .await
}

async fn handle(
    State(app): State<Arc<App>>,
    request: Request,
) -> std::result::Result<Response, Fault> {
    if !authenticated(request.headers(), &app.token) {
        return Err(Fault(
            StatusCode::UNAUTHORIZED,
            "coordinator authentication required",
        ));
    }
    if request.headers().contains_key("origin") || request.uri().query().is_some() {
        return Err(Fault(
            StatusCode::BAD_REQUEST,
            "browser origins and query parameters are unsupported",
        ));
    }
    let _operation = app.lifecycle.lock().await;
    let alias = one_header(request.headers(), "x-autocal-project").ok_or(Fault(
        StatusCode::BAD_REQUEST,
        "one project alias header is required",
    ))?;
    let project = app
        .projects
        .get(alias)
        .ok_or(Fault(StatusCode::NOT_FOUND, "project is not registered"))?;
    if request.method() == Method::GET && request.uri().path() == "/autocal/repository" {
        let directory = project.directory.clone();
        return Ok(Json(
            with_gate(&app, move |gate| {
                gate.inspect(&directory).map_err(storage_fault_detail)
            })
            .await?,
        )
        .into_response());
    }
    if request.method() == Method::GET && request.uri().path() == "/autocal/readiness" {
        let dormant = app.schedule.is_some()
            && project.supervisor.is_some()
            && !app
                .supervisors
                .lock()
                .map_err(storage_fault_detail)?
                .contains_key(&project.directory);
        if !dormant {
            let (_, info) = upstream(&app, project, Method::GET, "/api/info", Bytes::new()).await?;
            check_info(&app, project, &info)?;
        }
        let executor_version = if dormant {
            None
        } else {
            app.supervisors
                .lock()
                .map_err(storage_fault_detail)?
                .get(&project.directory)
                .and_then(|owner| owner.version().map(str::to_owned))
        };
        let directory = project.directory.clone();
        let state = with_gate(&app, move |gate| {
            gate.inspect(&directory).map_err(storage_fault_detail)
        })
        .await?;
        return Ok(Json(json!({
            "protocol": if project.supervisor.is_some() { "autocal-m0-supervised-v1" } else { "autocal-m0-read-v1" },
            "ready": true,
            "execution_mode": "trusted-account",
            "executor_version": executor_version,
            "executor_running": !dormant,
            "blocked": state["blocked"],
            "clock_faulted": state["clock_faulted"],
            "stop_verified": false,
            "unlock_supported": false,
            "supervised_continuation": project.supervisor.is_some()
        }))
        .into_response());
    }
    let alias = alias.to_owned();
    let (action, session) = operation(request.method(), request.uri().path())?;
    let (parts, body) = request.into_parts();
    let body = tokio::time::timeout(Duration::from_secs(5), to_bytes(body, BODY_LIMIT))
        .await
        .map_err(|_| Fault(StatusCode::REQUEST_TIMEOUT, "request body timed out"))?
        .map_err(|_| {
            Fault(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid or oversized request body",
            )
        })?;
    if action == Operation::Prompt {
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| Fault(StatusCode::BAD_REQUEST, "invalid prompt JSON"))?;
        let object = value.as_object().ok_or(Fault(
            StatusCode::BAD_REQUEST,
            "prompt must be a JSON object",
        ))?;
        if object.keys().any(|key| key != "text" && key != "delivery")
            || !object
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            || object.get("delivery").is_some_and(|value| value != "queue")
        {
            return Err(Fault(
                StatusCode::BAD_REQUEST,
                "M0 supports nonempty text prompts with queue delivery only",
            ));
        }
    } else if !body.is_empty()
        && (matches!(action, Operation::Read | Operation::Messages) || body.as_ref() != b"{}")
    {
        return Err(Fault(StatusCode::BAD_REQUEST, "unexpected request body"));
    }

    let (_, info) = upstream(&app, project, Method::GET, "/api/info", Bytes::new()).await?;
    check_info(&app, project, &info)?;
    let (_, bytes) = upstream(
        &app,
        project,
        Method::GET,
        &format!("/api/session/{session}"),
        Bytes::new(),
    )
    .await?;
    let value = json_response(&bytes)?;
    let directory = value["data"]["location"]["directory"]
        .as_str()
        .ok_or(Fault(
            StatusCode::BAD_GATEWAY,
            "executor session has no directory",
        ))?;
    if value["data"]["id"] != session || Path::new(directory) != project.directory {
        return Err(Fault(
            StatusCode::CONFLICT,
            "session does not belong to the selected project",
        ));
    }
    if action == Operation::Read {
        return Ok((
            StatusCode::OK,
            [("content-type", "application/json")],
            bytes,
        )
            .into_response());
    }
    if action == Operation::Messages {
        let (_, messages) = upstream(
            &app,
            project,
            Method::GET,
            &format!("/api/session/{session}/message?order=desc&limit=10"),
            Bytes::new(),
        )
        .await?;
        if !json_response(&messages)?["data"].is_array() {
            return Err(Fault(StatusCode::BAD_GATEWAY, "invalid session timeline"));
        }
        return Ok((
            StatusCode::OK,
            [("content-type", "application/json")],
            messages,
        )
            .into_response());
    }
    if action == Operation::Prompt
        && let Some(regression) = app
            .schedule
            .as_ref()
            .and_then(|config| config.handoff_regression.as_ref())
    {
        let value: Value = serde_json::from_slice(&body).map_err(storage_fault_detail)?;
        regression
            .manual(
                &alias,
                &session,
                value["text"].as_str().ok_or_else(storage_fault)?,
            )
            .map_err(|_| {
                Fault(
                    StatusCode::FORBIDDEN,
                    "single regression permit unavailable; no submission",
                )
            })?;
    } else if action == Operation::Prompt
        && let Some(window) = app
            .schedule
            .as_ref()
            .and_then(|config| config.acceptance_window.as_ref())
    {
        let value: Value = serde_json::from_slice(&body).map_err(storage_fault_detail)?;
        window
            .manual(
                &alias,
                &session,
                value["text"].as_str().ok_or_else(storage_fault)?,
            )
            .map_err(|_| {
                Fault(
                    StatusCode::FORBIDDEN,
                    "bounded acceptance permit unavailable; no submission",
                )
            })?;
    }
    let acquired = reserve(&app, project, &alias, &session).await?;
    if !acquired && action == Operation::Prompt {
        return Err(Fault(
            StatusCode::CONFLICT,
            "repository blocked; stop verification and recovery required",
        ));
    }
    if project.supervisor.is_some() {
        let directory = project.directory.clone();
        let generation = app
            .supervisors
            .lock()
            .map_err(storage_fault_detail)?
            .get(&project.directory)
            .ok_or_else(storage_fault)?
            .generation()
            .to_owned();
        if acquired {
            with_gate(&app, move |gate| {
                gate.bind_generation(&generation, &directory)
                    .map_err(storage_fault_detail)
            })
            .await?;
        } else {
            let run = with_gate(&app, move |gate| {
                gate.generation_run(&generation)
                    .map_err(storage_fault_detail)
            })
            .await?;
            if !run.is_some_and(|(run, _)| run.session == session) {
                return Err(Fault(
                    StatusCode::CONFLICT,
                    "interrupt does not match owned run",
                ));
            }
        }
    }
    if action == Operation::Interrupt {
        let directory = project.directory.clone();
        let session = session.clone();
        with_gate(&app, move |gate| {
            gate.request_stop(&directory, &session)
                .map_err(storage_fault_detail)
        })
        .await?;
    }
    if project.supervisor.is_some() && action == Operation::Prompt {
        let sessions = all_sessions(&app, project).await?;
        let active = data(&app, project, "/api/session/active").await?;
        let inbox = data(&app, project, &format!("/api/session/{session}/inbox")).await?;
        let directory = session_directory(&app, project, &session).await?;
        let shells = data(
            &app,
            project,
            &format!("/api/shell?{}", location_query(&directory)),
        )
        .await?;
        let mcp = data(
            &app,
            project,
            &format!("/api/mcp?{}", location_query(&directory)),
        )
        .await?;
        let known = &project
            .supervisor
            .as_ref()
            .ok_or_else(storage_fault)?
            .mcp_servers;
        if !known_sessions(&app, project, &sessions, Some(&session)).await?
            || !active.as_object().is_some_and(|active| active.is_empty())
            || !array(&inbox)?.is_empty()
            || !array(&shells)?.is_empty()
            || array(&mcp)?.iter().any(|server| {
                !server["name"]
                    .as_str()
                    .is_some_and(|name| known.iter().any(|known| known == name))
            })
        {
            return Err(Fault(
                StatusCode::CONFLICT,
                "pre-existing execution or pending work; lease retained",
            ));
        }
    }
    let body = if action == Operation::Prompt && app.schedule.is_some() {
        let target = session.clone();
        let result=with_gate(&app,move|gate|{
            gate.connection().query_row(
                "SELECT s.result FROM known_sessions k JOIN scheduled_runs s ON s.run_id=k.run_id WHERE k.session=?1 AND s.result IS NOT NULL",
                [target],|row|row.get::<_,String>(0)).optional().map_err(storage_fault_detail)
        }).await?;
        if let Some(result) = result {
            let result: Value = serde_json::from_str(&result).map_err(storage_fault_detail)?;
            if result["session_id"] != session {
                return Err(storage_fault());
            }
            let mut value: Value = serde_json::from_slice(&body).map_err(storage_fault_detail)?;
            value["text"] = json!(crate::handoff::prompt(
                value["text"].as_str().ok_or_else(storage_fault)?,
                &result
            ));
            Bytes::from(value.to_string())
        } else {
            body
        }
    } else {
        body
    };
    let result = upstream(&app, project, parts.method, parts.uri.path(), body).await;
    let directory = project.directory.clone();
    let session = session.clone();
    let acknowledged = result.is_ok();
    with_gate(&app, move |gate| {
        if action == Operation::Interrupt {
            gate.stop_result(&directory, &session, acknowledged)
        } else {
            gate.note(
                &directory,
                &session,
                if acknowledged {
                    "submission_acknowledged_stop_unverified"
                } else {
                    "submission_delivery_unknown"
                },
            )
        }
        .map_err(storage_fault_detail)
    })
    .await?;
    let (status, bytes) = result?;
    if status != StatusCode::NO_CONTENT {
        json_response(&bytes)?;
    }
    if project.supervisor.is_some() && action == Operation::Prompt {
        let value = json_response(&bytes)?;
        let inbox = value["data"]["id"]
            .as_str()
            .filter(|id| alias_valid(id))
            .ok_or(Fault(
                StatusCode::BAD_GATEWAY,
                "missing submission identity; lease retained",
            ))?
            .to_owned();
        let generation = app
            .supervisors
            .lock()
            .map_err(storage_fault_detail)?
            .get(&project.directory)
            .ok_or_else(storage_fault)?
            .generation()
            .to_owned();
        with_gate(&app, move |gate| {
            gate.generation_submission(&generation, &inbox)
                .map_err(storage_fault_detail)
        })
        .await?;
    }
    // Neither a response nor an interrupt acknowledgement proves descendants stopped.
    Ok((
        status,
        [
            ("content-type", "application/json"),
            ("x-autocal-repository-state", "blocked"),
        ],
        bytes,
    )
        .into_response())
}

async fn expire(app: &App) -> std::result::Result<(), Fault> {
    let runs = with_gate(app, |gate| {
        gate.claim_expired(observed_now(gate)?)
            .map_err(storage_fault_detail)
    })
    .await?;
    for run in runs {
        let acknowledged = if let Some(project) = app
            .projects
            .get(&run.project)
            .filter(|project| project.directory == run.repository)
        {
            // Revalidate the original session instead of trusting a possibly changed executor.
            let info = upstream(app, project, Method::GET, "/api/info", Bytes::new()).await;
            let expected_version = app.supervisors.lock().ok().and_then(|owners| {
                owners
                    .get(&project.directory)
                    .and_then(|owner| owner.version().map(str::to_owned))
            });
            let version_ok = match expected_version {
                Some(expected) => info
                    .ok()
                    .and_then(|(_, body)| serde_json::from_slice::<Value>(&body).ok())
                    .is_some_and(|value| value["version"] == expected),
                None => true,
            };
            let response = upstream(
                app,
                project,
                Method::GET,
                &format!("/api/session/{}", run.session),
                Bytes::new(),
            )
            .await;
            let valid = response
                .ok()
                .and_then(|(_, body)| serde_json::from_slice::<Value>(&body).ok())
                .is_some_and(|value| {
                    value["data"]["id"] == run.session
                        && value["data"]["location"]["directory"].as_str()
                            == run.repository.to_str()
                });
            version_ok
                && valid
                && upstream(
                    app,
                    project,
                    Method::POST,
                    &format!("/api/session/{}/interrupt", run.session),
                    Bytes::new(),
                )
                .await
                .is_ok()
        } else {
            false
        };
        with_gate(app, move |gate| {
            gate.stop_result(&run.repository, &run.session, acknowledged)
                .map_err(storage_fault_detail)
        })
        .await?;
    }
    Ok(())
}

async fn data(app: &App, project: &Project, path: &str) -> std::result::Result<Value, Fault> {
    let (_, bytes) = upstream(app, project, Method::GET, path, Bytes::new()).await?;
    let value = json_response(&bytes)?;
    value
        .get("data")
        .cloned()
        .ok_or(Fault(StatusCode::BAD_GATEWAY, "missing lifecycle data"))
}

/// Reads lifecycle data, treating a 404 as "the location/session no longer
/// exists" instead of a fault. Executor sessions outlive their workspaces when
/// a run directory is removed; `/api/session/{id}/permission` then returns
/// `LocationNotFoundError`, which must not block stopping every later run.
async fn data_gone(
    app: &App,
    project: &Project,
    path: &str,
) -> std::result::Result<Option<Value>, Fault> {
    match upstream(app, project, Method::GET, path, Bytes::new()).await {
        Ok((_, bytes)) => {
            let value = json_response(&bytes)?;
            Ok(Some(value.get("data").cloned().ok_or(Fault(
                StatusCode::BAD_GATEWAY,
                "missing lifecycle data",
            ))?))
        }
        Err(fault) if fault.0 == StatusCode::NOT_FOUND => Ok(None),
        Err(fault) => Err(fault),
    }
}

fn array(value: &Value) -> std::result::Result<&Vec<Value>, Fault> {
    value
        .as_array()
        .ok_or(Fault(StatusCode::BAD_GATEWAY, "invalid lifecycle array"))
}

fn item_id(value: &Value) -> std::result::Result<&str, Fault> {
    value["id"]
        .as_str()
        .filter(|id| alias_valid(id))
        .ok_or(Fault(StatusCode::BAD_GATEWAY, "invalid lifecycle ID"))
}

fn location_query(directory: &Path) -> String {
    let mut query = reqwest::Url::parse("http://127.0.0.1").expect("literal URL");
    query
        .query_pairs_mut()
        .append_pair("location[directory]", directory.to_str().unwrap_or(""));
    query.query().unwrap_or("").to_owned()
}

async fn session_directory(
    app: &App,
    project: &Project,
    session: &str,
) -> std::result::Result<PathBuf, Fault> {
    let id = session.to_owned();
    let stored = with_gate(app, move |gate| {
        gate.connection()
            .query_row(
                "SELECT repository FROM known_sessions WHERE session=?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(storage_fault_detail)
    })
    .await?;
    Ok(stored
        .map(PathBuf::from)
        .unwrap_or_else(|| project.directory.clone()))
}

async fn known_sessions(
    app: &App,
    project: &Project,
    sessions: &[Value],
    session: Option<&str>,
) -> std::result::Result<bool, Fault> {
    if session.is_some_and(|id| !sessions.iter().any(|item| item["id"] == id)) {
        return Ok(false);
    }
    if app.schedule.is_none() {
        return Ok(sessions.len() <= 1
            && sessions
                .iter()
                .all(|item| session.is_none_or(|id| item["id"] == id)));
    }
    let expected = project.directory.to_str().unwrap_or("").to_owned();
    let entries = sessions
        .iter()
        .map(|item| {
            Ok::<_, Fault>((
                item_id(item)?.to_owned(),
                item["location"]["directory"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            ))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    with_gate(app, move |gate| {
        for (id, directory) in entries {
            let repository: Option<String> = gate
                .connection()
                .query_row(
                    "SELECT repository FROM known_sessions WHERE session=?1",
                    [&id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_fault_detail)?;
            if directory != expected && repository.as_deref() != Some(directory.as_str()) {
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await
}

/// Terminates every shell command still registered for one executor location.
/// Shells outlive an idle session when the model abandons background work, so
/// both the stop path and the run finalizer have to close them explicitly.
async fn close_shells(app: &App, project: &Project, query: &str) -> std::result::Result<(), Fault> {
    let shells = data_gone(app, project, &format!("/api/shell?{query}"))
        .await?
        .unwrap_or_else(|| json!([]));
    for shell in array(&shells)? {
        let id = item_id(shell)?;
        upstream(
            app,
            project,
            Method::DELETE,
            &format!("/api/shell/{id}?{query}"),
            Bytes::new(),
        )
        .await?;
    }
    Ok(())
}

/// Fetches the complete session list, following the executor's opaque cursor
/// pagination. Older/single-page executors simply omit `cursor.next`.
async fn all_sessions(app: &App, project: &Project) -> std::result::Result<Vec<Value>, Fault> {
    let mut sessions = Vec::new();
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut seen_cursors = std::collections::BTreeSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..SESSION_PAGE_MAX {
        let mut url = reqwest::Url::parse("http://127.0.0.1/api/session").expect("literal URL");
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", &SESSION_PAGE_LIMIT.to_string());
            if let Some(cursor) = &cursor {
                query.append_pair("cursor", cursor);
            }
        }
        let path = format!("/api/session?{}", url.query().unwrap_or(""));
        let (_, bytes) = upstream(app, project, Method::GET, &path, Bytes::new()).await?;
        let envelope = json_response(&bytes)?;
        let page = envelope["data"]
            .as_array()
            .ok_or(Fault(StatusCode::BAD_GATEWAY, "invalid session list"))?;
        for item in page {
            let id = item_id(item)?.to_owned();
            if seen_ids.insert(id) {
                sessions.push(item.clone());
            }
        }
        let next = envelope
            .get("cursor")
            .and_then(|cursor| {
                cursor
                    .get("next")
                    .and_then(Value::as_str)
                    .or_else(|| cursor.as_str())
            })
            .filter(|next| !next.is_empty())
            .map(str::to_owned);
        match next {
            None => return Ok(sessions),
            Some(next) if !seen_cursors.insert(next.clone()) => return Ok(sessions),
            Some(next) => cursor = Some(next),
        }
    }
    Err(Fault(
        StatusCode::BAD_GATEWAY,
        "session pagination limit exceeded",
    ))
}

/// Resolves the location that belongs to this stop. A named session uses its
/// known workspace; shutdown/early-failure stops use the active coordinator
/// run's workspace when present, falling back to the project directory.
async fn target_session_directory(
    app: &App,
    project: &Project,
    session: Option<&str>,
) -> std::result::Result<PathBuf, Fault> {
    if let Some(session) = session {
        return session_directory(app, project, session).await;
    }
    let repository = project
        .directory
        .to_str()
        .ok_or_else(storage_fault)?
        .to_owned();
    let active = with_gate(app, move |gate| {
        gate.connection()
            .query_row(
                "SELECT session FROM coordinator_runs WHERE repository = ?1",
                [repository],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(storage_fault_detail)
    })
    .await?;
    if let Some(active) = active.filter(|session| !session.is_empty()) {
        return session_directory(app, project, &active).await;
    }
    Ok(project.directory.clone())
}

async fn quiesce(
    app: &App,
    project: &Project,
    session: Option<&str>,
) -> std::result::Result<(), Fault> {
    let (_, info) = upstream(app, project, Method::GET, "/api/info", Bytes::new()).await?;
    check_info(app, project, &info)?;
    let sessions = all_sessions(app, project).await?;
    if !known_sessions(app, project, &sessions, session).await? {
        return Err(Fault(
            StatusCode::CONFLICT,
            "unknown executor session; generation retained",
        ));
    }
    let target = target_session_directory(app, project, session).await?;
    let target_text = target.to_str().ok_or_else(storage_fault)?;
    // Only sessions in this stop's workspace can hold live work for this
    // generation. Historical sessions from other workspaces must not be booted
    // or queried; on a large runtime they are the slow path that times out.
    let relevant: Vec<Value> = sessions
        .iter()
        .filter(|item| {
            item["location"]["directory"].as_str() == Some(target_text)
                || session.is_some_and(|id| item["id"] == id)
        })
        .cloned()
        .collect();
    'sessions: for item in &relevant {
        let id = item_id(item)?;
        let Some(inbox) = data_gone(app, project, &format!("/api/session/{id}/inbox")).await?
        else {
            // A session whose location was removed cannot hold live work.
            continue;
        };
        for pending in array(&inbox)? {
            let pending = item_id(pending)?;
            if let Err(fault) = upstream(
                app,
                project,
                Method::DELETE,
                &format!("/api/session/{id}/inbox/{pending}"),
                Bytes::new(),
            )
            .await
            {
                if fault.0 == StatusCode::NOT_FOUND {
                    continue 'sessions;
                }
                return Err(fault);
            }
        }
        if let Err(fault) = upstream(
            app,
            project,
            Method::POST,
            &format!("/api/session/{id}/interrupt"),
            Bytes::new(),
        )
        .await
        {
            if fault.0 == StatusCode::NOT_FOUND {
                continue;
            }
            return Err(fault);
        }
    }
    let query = location_query(&target);
    close_shells(app, project, &query).await?;
    let mcp = data_gone(app, project, &format!("/api/mcp?{query}"))
        .await?
        .unwrap_or_else(|| json!([]));
    let known = project
        .supervisor
        .as_ref()
        .map(|supervisor| supervisor.mcp_servers.as_slice())
        .unwrap_or(&[]);
    for server in array(&mcp)? {
        let name = server["name"]
            .as_str()
            .filter(|name| known.iter().any(|known| known == name))
            .ok_or(Fault(
                StatusCode::CONFLICT,
                "unregistered MCP server; generation retained",
            ))?;
        upstream(
            app,
            project,
            Method::POST,
            &format!("/api/experimental/mcp/{name}/disconnect?{query}"),
            Bytes::new(),
        )
        .await?;
    }
    // Acknowledgements are not evidence: independently read back pending/executing state.
    for _ in 0..30 {
        let active = data(app, project, "/api/session/active").await?;
        let active = active
            .as_object()
            .ok_or(Fault(StatusCode::BAD_GATEWAY, "invalid active sessions"))?;
        let mut empty = active.is_empty();
        for item in &relevant {
            let id = item_id(item)?;
            let Some(inbox) = data_gone(app, project, &format!("/api/session/{id}/inbox")).await?
            else {
                continue;
            };
            empty &= array(&inbox)?.is_empty();
            let Some(permission) =
                data_gone(app, project, &format!("/api/session/{id}/permission")).await?
            else {
                continue;
            };
            empty &= array(&permission)?.is_empty();
        }
        let shells = data_gone(app, project, &format!("/api/shell?{query}"))
            .await?
            .unwrap_or_else(|| json!([]));
        empty &= array(&shells)?.is_empty();
        let mcp = data_gone(app, project, &format!("/api/mcp?{query}"))
            .await?
            .unwrap_or_else(|| json!([]));
        empty &= array(&mcp)?.iter().all(|server| {
            server["status"]["status"] == "disabled"
                && server["name"]
                    .as_str()
                    .is_some_and(|name| known.iter().any(|known| known == name))
        });
        if empty {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(Fault(
        StatusCode::CONFLICT,
        "executor still has pending or active work",
    ))
}

fn note_forced_release(app: &App, project: &Project, reason: &str) {
    if let Some(config) = &app.schedule {
        crate::ops::log_detail(config, "lease_forced_release_after_stop_failure", reason);
    }
    eprintln!(
        "AutoCal quiesce failed for {} ({reason}); forcing owned executor stop and lease release",
        project.directory.display()
    );
}

async fn rotate(
    app: &App,
    project: &Project,
    session: Option<&str>,
    restart: bool,
    force_after_quiesce_failure: bool,
) -> std::result::Result<(), Fault> {
    if app.schedule.is_some()
        && !app
            .supervisors
            .lock()
            .map_err(storage_fault_detail)?
            .contains_key(&project.directory)
    {
        return Ok(());
    }
    let quiesce_failure =
        match tokio::time::timeout(QUIESCE_TIMEOUT, quiesce(app, project, session)).await {
            Ok(Ok(())) => None,
            Ok(Err(fault)) => Some(fault),
            Err(_) => Some(Fault(StatusCode::GATEWAY_TIMEOUT, "quiesce_timed_out")),
        };
    if let Some(fault) = &quiesce_failure {
        if !force_after_quiesce_failure {
            return Err(Fault(fault.0, fault.1));
        }
        // Graceful API quiescence failed or timed out. The supervisor still owns
        // the entire process group, so force-stop it, verify absence and release
        // the lease instead of blocking every later run for this repository.
        note_forced_release(app, project, fault.1);
    }
    let forced_reason = quiesce_failure.map(|fault| fault.1.to_owned());
    let restart = restart && app.schedule.is_none();
    let gate = app.gate.clone();
    let supervisor = app.supervisors.clone();
    let project = project.clone();
    tokio::task::spawn_blocking(move || {
        let gate = gate.lock().map_err(storage_fault_detail)?;
        let mut slot = supervisor.lock().map_err(storage_fault_detail)?;
        let owner = slot.get_mut(&project.directory).ok_or_else(storage_fault)?;
        gate.generation_quiescent(owner.generation())
            .map_err(storage_fault_detail)?;
        let proof = owner.stop(&gate).map_err(|error| {
            // Keep the exact reason: the operator-visible fault string is stable,
            // so without this line a quarantined lease has no diagnosable cause.
            eprintln!(
                "AutoCal supervisor stop unverified for {}: {error}",
                project.directory.display()
            );
            Fault(
                StatusCode::CONFLICT,
                "owned stop unverified; lease retained",
            )
        })?;
        let proof = if let Some(reason) = forced_reason {
            let mut evidence: Value =
                serde_json::from_str(&proof.evidence).unwrap_or_else(|_| json!({}));
            evidence["forced_release_after_quiesce_failure"] = json!(true);
            evidence["quiesce_failure"] = json!(reason);
            crate::supervisor::Stopped {
                generation: proof.generation,
                repository: proof.repository,
                evidence: evidence.to_string(),
            }
        } else {
            proof
        };
        gate.finish_generation(&proof)
            .map_err(storage_fault_detail)?;
        slot.remove(&project.directory);
        if restart {
            slot.insert(
                project.directory.clone(),
                launch(&project, &gate).map_err(storage_fault_detail)?,
            );
        }
        Ok(())
    })
    .await
    .map_err(storage_fault_detail)?
}

async fn reconcile(app: Arc<App>) -> std::result::Result<(), Fault> {
    let _operation = app.lifecycle.lock().await;
    if !app
        .projects
        .values()
        .any(|project| project.supervisor.is_some())
    {
        return expire(&app).await;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut tasks = tokio::task::JoinSet::new();
    for project in app
        .projects
        .values()
        .filter(|project| project.supervisor.is_some())
    {
        if seen.insert(project.directory.clone()) {
            let app = app.clone();
            let project = project.clone();
            tasks.spawn(async move { reconcile_project(&app, &project).await });
        }
    }
    let mut first_error = None;
    while let Some(joined) = tasks.join_next().await {
        let outcome = match joined {
            Ok(result) => result,
            Err(_) => Err(storage_fault()),
        };
        if let Err(fault) = outcome
            && first_error.is_none()
        {
            first_error = Some(fault);
        }
    }
    if app
        .schedule
        .as_ref()
        .is_some_and(|config| !config.service.as_ref().is_some_and(|s| s.manual_only))
    {
        if let Err(fault) = execution::disk_maintenance(&app, false).await
            && let Some(config) = &app.schedule
        {
            crate::ops::log_detail(config, "disk_maintenance_failed", fault.1);
        }
        if let Err(fault) = execution::admit(&app).await
            && first_error.is_none()
        {
            first_error = Some(fault);
        }
        if let Err(fault) = execution::healthy(&app).await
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

async fn reconcile_project(app: &App, project: &Project) -> std::result::Result<(), Fault> {
    let gate = app.gate.clone();
    let owner = app.supervisors.clone();
    let repository = project.directory.clone();
    let app_schedule = app.schedule.is_some();
    let run = tokio::task::spawn_blocking(move || {
        let gate = gate.lock().map_err(storage_fault_detail)?;
        let mut owner = owner.lock().map_err(storage_fault_detail)?;
        let Some(owner) = owner.get_mut(&repository) else {
            return if app_schedule {
                Ok(None)
            } else {
                Err(storage_fault())
            };
        };
        owner.observe(&gate).map_err(storage_fault_detail)?;
        gate.claim_expired(observed_now(&gate)?)
            .map_err(storage_fault_detail)?;
        gate.generation_run(owner.generation())
            .map_err(storage_fault_detail)
    })
    .await
    .map_err(storage_fault_detail)??;
    if let Some((run, inbox)) = run {
        if app.schedule.is_some()
            && execution::reconcile(app, project, &run, inbox.as_deref()).await?
        {
            return Ok(());
        }
        let completed = if !run.stop_requested
            && let Some(inbox) = inbox
        {
            // The full message timeline can contain multi-megabyte tool
            // outputs. The idle-only fallback is bounded and sufficient here.
            execution::terminal_idle(app, project, &run, Some(inbox.as_str()), &[])
                .await?
                .is_some()
        } else {
            false
        };
        if run.stop_requested || completed {
            rotate(app, project, Some(&run.session), true, false).await?;
        }
    }
    Ok(())
}
fn router(app: Arc<App>) -> Router {
    Router::new().fallback(handle).with_state(app)
}

pub fn run(config: &Path) -> Result<()> {
    let (listen, app) = prepare(load(config)?)?;
    run_app(listen, app)
}

pub(crate) fn serve(path: &Path, fixture: Option<PathBuf>) -> Result<()> {
    let schedule =
        crate::config::Config::load(path).map_err(|_| "invalid_private_service_config")?;
    let service = schedule
        .service
        .as_ref()
        .ok_or("service_configuration_required")?;
    if fixture.is_none() && schedule.oauth.is_none() {
        return Err("oauth_configuration_required".into());
    }
    if let Some(directory) = &fixture {
        supervisor::private_directory(directory)?;
        supervisor::private_directory(&directory.join("telegram"))?;
    }
    let ledger = crate::discovery::Ledger::open(&schedule)?;
    ledger.bind_transport(if fixture.is_some() {
        "synthetic-service-v1"
    } else {
        "google-calendar-v3"
    })?;
    crate::outbox::initialize(&ledger.gate)?;
    drop(ledger);
    let mut projects = BTreeMap::new();
    for (alias, project) in &schedule.projects {
        let executor = project
            .executor
            .as_ref()
            .ok_or("project_executor_required")?;
        if let Some(existing) = projects
            .values()
            .find(|p: &&Project| p.directory == project.directory)
            && (existing.executor_url != executor.url
                || existing.executor_password != executor.password
                || existing.supervisor.as_ref().is_none_or(|s| {
                    s.runtime_directory != executor.supervisor.runtime_directory
                        || s.executable != executor.supervisor.executable
                        || s.mcp_servers != executor.supervisor.mcp_servers
                }))
        {
            return Err("aliases_of_one_repository_must_share_one_executor".into());
        }
        projects.insert(
            alias.clone(),
            Project {
                directory: project.directory.clone(),
                executor_url: executor.url.clone(),
                executor_password: executor.password.clone(),
                supervisor: Some(executor.supervisor.clone()),
            },
        );
    }
    let gateway = Config {
        execution_mode: schedule.execution_mode.clone(),
        listen: service.listen,
        token: service.token.clone(),
        state_directory: schedule.state_directory.clone(),
        projects,
    };
    let (listen, mut app) = prepare_service(gateway, Some(schedule))?;
    Arc::get_mut(&mut app)
        .ok_or("service_configuration_shared_early")?
        .fixture = fixture;
    run_app(listen, app)
}

fn run_app(listen: SocketAddr, app: Arc<App>) -> Result<()> {
    if let Some(config) = &app.schedule {
        crate::ops::log(config, "service_starting");
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminate = signal(SignalKind::terminate())?;
            let mut interrupt = signal(SignalKind::interrupt())?;
            let listener = tokio::net::TcpListener::bind(listen).await?;
            let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let scheduler=app.schedule.clone().filter(|config|!config.service.as_ref().is_some_and(|s|s.manual_only)).map(|config|{
                let fixture=app.fixture.clone();
                let stopping=stopping.clone();
                let gate=app.gate.clone();
                tokio::task::spawn_blocking(move||crate::scheduler::worker(config,fixture,stopping,gate))
            });
            let watchdog_stopping = stopping.clone();
            let watchdog_app = app.clone();
            let watchdog = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    if watchdog_stopping.load(std::sync::atomic::Ordering::Relaxed) { break; }
                    if let Err(fault)=reconcile(watchdog_app.clone()).await {
                        let detail = if fault.1 == "durable lifecycle storage unavailable" {
                            take_storage_detail()
                                .map(|cause| format!("{}: {cause}", fault.1))
                                .unwrap_or_else(|| fault.1.to_owned())
                        } else {
                            fault.1.to_owned()
                        };
                        eprintln!("M0 lifecycle reconciliation failed; uncertain leases remain blocked");
                        eprintln!("AutoCal lifecycle reason: {detail}");
                        if let Some(config)=&watchdog_app.schedule {crate::ops::log_detail(config,"lifecycle_reconciliation_failed_lease_retained",&detail);}
                        // Only a failure of the shared durability/clock substrate
                        // can invalidate every active run. A single project's or
                        // candidate's error must not quarantine healthy runs.
                        if matches!(fault.1,"durable lifecycle storage unavailable"|"wall clock unavailable") {
                            let _=execution::fault(&watchdog_app).await;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            });
            println!(
                "{}",
                json!({
                    "status": "listening", "address": listener.local_addr()?.to_string(),
                    "execution_mode": "trusted-account", "lease_recovery": "supervisor-evidence-only"
                })
            );
            std::io::stdout().flush()?;
            axum::serve(listener, router(app.clone()))
                .with_graceful_shutdown(async move {
                    tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
                    stopping.store(true, std::sync::atomic::Ordering::Relaxed);
                    eprintln!("M0 coordinator stopping; repository leases remain retained");
                })
                .await?;
            let _ = watchdog.await;
            if let Some(scheduler)=scheduler
                && !matches!(scheduler.await,Ok(Ok(()))) {
                    eprintln!("AutoCal scheduler exited with an error; no execution replay");
            }
            let _operation = app.lifecycle.lock().await;
            let mut seen=std::collections::BTreeSet::new();
            for project in app.projects.values().filter(|project| project.supervisor.is_some()) {
                if !seen.insert(project.directory.clone()) {continue;}
                if let Err(fault) = rotate(&app, project, None, false, false).await {
                    eprintln!(
                        "M0 shutdown unverified for {} ({}): generation and lease remain quarantined",
                        project.directory.display(),
                        fault.1
                    );
                }
                if let Some(config)=&app.schedule {crate::ops::log(config,"service_stopped_review_durable_receipts");}
            }
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deadline_interrupt_is_durable_one_shot_and_never_releases() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("project");
        fs::create_dir_all(directory.join(".git")).unwrap();
        let directory = directory.canonicalize().unwrap();
        let observed_directory = directory.clone();
        let stops = Arc::new(AtomicUsize::new(0));
        let observed_stops = stops.clone();
        let executor = Router::new()
            .route(
                "/api/info",
                axum::routing::get(|| async { Json(json!({ "version": "2.4.3" })) }),
            )
            .route(
                "/api/session/ses_deadline",
                axum::routing::get(move || {
                    let directory = observed_directory.clone();
                    async move {
                        Json(json!({ "data": {
                            "id": "ses_deadline", "location": { "directory": directory }
                        }}))
                    }
                }),
            )
            .route(
                "/api/session/ses_deadline/interrupt",
                axum::routing::post(move || {
                    observed_stops.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::NO_CONTENT }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, executor).await.unwrap() });
        let (_, app) = prepare(
            serde_json::from_value(json!({
                "execution_mode": "trusted-account", "listen": "127.0.0.1:0",
                "token": "synthetic-coordinator-token-32-characters",
                "state_directory": temporary.path().join("state"),
                "projects": { "demo": {
                    "directory": directory, "executor_url": origin,
                    "executor_password": "synthetic-password"
                }}
            }))
            .unwrap(),
        )
        .unwrap();
        app.gate
            .lock()
            .unwrap()
            .acquire_run(
                &directory,
                "demo",
                "ses_deadline",
                now_ms().unwrap() - 900_001,
            )
            .unwrap();
        expire(&app).await.unwrap();
        expire(&app).await.unwrap();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        let state = app.gate.lock().unwrap().inspect(&directory).unwrap();
        assert_eq!(state["blocked"], true);
        assert_eq!(
            state["run"]["reason"],
            "interrupt_acknowledged_stop_unverified"
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn quiesce_only_queries_target_location_sessions_across_pagination() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("project");
        fs::create_dir_all(directory.join(".git")).unwrap();
        let directory = directory.canonicalize().unwrap();
        let target_directory = temporary.path().join("workspaces/target");
        let other_directory = temporary.path().join("workspaces/old");
        fs::create_dir_all(&target_directory).unwrap();
        fs::create_dir_all(&other_directory).unwrap();
        let target_dir = target_directory.clone();
        let other_dir = other_directory.clone();
        let old_hits = Arc::new(AtomicUsize::new(0));
        let target_interrupts = Arc::new(AtomicUsize::new(0));
        let old_hits_inbox = old_hits.clone();
        let old_hits_permission = old_hits.clone();
        let old_hits_interrupt = old_hits.clone();
        let target_interrupts_handler = target_interrupts.clone();
        let executor = Router::new()
            .route(
                "/api/info",
                axum::routing::get(|| async { Json(json!({ "version": "2.4.3" })) }),
            )
            .route(
                "/api/session",
                axum::routing::get(move |request: Request| {
                    let target_dir = target_dir.clone();
                    let other_dir = other_dir.clone();
                    async move {
                        let cursor = request.uri().query().unwrap_or("");
                        if cursor.contains("cursor=page-2") {
                            Json(json!({
                                "data": [{
                                    "id": "ses_target",
                                    "location": { "directory": target_dir }
                                }],
                                "cursor": { "previous": "page-1", "next": null }
                            }))
                        } else {
                            Json(json!({
                                "data": [{
                                    "id": "ses_old",
                                    "location": { "directory": other_dir }
                                }],
                                "cursor": { "previous": null, "next": "page-2" }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/session/ses_old/inbox",
                axum::routing::get(move || {
                    let hits = old_hits_inbox.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "data": [] }))
                    }
                }),
            )
            .route(
                "/api/session/ses_old/permission",
                axum::routing::get(move || {
                    let hits = old_hits_permission.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "data": [] }))
                    }
                }),
            )
            .route(
                "/api/session/ses_old/interrupt",
                axum::routing::post(move || {
                    let hits = old_hits_interrupt.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/ses_target/inbox",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/session/ses_target/permission",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/session/ses_target/interrupt",
                axum::routing::post(move || {
                    let count = target_interrupts_handler.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/active",
                axum::routing::get(|| async { Json(json!({ "data": {} })) }),
            )
            .route(
                "/api/shell",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/mcp",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, executor).await.unwrap() });
        let gateway = serde_json::from_value(json!({
            "execution_mode": "trusted-account", "listen": "127.0.0.1:0",
            "token": "synthetic-coordinator-token-32-characters",
            "state_directory": temporary.path().join("state"),
            "projects": { "demo": {
                "directory": directory, "executor_url": origin,
                "executor_password": "synthetic-password"
            }}
        }))
        .unwrap();
        let schedule = serde_json::from_value(json!({
            "execution_mode": "trusted-account", "calendar_id": "fixture@example.com",
            "claimant": "fixture", "state_directory": temporary.path().join("state"),
            "allowed_writers": ["writer@example.com"],
            "projects": { "demo": {
                "directory": directory, "verification_version": "direct-v1", "verification": []
            }}
        }))
        .unwrap();
        let (_, app) = prepare_service(gateway, Some(schedule)).unwrap();
        {
            let gate = app.gate.lock().unwrap();
            gate.connection()
                .execute(
                    "INSERT INTO known_sessions VALUES(?1,?2,?3)",
                    ["ses_old", other_directory.to_str().unwrap(), "run-old"],
                )
                .unwrap();
            gate.connection()
                .execute(
                    "INSERT INTO known_sessions VALUES(?1,?2,?3)",
                    [
                        "ses_target",
                        target_directory.to_str().unwrap(),
                        "run-target",
                    ],
                )
                .unwrap();
        }
        let project = app.projects.get("demo").unwrap();
        quiesce(&app, project, Some("ses_target")).await.unwrap();
        assert_eq!(target_interrupts.load(Ordering::SeqCst), 1);
        assert_eq!(
            old_hits.load(Ordering::SeqCst),
            0,
            "historical sessions outside the stop location must not be touched"
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn quiesce_skips_a_session_whose_location_disappeared() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("project");
        fs::create_dir_all(directory.join(".git")).unwrap();
        let directory = directory.canonicalize().unwrap();
        let observed_directory = directory.clone();
        let executor = Router::new()
            .route(
                "/api/info",
                axum::routing::get(|| async { Json(json!({ "version": "2.4.3" })) }),
            )
            .route(
                "/api/session",
                axum::routing::get(move || {
                    let directory = observed_directory.clone();
                    async move {
                        Json(json!({ "data": [{
                            "id": "ses_stale",
                            "location": { "directory": directory }
                        }]}))
                    }
                }),
            )
            .route(
                "/api/session/ses_stale/inbox",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/session/ses_stale/interrupt",
                axum::routing::post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/api/session/ses_stale/permission",
                axum::routing::get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "_tag": "LocationNotFoundError" })),
                    )
                }),
            )
            .route(
                "/api/session/active",
                axum::routing::get(|| async { Json(json!({ "data": {} })) }),
            )
            .route(
                "/api/shell",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/mcp",
                axum::routing::get(|| async { Json(json!({ "data": [] })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, executor).await.unwrap() });
        let (_, app) = prepare(
            serde_json::from_value(json!({
                "execution_mode": "trusted-account", "listen": "127.0.0.1:0",
                "token": "synthetic-coordinator-token-32-characters",
                "state_directory": temporary.path().join("state"),
                "projects": { "demo": {
                    "directory": directory, "executor_url": origin,
                    "executor_password": "synthetic-password"
                }}
            }))
            .unwrap(),
        )
        .unwrap();
        crate::outbox::initialize(&app.gate.lock().unwrap()).unwrap();
        let project = app.projects.get("demo").unwrap();
        quiesce(&app, project, Some("ses_stale")).await.unwrap();
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn refuses_implicit_trust_remote_origins_and_shared_configuration() {
        let temporary = tempfile::tempdir().unwrap();
        let project = temporary.path().join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        let base = json!({
            "execution_mode": "trusted-account",
            "listen": "127.0.0.1:0",
            "token": "synthetic-coordinator-token-32-characters",
            "state_directory": temporary.path().join("state"),
            "projects": { "demo": {
                "directory": project,
                "executor_url": "http://127.0.0.1:49999",
                "executor_password": "synthetic-password"
            }}
        });
        for (pointer, value) in [
            ("/execution_mode", "auto"),
            ("/listen", "0.0.0.0:49998"),
            ("/token", "short"),
            ("/projects/demo/executor_url", "http://example.test"),
            ("/projects/demo/executor_url", "http://127.0.0.1:49999/path"),
            (
                "/projects/demo/executor_url",
                "http://user:password@127.0.0.1:49999",
            ),
        ] {
            let mut config = base.clone();
            *config.pointer_mut(pointer).unwrap() = json!(value);
            assert!(
                prepare(serde_json::from_value(config).unwrap()).is_err(),
                "{pointer}"
            );
        }
        let path = temporary.path().join("config.json");
        fs::write(&path, base.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path).is_err());
        assert!(prepare(serde_json::from_value(base).unwrap()).is_ok());
    }

    #[test]
    fn rejects_duplicate_credentials_and_unlisted_execution_routes() {
        let mut headers = HeaderMap::new();
        headers.append("authorization", "Bearer synthetic".parse().unwrap());
        headers.append("authorization", "Bearer synthetic".parse().unwrap());
        assert!(!authenticated(&headers, "synthetic"));
        for path in [
            "/api/shell",
            "/autocal/release",
            "/autocal/recover",
            "/api/session/id/release",
            "/api/session/id/command",
            "/api/session/id/permission",
            "/api/session/a%2fb/prompt",
        ] {
            assert!(operation(&Method::POST, path).is_err(), "{path}");
        }
        assert!(operation(&Method::DELETE, "/api/session/id").is_err());
    }

    #[test]
    fn caller_profile_or_stop_assertions_cannot_enable_recovery() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("non-vcs-workspace");
        fs::create_dir(&directory).unwrap();
        let base = json!({
            "execution_mode": "trusted-account",
            "listen": "127.0.0.1:0",
            "token": "synthetic-coordinator-token-32-characters",
            "state_directory": temporary.path().join("state"),
            "projects": { "demo": {
                "directory": directory,
                "executor_url": "http://127.0.0.1:49999",
                "executor_password": "synthetic-password"
            }}
        });
        for (field, value) in [
            ("execution_profile", json!("sealed-marker-no-spawn")),
            ("stopped", json!(true)),
            (
                "stop_proof",
                json!({ "pid": 12345, "generation": "claimed" }),
            ),
        ] {
            let mut config = base.clone();
            config["projects"]["demo"][field] = value;
            assert!(serde_json::from_value::<Config>(config).is_err());
        }
        // The non-VCS feasibility fixture is not silently admitted as a repository.
        assert!(prepare(serde_json::from_value(base).unwrap()).is_err());
    }
}
