use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{Bytes, BytesMut};
use http::header::CONNECTION;
use http::{HeaderValue, Method, StatusCode, Version};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use url::Url;

use crate::api::{self, profiler};
use crate::app::App;
use crate::js;
use crate::json_error;
use crate::limits::Verdict;
use crate::log;
use crate::plugins::Exchange;
use crate::web::{self, Body, Request, Response};
use crate::websocket;

const DEFAULT_MAX_BODY: f64 = 10.0 * 1024.0 * 1024.0;
const DEFAULT_BODY_TIMEOUT_MS: f64 = 30_000.0;
const KEEP_ALIVE: Duration = Duration::from_secs(65);

enum BodyFailure {
    TooLarge(String),
    TimedOut(f64),
    Broken(String),
}

pub async fn serve(app: Arc<App>, listener: TcpListener) {
    loop {
        let Ok((stream, remote)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let _ = stream.set_nodelay(true);
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let service = service_fn(move |incoming| answer(Arc::clone(&app), remote, incoming));
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(KEEP_ALIVE)
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            if let Err(error) = connection.await
                && !error.is_incomplete_message()
                && !error.is_timeout()
            {
                log!("debug", "Server", "HTTP client error: {error}");
            }
        });
    }
}

async fn answer(
    app: Arc<App>,
    remote: SocketAddr,
    incoming: hyper::Request<Incoming>,
) -> Result<hyper::Response<Body>, Infallible> {
    let connection = incoming.headers().get(CONNECTION).and_then(|value| value.to_str().ok());
    let closes = connection.is_some_and(|value| value.eq_ignore_ascii_case("close"));
    let lasts = incoming.version() == Version::HTTP_11 && !closes;
    let safe = matches!(*incoming.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let handled = handle(app, remote, incoming);
    let handled = if safe { Ok(handled.await) } else { tokio::spawn(handled).await };
    let mut answer = handled.unwrap_or_else(|error| {
        log!("error", "Server", "Failed to handle HTTP request: {error}");
        Ok(web::bare(Response::text(500, "Internal Server Error")))
    })?;
    if lasts && answer.status() != StatusCode::SWITCHING_PROTOCOLS {
        answer.headers_mut().insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        answer.headers_mut().insert("keep-alive", HeaderValue::from_static("timeout=65"));
    }
    Ok(answer)
}

async fn handle(
    app: Arc<App>,
    remote: SocketAddr,
    incoming: hyper::Request<Incoming>,
) -> Result<hyper::Response<Body>, Infallible> {
    if websocket::is_upgrade(incoming.headers()) {
        let profiles = incoming.uri().path() == "/v4/profiler/socket";
        let answer = if profiles { websocket::watch_profiler } else { websocket::upgrade };
        return Ok(answer(app, remote, incoming));
    }

    let target = incoming.uri().path_and_query().map_or("/", |path| path.as_str()).to_owned();
    let exchange = Exchange::open(&app, incoming.method().as_str(), &target, incoming.headers(), remote);
    if let Some(exchange) = &exchange
        && let Some(response) = exchange.arrive().await
    {
        return Ok(web::bare(response));
    }
    let started = Instant::now();
    let requested = incoming
        .headers()
        .get("access-control-request-headers")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if app.cors && incoming.method() == Method::OPTIONS {
        return Ok(web::finish(&app, requested.as_deref(), Response::empty(204)));
    }

    let (parts, body) = incoming.into_parts();
    let host = parts.headers.get("host").and_then(|value| value.to_str().ok()).unwrap_or("localhost");
    let base = Url::parse(&format!("http://{host}"));
    let url = match base.and_then(|base| base.join(&target)) {
        Ok(url) => url,
        Err(_) => {
            log!("error", "Server", "Failed to handle HTTP request: Invalid URL");
            return Ok(web::finish(&app, requested.as_deref(), Response::text(500, "Internal Server Error")));
        }
    };
    let mut request = Request {
        method: parts.method,
        target,
        url,
        headers: parts.headers,
        remote,
        raw: Bytes::new(),
        body: Value::Null,
        exchange,
    };
    if let Some(exchange) = &request.exchange
        && let Some(response) = exchange.filter().await
    {
        return Ok(web::finish(&app, requested.as_deref(), response));
    }

    app.stats.api_request(request.path());
    let mut response = respond(&app, &mut request, body).await;
    if let Some(exchange) = &request.exchange {
        exchange.finish(&mut response);
    }
    let elapsed = started.elapsed().as_millis() as f64;
    app.stats.request_duration(request.path(), request.method.as_str(), response.status, elapsed);
    if profiler::is_traced(&app) {
        app.traces.request(json!({
            "id": format!("{}-{}", js::now_ms(), request.remote.port()),
            "ts": js::now_ms(),
            "method": request.method.as_str(),
            "path": request.path(),
            "status": response.status,
            "durationMs": elapsed,
            "remoteAddress": request.remote.ip().to_string(),
            "remotePort": request.remote.port(),
            "userAgent": request.header("user-agent"),
            "reason": (response.status == 404).then_some("not_found")
        }));
    }
    Ok(web::finish(&app, requested.as_deref(), response))
}

fn is_password(provided: &str, password: &str) -> bool {
    let bare = provided.strip_prefix("Bearer ");
    websocket::matches_secret(Some(provided), password) || websocket::matches_secret(bare, password)
}

fn metrics_authorized(app: &App, provided: Option<&str>) -> bool {
    let config = app.setting("api.metrics.authorization");
    let kind = match js::at(config, "type").as_str() {
        Some("Basic") => "Basic",
        _ => "Bearer",
    };
    let text = |name: &str, fallback: &str| {
        js::at(config, name).as_str().filter(|value| !value.is_empty()).unwrap_or(fallback).to_owned()
    };
    let password = text("password", &app.password);
    let Some(provided) = provided else { return false };
    if is_password(provided, &password) && (kind == "Bearer" || !provided.starts_with("Bearer ")) {
        return true;
    }
    let decoded = provided
        .strip_prefix("Basic ")
        .filter(|_| kind == "Basic")
        .and_then(|encoded| STANDARD.decode(encoded).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    decoded.as_deref().and_then(|pair| pair.split_once(':')) == Some((&text("username", "admin"), &password))
}

async fn respond(app: &Arc<App>, request: &mut Request, body: Incoming) -> Response {
    let trace = request.trace();
    let client = request.client_address();
    let is_metrics = request.path() == "/v4/metrics";
    let is_profiler = matches!(request.path(), "/v4/profiler" | "/v4/profiler/ui" | "/v4/profiler/file");
    let provided = request.header("authorization").map(str::to_owned);
    let shown = provided.as_deref().filter(|value| !value.is_empty()).unwrap_or("None");

    if is_metrics {
        if !app.enabled("api.metrics.enabled") {
            log!("warn", "Metrics", "Metrics endpoint disabled - {client} attempted to access {}", request.path());
            return Response::text(404, "Not Found");
        }
        if !metrics_authorized(app, provided.as_deref()) {
            log!(
                "warn",
                "Metrics",
                "Unauthorized metrics access attempt from {client} - Invalid password provided: {shown}"
            );
            return Response::text(401, "Unauthorized");
        }
    }

    match app.dos_protection.check(request) {
        Verdict::Allow => {}
        Verdict::Delay(milliseconds) => tokio::time::sleep(Duration::from_millis(milliseconds)).await,
        Verdict::Block { status, message } => {
            log!("warn", "DosProtection", "DoS protection triggered for {client} on {}", request.path());
            app.stats.dos_block(&request.remote.ip().to_string(), message);
            return web::error(request, status, message, message, trace).await;
        }
    }

    let quota = app.rate_limits.check(request);
    let mut limited = match quota {
        Some(quota) if !quota.allowed => {
            log!("warn", "RateLimit", "Rate limit exceeded for {client} on {}", request.path());
            app.stats.rate_limit_hit(request.path(), &request.remote.ip().to_string());
            let message = "You are sending too many requests. Please try again later.";
            let mut response = web::error(request, 429, "Too Many Requests", message, trace).await;
            let wait = (quota.reset - js::now_ms()) as f64 / 1000.0;
            response.set("retry-after", &js::number_to_string(wait.ceil()));
            response
        }
        _ => {
            let authorized =
                is_metrics || is_profiler || provided.as_deref().is_some_and(|value| is_password(value, &app.password));
            if authorized {
                routed(app, request, body, &client, trace).await
            } else {
                log!(
                    "warn",
                    "Server",
                    "Unauthorized connection attempt from {client} - Invalid password provided: {shown}"
                );
                Response::text(401, "Unauthorized")
            }
        }
    };
    if let Some(quota) = quota {
        limited.set("x-ratelimit-limit", &js::number_to_string(quota.limit));
        limited.set("x-ratelimit-remaining", &js::number_to_string(quota.remaining));
        limited.set("x-ratelimit-reset", &js::number_to_string((quota.reset as f64 / 1000.0).ceil()));
    }
    limited
}

async fn read_body(app: &App, request: &Request, mut body: Incoming) -> Result<Bytes, BodyFailure> {
    let configured = |name: &str, fallback: f64| app.setting(name).as_f64().unwrap_or(fallback);
    let limit = Some(configured("server.maxBodySize", DEFAULT_MAX_BODY))
        .filter(|size| *size != 0.0)
        .unwrap_or(DEFAULT_MAX_BODY);
    let shown = js::number_to_string(limit);
    if let Some(length) = request.header("content-length").and_then(js::parse_int)
        && length as f64 > limit
    {
        return Err(BodyFailure::TooLarge(format!("Content-Length {length} exceeds limit of {shown}")));
    }
    let read = async {
        let mut collected = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|error| BodyFailure::Broken(error.to_string()))?;
            if let Ok(data) = frame.into_data() {
                collected.extend_from_slice(&data);
                if collected.len() as f64 > limit {
                    return Err(BodyFailure::TooLarge(format!("Body size exceeded limit of {shown}")));
                }
            }
        }
        Ok(collected.freeze())
    };
    let timeout = configured("server.bodyTimeout", DEFAULT_BODY_TIMEOUT_MS);
    if timeout <= 0.0 {
        return read.await;
    }
    tokio::time::timeout(Duration::from_millis(timeout as u64), read)
        .await
        .unwrap_or(Err(BodyFailure::TimedOut(timeout)))
}

async fn routed(app: &Arc<App>, request: &mut Request, body: Incoming, client: &str, trace: bool) -> Response {
    if request.method != Method::GET {
        match read_body(app, request, body).await {
            Ok(raw) => request.raw = raw,
            Err(BodyFailure::TooLarge(reason)) => {
                log!("warn", "Server", "Request rejected: {reason}");
                return web::error(request, 413, "Payload Too Large", "Request body is too large.", trace).await;
            }
            Err(BodyFailure::TimedOut(milliseconds)) => {
                let shown = js::number_to_string(milliseconds);
                log!("warn", "Server", "Request body read timed out after {shown}ms: {}", request.path());
                return web::error(request, 408, "Request Timeout", "Request body read timed out.", trace).await;
            }
            Err(BodyFailure::Broken(reason)) => {
                log!("error", "Server", "Error reading request body: {reason}. Path: {}", request.path());
                return web::error(request, 500, "Internal Server Error", "Failed to read request body", trace).await;
            }
        }
        let text = String::from_utf8_lossy(&request.raw).into_owned();
        let content_type = request.header("content-type").unwrap_or_default().to_owned();
        if content_type.contains("application/json") && !text.is_empty() {
            match serde_json::from_str(&text) {
                Ok(value) => request.body = value,
                Err(error) => {
                    let reason = json_error::describe(&text).unwrap_or_else(|| error.to_string());
                    let headers = request.headers_json();
                    log!(
                        "error",
                        "Server",
                        "Failed to parse JSON body: {reason}. Path: {}, Content-Type: {content_type}, Raw Body: '{text}', Headers: {headers}",
                        request.path()
                    );
                    if profiler::is_traced(app) {
                        app.traces.event(json!({
                            "ts": js::now_ms(),
                            "type": "json_parse_error",
                            "path": request.path(),
                            "method": request.method.as_str(),
                            "message": reason
                        }));
                    }
                    return web::error(request, 400, "Invalid JSON", &reason, trace).await;
                }
            }
        } else {
            request.body = Value::String(text);
        }
    }

    if request.path() != "/v4/metrics" {
        let agent = request.header("user-agent").unwrap_or("undefined");
        let body =
            if js::truthy(&request.body) { format!("\nBody: {}", js::stringify(&request.body)) } else { String::new() };
        log!(
            "info",
            "Request",
            "{} | {client} [{agent}] - {} {}{body}",
            request.method,
            request.path(),
            request.headers_json()
        );
    }
    api::dispatch(app, request).await
}
