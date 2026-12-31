mod codec;
mod groups;
mod info;
mod load;
mod loadstream;
mod players;
pub mod profiler;
mod sessions;
mod workers;
mod youtube;

use std::sync::Arc;

use serde_json::Value;

use crate::app::{App, VERSION};
use crate::log;
use crate::stats;
use crate::web::{self, Request, Response};

const GET: &[&str] = &["GET"];
const POST: &[&str] = &["POST"];

pub async fn dispatch(app: &Arc<App>, request: &Request) -> Response {
    let methods = match request.path() {
        "/version" | "/v4/info" | "/v4/stats" | "/v4/metrics" | "/v4/decodetrack" | "/v4/encodetrack"
        | "/v4/loadtracks" | "/v4/profiler/ui" | "/v4/profiler/file" | "/v4/trackstream" | "/v4/loadlyrics"
        | "/v4/loadchapters" | "/v4/meaning" | "/v4/connection" => GET,
        "/v4/workers" | "/v4/youtube/config" => &["GET", "PATCH"],
        "/v4/youtube/oauth" | "/v4/loadstream" | "/v4/profiler" => &["GET", "POST"],
        "/v4/decodetracks" | "/v4/encodedtracks" => POST,
        "/v4/routeplanner/status" | "/v4/routeplanner/free/address" | "/v4/routeplanner/free/all" => &["GET", "POST"],
        path if let Some(route) = app.plugins.route(path) => {
            let method = route.method.as_deref();
            let methods: Vec<&str> = method.into_iter().collect();
            let methods = if methods.is_empty() { GET } else { &methods };
            if !methods.contains(&request.method.as_str()) {
                return web::method_not_allowed(request, methods).await;
            }
            return match &request.exchange {
                Some(exchange) => exchange.answer(&request.body).await,
                None => not_found(request).await,
            };
        }
        _ => {
            return match sessions::handle(app, request).await {
                Some(response) => response,
                None => not_found(request).await,
            };
        }
    };
    if !methods.contains(&request.method.as_str()) {
        return web::method_not_allowed(request, methods).await;
    }
    match request.path() {
        "/version" => Response::text(200, VERSION),
        "/v4/info" => info::handle(app, request).await,
        "/v4/stats" => {
            let mut payload = stats::payload(app);
            payload.insert(String::from("detailedStats"), app.stats.snapshot());
            web::json(request, 200, &payload).await
        }
        "/v4/metrics" => Response::typed(200, "text/plain; version=0.0.4; charset=utf-8", app.stats.metrics.render()),
        "/v4/loadtracks" => load::tracks(app, request).await,
        "/v4/trackstream" => load::stream(app, request).await,
        "/v4/profiler" => profiler::handle(app, request).await,
        "/v4/profiler/ui" => profiler::page(app, request).await,
        "/v4/profiler/file" => profiler::file(app, request).await,
        "/v4/loadstream" => loadstream::handle(app, request).await,
        "/v4/loadlyrics" => load::lyrics(app, request).await,
        "/v4/loadchapters" => load::chapters(app, request).await,
        "/v4/meaning" => load::meaning(app, request).await,
        "/v4/connection" => web::json(request, 200, &app.connection.report()).await,
        "/v4/workers" => workers::handle(request).await,
        "/v4/youtube/config" => youtube::config(app, request).await,
        "/v4/youtube/oauth" => youtube::token(app, request).await,
        "/v4/decodetrack" => codec::decode_one(request).await,
        "/v4/decodetracks" => codec::decode_many(request).await,
        "/v4/encodetrack" => codec::encode_one(request).await,
        "/v4/encodedtracks" => codec::encode_many(request).await,
        _ => route_planner(app, request).await,
    }
}

async fn not_found(request: &Request) -> Response {
    let (method, client, path) = (&request.method, request.client_address(), request.path());
    log!("warn", "Request", "{method} | {client} - {path} not found (response 404)");
    web::error(request, 404, "Not Found", "The requested route was not found.", request.trace()).await
}

async fn route_planner(app: &App, request: &Request) -> Response {
    match (request.method.as_str(), request.path()) {
        ("GET", "/v4/routeplanner/status") => web::json(request, 200, &app.route_planner.status()).await,
        ("POST", "/v4/routeplanner/free/address") => {
            let address = request.body.as_object().and_then(|body| body.get("address")).and_then(Value::as_str);
            match address.filter(|address| !crate::js::trim(address).is_empty()) {
                Some(address) => {
                    app.route_planner.free(address);
                    Response::empty(204)
                }
                None => {
                    let message = "The address field is required.";
                    web::error_at(request, 400, "Bad Request", message, &request.target, false).await
                }
            }
        }
        ("POST", "/v4/routeplanner/free/all") => {
            app.route_planner.free_all();
            Response::empty(204)
        }
        _ => {
            let message = "The requested route planner endpoint was not found.";
            web::error(request, 404, "Not Found", message, false).await
        }
    }
}
