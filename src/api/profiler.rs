use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use http::HeaderMap;
use serde_json::{Value, json};
use tokio::sync::mpsc::channel;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;
use url::Url;

use crate::app::App;
use crate::js;
use crate::profiling;
use crate::web::{self, Request, Response};
use crate::websocket::Socket;

const PAGE: &str = include_str!("../../assets/profiler.html");
const PAGE_CODE: &str = "\"PROFILER_CODE\"";
const USUAL_CODE: &str = "CAPYBARA";
const REMEMBERED: usize = 600;
const SHOWN: usize = 200;
const HISTORY: usize = 240;
const NO_WORKERS: &str = "Cluster workers are not enabled.";
const NO_SOURCE_WORKERS: &str = "Specialized source workers are not enabled or do not support profiling.";

#[derive(Default)]
struct Store {
    requests: VecDeque<Value>,
    events: VecDeque<Value>,
    history: VecDeque<Value>,
    updated_at: i64,
    last_allocations: Value,
}

#[derive(Default)]
pub struct Traces(Mutex<Store>);

fn remember(list: &mut VecDeque<Value>, entry: Value, most: usize) {
    list.push_back(entry);
    if list.len() > most {
        list.pop_front();
    }
}

impl Traces {
    fn with<R>(&self, act: impl FnOnce(&mut Store) -> R) -> R {
        act(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn request(&self, entry: Value) {
        self.with(|store| remember(&mut store.requests, entry, REMEMBERED));
    }

    pub fn event(&self, entry: Value) {
        self.with(|store| remember(&mut store.events, entry, REMEMBERED));
    }

    fn json(&self) -> Value {
        let last = |list: &VecDeque<Value>| list.iter().skip(list.len().saturating_sub(SHOWN)).cloned().collect();
        self.with(|store| {
            let (requests, events): (Vec<Value>, Vec<Value>) = (last(&store.requests), last(&store.events));
            json!({"requests": requests, "events": events})
        })
    }
}

fn code(app: &App) -> &str {
    app.setting("cluster.endpoint.code").as_str().filter(|code| !code.is_empty()).unwrap_or(USUAL_CODE)
}

fn is_on(app: &App, name: &str) -> bool {
    js::at(app.setting("cluster.endpoint"), name) == &Value::Bool(true)
}

pub fn is_traced(app: &App) -> bool {
    is_on(app, "patchEnabled")
}

struct Refusals {
    disabled: &'static str,
    external: &'static str,
    code: &'static str,
}

fn refusal(app: &App, internal: bool, supplied: Option<&str>, texts: &Refusals) -> Option<&'static str> {
    if !is_on(app, "patchEnabled") {
        return Some(texts.disabled);
    }
    if !is_on(app, "allowExternalPatch") && !internal {
        return Some(texts.external);
    }
    (supplied != Some(code(app))).then_some(texts.code)
}

fn header_code(headers: &HeaderMap) -> Option<String> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).filter(|code| !code.is_empty());
    header("x-rustlink-code").or_else(|| header("x-worker-code")).map(str::to_owned)
}

pub fn socket_refusal(app: &App, url: &Url, headers: &HeaderMap, internal: bool) -> Option<&'static str> {
    let query = url.query_pairs().find(|(name, _)| name == "code").map(|(_, code)| code.into_owned());
    let supplied = query.filter(|code| !code.is_empty()).or_else(|| header_code(headers));
    refusal(
        app,
        internal,
        supplied.as_deref(),
        &Refusals {
            disabled: "Profiler socket endpoint is disabled.",
            external: "External profiler socket access is blocked.",
            code: "Invalid or missing profiler authentication code.",
        },
    )
}

fn proc_status(name: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    let kilobytes = line.and_then(|line| line.split_whitespace().next()).and_then(|value| value.parse::<u64>().ok());
    kilobytes.unwrap_or_default() * 1024
}

pub fn memory() -> Value {
    json!({
        "rss": proc_status("VmRSS"),
        "heapTotal": proc_status("VmData"),
        "heapUsed": profiling::heap().map_or_else(|| proc_status("RssAnon"), |heap| heap.used as u64),
        "external": 0,
        "arrayBuffers": 0
    })
}

fn runtime(app: &App) -> Value {
    let usage = app.stats.usage();
    let tasks = tokio::runtime::Handle::current().metrics().num_alive_tasks();
    let connection = app.connection.report();
    let (active, resumable) = app.sessions.counts();
    json!({
        "activeResources": {"Task": tasks},
        "activeHandles": {},
        "heapSpaces": profiling::heap_spaces(),
        "hostMemory": {"free": usage.free, "total": usage.total},
        "trace": app.traces.json(),
        "statsSnapshot": app.stats.snapshot(),
        "workerMetrics": null,
        "connection": {"status": js::at(&connection, "status"), "metrics": js::at(&connection, "metrics")},
        "sourceContext": null,
        "mapSizes": {
            "sessionsActive": active,
            "sessionsResumable": resumable,
            "workerPendingRequests": null,
            "workerStreamRequests": null,
            "workerGuildMap": null,
            "sourceRequests": null
        }
    })
}

async fn run(app: &App, action: &str, payload: &Value) -> Value {
    if action != "status" {
        return app.profiling.run(action, payload).await;
    }
    let mut status = json!({"success": true, "pid": std::process::id()});
    let running = app.profiling.status().await;
    let about = json!({
        "profileDir": profiling::folder(),
        "memory": memory(),
        "heapSpaces": profiling::heap_spaces(),
        "uptimeSec": app.started.elapsed().as_secs(),
        "runtime": runtime(app)
    });
    for (name, value) in [running, about].iter().filter_map(Value::as_object).flatten() {
        status[name] = value.clone();
    }
    status
}

fn scope_of(scope: Option<&str>) -> &'static str {
    match scope {
        Some("master") => "master",
        Some("workers") => "workers",
        Some("sourceWorkers") => "sourceWorkers",
        _ => "all",
    }
}

async fn snapshot(app: &App, action: &str, scope: &str, payload: &Value) -> Value {
    let mut output = json!({"action": action, "scope": scope, "timestamp": js::now_ms()});
    let includes = |part: &str| scope == "all" || scope == part;
    if includes("master") {
        output["master"] = run(app, action, payload).await;
    }
    if includes("workers") {
        output["workers"] = json!([]);
        output["workersError"] = NO_WORKERS.into();
    }
    if includes("sourceWorkers") {
        output["sourceWorkers"] = json!([]);
        output["sourceWorkersError"] = NO_SOURCE_WORKERS.into();
    }
    output
}

async fn sequence(app: &App, scope: &str, payload: &Value) -> Value {
    let before = snapshot(app, "status", scope, payload).await;
    let started = before["timestamp"].clone();
    let steps = json!({
        "before": before,
        "gc": snapshot(app, "forceGc", scope, payload).await,
        "afterGc": snapshot(app, "status", scope, payload).await,
        "heapSnapshot": snapshot(app, "heapSnapshot", scope, payload).await
    });
    json!({"action": "all", "scope": scope, "startedAt": started, "finishedAt": js::now_ms(), "steps": steps})
}

async fn allocations(app: &App, scope: &str, payload: &Value) -> Value {
    let duration = js::at(payload, "durationMs")
        .as_f64()
        .filter(|duration| *duration > 0.0)
        .map_or(10_000.0, |d| d.floor().clamp(1000.0, 120_000.0));
    let started = snapshot(app, "heapSamplingStart", scope, payload).await;
    tokio::time::sleep(Duration::from_millis(duration as u64)).await;
    let stopped = snapshot(app, "heapSamplingStop", scope, payload).await;
    json!({
        "action": "allocTop",
        "scope": scope,
        "startedAt": started["timestamp"],
        "finishedAt": js::now_ms(),
        "durationMs": duration as u64,
        "steps": {"started": started, "stopped": stopped}
    })
}

#[derive(Default)]
struct Watch {
    previous: Option<(i64, f64, f64)>,
}

impl Watch {
    fn warnings(&mut self, snapshot: &Value) -> Vec<Value> {
        let memory = js::at(snapshot, "master.memory");
        if !memory.is_object() {
            return Vec::new();
        }
        let number = |name: &str| js::at(memory, name).as_f64().unwrap_or_default();
        let (now, heap, total, resident) = (js::now_ms(), number("heapUsed"), number("heapTotal"), number("rss"));
        let pid = js::at(snapshot, "master.pid");
        let shown = js::to_text(pid);
        let mut warnings = Vec::new();
        let mut warn = |kind: &str, detail: String| {
            let message = format!("master pid {shown} {detail}");
            warnings.push(json!({"level": "warn", "type": kind, "pid": pid, "kind": "master", "message": message}));
        };
        if total > 0.0 && heap / total >= 0.92 {
            warn("heap_pressure", format!("heapUsed/heaptotal {:.1}%", heap / total * 100.0));
        }
        if let Some((time, old_heap, old_resident)) = self.previous {
            let seconds = ((now - time) as f64 / 1000.0).max(1.0);
            let megabytes = |delta: f64| js::round(delta / 1024.0 / 1024.0 * 100.0) / 100.0;
            let (heap, resident) = (megabytes(heap - old_heap), megabytes(resident - old_resident));
            if heap > 15.0 && seconds < 15.0 {
                warn("heap_growth_spike", format!("heap +{heap}MB em {seconds:.1}s"));
            }
            if resident > 25.0 && seconds < 15.0 {
                warn("rss_growth_spike", format!("rss +{resident}MB em {seconds:.1}s"));
            }
        }
        self.previous = Some((now, heap, resident));
        warnings
    }
}

fn clamped(url: &Url, name: &str, usual: f64, range: std::ops::RangeInclusive<f64>) -> f64 {
    let value = url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| js::parse_number(&value));
    let value = value.filter(|value| value.is_finite() && *value != 0.0).unwrap_or(usual);
    value.clamp(*range.start(), *range.end())
}

struct Pace {
    every: Duration,
    sample_every: f64,
    sample_for: f64,
}

impl Pace {
    fn read(url: &Url) -> Self {
        let sample_every = clamped(url, "allocEveryMs", 0.0, 0.0..=120_000.0);
        Self {
            every: Duration::from_millis(clamped(url, "intervalMs", 2000.0, 700.0..=15_000.0) as u64),
            sample_every: if sample_every > 0.0 { sample_every.floor().max(5000.0) } else { 0.0 },
            sample_for: clamped(url, "allocDurationMs", 3000.0, 1000.0..=15_000.0),
        }
    }
}

struct Sampler(AbortHandle);

impl Drop for Sampler {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Sampler {
    fn start(
        app: &Arc<App>,
        pace: &Pace,
        scope: &'static str,
        name: &str,
        latest: watch::Sender<Value>,
    ) -> Option<Self> {
        if pace.sample_every <= 0.0 {
            return None;
        }
        let app = Arc::clone(app);
        let every = Duration::from_millis(pace.sample_every as u64);
        let payload = json!({"durationMs": pace.sample_for, "name": name});
        let task = tokio::spawn(async move {
            let mut timer = tokio::time::interval(every);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                timer.tick().await;
                latest.send_replace(allocations(&app, scope, &payload).await);
            }
        });
        Some(Self(task.abort_handle()))
    }
}

async fn stream(app: &Arc<App>, request: &Request, scope: &'static str) -> Response {
    let pace = Pace::read(&request.url);
    let (sender, receiver) = channel::<Result<Bytes, String>>(4);
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let (found, latest) = watch::channel(Value::Null);
        let _sampler = Sampler::start(&app, &pace, scope, "stream-alloc", found);
        let mut watch = Watch::default();
        let mut timer = tokio::time::interval(pace.every);
        loop {
            timer.tick().await;
            let snapshot = snapshot(&app, "status", scope, &Value::Null).await;
            let warnings = watch.warnings(&snapshot);
            let sampled = latest.borrow().clone();
            let event =
                json!({"timestamp": js::now_ms(), "snapshot": snapshot, "warnings": warnings, "allocTop": sampled});
            let text = format!("event: snapshot\ndata: {}\n\n", js::stringify(&event));
            if sender.send(Ok(text.into())).await.is_err() {
                break;
            }
        }
    });
    let mut response = Response::typed(200, "text/event-stream; charset=utf-8", Bytes::new());
    response.set("cache-control", "no-cache, no-transform");
    response.set("x-accel-buffering", "no");
    response.body = web::flowing(Bytes::from_static(b": connected\n\n"), receiver, ());
    response
}

pub async fn watch(app: &Arc<App>, url: &Url, socket: &Socket) {
    let pace = Pace::read(url);
    let scope = url.query_pairs().find(|(name, _)| name == "scope").map(|(_, scope)| scope.into_owned());
    let scope = scope_of(scope.as_deref());
    let say = |message: &Value| socket.send(js::stringify(message));
    say(&json!({
        "op": "profilerReady",
        "timestamp": js::now_ms(),
        "intervalMs": pace.every.as_millis() as u64,
        "allocEveryMs": pace.sample_every as u64,
        "allocDurationMs": pace.sample_for as u64
    }));
    let (history, updated, last) =
        app.traces.with(|store| (store.history.clone(), store.updated_at, store.last_allocations.clone()));
    say(&json!({
        "op": "profilerBootstrap",
        "timestamp": js::now_ms(),
        "history": history,
        "lastAllocTop": last,
        "updatedAt": updated
    }));
    let (found, mut latest) = watch::channel(Value::Null);
    let _sampler = Sampler::start(app, &pace, scope, "ws-alloc", found);
    let mut watch = Watch::default();
    let mut timer = tokio::time::interval(pace.every);
    loop {
        timer.tick().await;
        let snapshot = snapshot(app, "status", scope, &Value::Null).await;
        let is_new = latest.has_changed().unwrap_or_default();
        let sampled = latest.borrow_and_update().clone();
        let warnings = watch.warnings(&snapshot);
        let now = js::now_ms();
        let entry = json!({"timestamp": now, "snapshot": snapshot, "warnings": warnings, "allocTop": sampled});
        let mut message = serde_json::Map::from_iter([(String::from("op"), "profilerSnapshot".into())]);
        message.extend(entry.as_object().cloned().unwrap_or_default());
        say(&message.into());
        app.traces.with(|store| {
            remember(&mut store.history, entry, HISTORY);
            store.updated_at = now;
            if is_new {
                store.last_allocations = sampled;
            }
        });
    }
}

async fn forbid(request: &Request, reason: &str) -> Response {
    web::error(request, 403, "Forbidden", reason, false).await
}

pub async fn handle(app: &Arc<App>, request: &Request) -> Response {
    let body = |name: &str| js::at(&request.body, name).as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let query = |name: &str| request.query(name).filter(|text| !text.is_empty());
    let supplied = body("code").or_else(|| query("code")).or_else(|| header_code(&request.headers));
    let texts = Refusals {
        disabled: "Profiler endpoint is disabled.",
        external: "External access to profiler endpoint is blocked.",
        code: "Invalid profiler code.",
    };
    if let Some(reason) = refusal(app, request.is_internal(), supplied.as_deref(), &texts) {
        return forbid(request, reason).await;
    }
    let scope = scope_of(body("scope").or_else(|| query("scope")).as_deref());
    let action = if request.method == http::Method::GET {
        if request.query("stream").as_deref() == Some("true") {
            return stream(app, request, scope).await;
        }
        query("action").unwrap_or_else(|| String::from("status"))
    } else {
        match body("action") {
            Some(action) => action,
            None => return web::error(request, 400, "Bad Request", "Profiler action is required.", false).await,
        }
    };
    let report = match action.as_str() {
        "all" => sequence(app, scope, &request.body).await,
        "allocTop" => allocations(app, scope, &request.body).await,
        action => snapshot(app, action, scope, &request.body).await,
    };
    web::json(request, 200, &report).await
}

pub async fn page(app: &App, request: &Request) -> Response {
    let supplied = request.query("code");
    let texts = Refusals {
        disabled: "Profiler endpoint is disabled.",
        external: "External access to profiler UI is blocked.",
        code: "Invalid or missing profiler code.",
    };
    if let Some(reason) = refusal(app, request.is_internal(), supplied.as_deref(), &texts) {
        return forbid(request, reason).await;
    }
    let page = PAGE.replacen(PAGE_CODE, &js::stringify(code(app)), 1);
    let mut response = Response::typed(200, "text/html; charset=utf-8", page);
    response.set("cache-control", "no-store");
    response
}

fn inside(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for part in root.join(path).components() {
        match part {
            Component::ParentDir => drop(clean.pop()),
            Component::CurDir => {}
            part => clean.push(part),
        }
    }
    clean.starts_with(root).then_some(clean)
}

fn resolve(root: &Path, raw: &str) -> Option<PathBuf> {
    let path = match raw.starts_with("file://") {
        true => Url::parse(raw).ok()?.to_file_path().ok()?,
        false => PathBuf::from(raw),
    };
    let path = inside(root, &path)?;
    match path.canonicalize() {
        Ok(real) => real.starts_with(root.canonicalize().ok()?).then_some(real),
        Err(reason) => {
            matches!(reason.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory).then_some(path)
        }
    }
}

fn snippet(path: &Path, content: &str, line: usize, around: usize) -> Value {
    let lines: Vec<&str> = content.split('\n').collect();
    let (start, end) = (line.saturating_sub(around).max(1), (line + around).min(lines.len()));
    let shown: Vec<Value> =
        (start..=end).map(|number| json!({"number": number, "text": lines.get(number - 1)})).collect();
    json!({
        "path": path.to_string_lossy(),
        "line": line,
        "start": start,
        "end": end,
        "totalLines": lines.len(),
        "snippet": shown
    })
}

pub async fn file(app: &App, request: &Request) -> Response {
    let body_code = js::at(&request.body, "code").as_str().filter(|code| !code.is_empty()).map(str::to_owned);
    let supplied = request.query("code").filter(|code| !code.is_empty()).or(body_code);
    let texts = Refusals {
        disabled: "Profiler endpoint is disabled.",
        external: "External access to profiler file endpoint is blocked.",
        code: "Invalid or missing profiler code.",
    };
    if let Some(reason) = refusal(app, request.is_internal(), supplied.as_deref(), &texts) {
        return forbid(request, reason).await;
    }
    let Some(raw) = request.query("path").filter(|path| !path.is_empty()) else {
        return web::error(request, 400, "Bad Request", "Missing path query parameter.", false).await;
    };
    let found = std::env::current_dir().ok().and_then(|root| resolve(&root, &raw));
    let Some(path) = found else { return forbid(request, "Path is outside the project root.").await };
    let line = |name: &str, usual: usize| {
        let value = request.query(name).map(|text| js::parse_number(&text)).filter(|line| *line >= 1.0);
        value.map_or(usual, |line| line as usize)
    };
    match tokio::fs::read(&path).await {
        Ok(content) => {
            let content = String::from_utf8_lossy(&content);
            let around = line("context", 8).clamp(3, 60);
            web::json(request, 200, &snippet(&path, &content, line("line", 1), around)).await
        }
        Err(reason) => {
            let reason = match reason.kind() {
                std::io::ErrorKind::NotFound => {
                    format!("ENOENT: no such file or directory, open '{}'", path.display())
                }
                _ => reason.to_string(),
            };
            web::error(request, 404, "Not Found", &format!("Could not read file: {reason}"), false).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_outside_the_project_stay_closed() {
        let root = Path::new("/srv/app");
        assert_eq!(inside(root, Path::new("src/../src/a.ts")), Some(PathBuf::from("/srv/app/src/a.ts")));
        assert_eq!(inside(root, Path::new("../secret")), None);
        assert_eq!(inside(root, Path::new("/etc/passwd")), None);
        assert_eq!(inside(root, Path::new("/srv/application/a")), None);
    }

    #[test]
    fn a_snippet_surrounds_the_line() {
        let shown = snippet(Path::new("a"), "1\n2\n3\n4\n5\n6", 5, 3);
        assert_eq!((&shown["start"], &shown["end"], &shown["totalLines"]), (&json!(2), &json!(6), &json!(6)));
        assert_eq!(shown["snippet"][3], json!({"number": 5, "text": "5"}));
    }

    #[test]
    fn the_page_has_one_place_for_the_code() {
        assert_eq!(PAGE.matches(PAGE_CODE).count(), 1);
    }

    #[test]
    fn fast_growth_is_reported() {
        let mut watch = Watch::default();
        let at = |heap: u64| json!({"master": {"pid": 7, "memory": {"heapUsed": heap << 20, "heapTotal": 4000_u64 << 20, "rss": heap << 20}}});
        assert!(watch.warnings(&at(50)).is_empty());
        let kinds: Vec<Value> = watch.warnings(&at(80)).into_iter().map(|warning| warning["type"].clone()).collect();
        assert_eq!(kinds, ["heap_growth_spike", "rss_growth_spike"]);
    }
}
