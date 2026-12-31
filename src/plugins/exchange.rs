use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use futures_util::stream::poll_fn;
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::sync::oneshot;

use super::{Host, hold};
use crate::app::App;
use crate::audio::input::{Chunk, queue};
use crate::js;
use crate::log;
use crate::scripting::Answer;
use crate::web::{self, Response};

struct Reply {
    head: oneshot::Receiver<Value>,
    body: Receiver<Chunk>,
}

pub struct Exchange {
    app: Arc<App>,
    id: u64,
    given: Value,
    accepts: String,
    reply: Mutex<Option<Reply>>,
    headers: Mutex<Vec<(HeaderName, HeaderValue)>>,
}

fn pairs(list: &Value) -> Vec<(HeaderName, HeaderValue)> {
    let pair = |pair: &Value| {
        let name = js::at(pair, "0").as_str()?.parse().ok()?;
        Some((name, HeaderValue::from_str(js::at(pair, "1").as_str()?).ok()?))
    };
    list.as_array().into_iter().flatten().filter_map(pair).collect()
}

fn shown(headers: &HeaderMap) -> Value {
    let mut map = Map::new();
    for name in headers.keys() {
        let values: Vec<_> =
            headers.get_all(name).iter().map(|value| String::from_utf8_lossy(value.as_bytes())).collect();
        map.insert(name.to_string(), values.join(if name == "cookie" { "; " } else { ", " }).into());
    }
    map.into()
}

impl Exchange {
    pub fn open(
        app: &Arc<App>,
        method: &str,
        target: &str,
        headers: &HeaderMap,
        remote: SocketAddr,
    ) -> Option<Arc<Self>> {
        let (host, known) = app.plugins.host()?;
        let watched = known.middlewares + known.track_modifiers + known.routes.len() > 0
            || known.hooks.contains("front.onRESTRequest");
        if !watched {
            return None;
        }
        let id = host.id();
        let (sender, head) = oneshot::channel();
        let (output, body) = queue(0);
        hold(&host.heads).insert(id, sender);
        hold(&host.pipes).insert(id, output);
        let accepts = headers.get("accept-encoding").and_then(|value| value.to_str().ok()).unwrap_or_default();
        Some(Arc::new(Self {
            app: Arc::clone(app),
            id,
            given: json!({
                "method": method,
                "url": target,
                "headers": shown(headers),
                "address": remote.ip().to_string(),
                "port": remote.port()
            }),
            accepts: accepts.to_owned(),
            reply: Mutex::new(Some(Reply { head, body })),
            headers: Mutex::default(),
        }))
    }

    fn host(&self) -> Option<&Host> {
        self.app.plugins.host().map(|(host, _)| host)
    }

    async fn asked(self: &Arc<Self>, step: &str) -> Option<Response> {
        let outcome = self.host()?.engine.call(step, json!([self.id, self.given])).await;
        self.settled(outcome).await
    }

    pub async fn arrive(self: &Arc<Self>) -> Option<Response> {
        let known = self.app.plugins.host()?.1;
        if !known.hooks.contains("front.onRESTRequest") {
            return None;
        }
        self.asked("__plugins.arrive").await
    }

    pub async fn filter(self: &Arc<Self>) -> Option<Response> {
        let known = self.app.plugins.host()?.1;
        if known.middlewares == 0 {
            return None;
        }
        self.asked("__plugins.filter").await
    }

    async fn settled(self: &Arc<Self>, outcome: Answer) -> Option<Response> {
        match outcome {
            Ok(outcome) if outcome["handled"] == true => Some(self.response().await),
            Ok(outcome) => {
                *hold(&self.headers) = pairs(&outcome["headers"]);
                None
            }
            Err(failure) => {
                log!("error", "Server", "Failed to handle HTTP request: {}", failure.message);
                Some(Response::text(500, "Internal Server Error"))
            }
        }
    }

    pub async fn answer(self: &Arc<Self>, body: &Value) -> Response {
        if let Some(host) = self.host() {
            host.engine.post("__plugins.route", &json!([self.id, self.given, body]));
        }
        self.response().await
    }

    async fn response(self: &Arc<Self>) -> Response {
        let reply = hold(&self.reply).take();
        let Some(Reply { head, mut body }) = reply else { return Response::text(500, "Internal Server Error") };
        let Ok(head) = head.await else { return Response::text(500, "Internal Server Error") };
        let status = head["status"].as_u64().and_then(|status| u16::try_from(status).ok()).unwrap_or(200);
        let mut response = match head.get("json") {
            Some(data) => web::encoded(&self.accepts, status, js::stringify(&self.modified(data.clone()).await)).await,
            None => {
                let kept = Arc::clone(self);
                let mut response = Response::empty(status);
                response.body = web::streamed(poll_fn(move |context| {
                    let _open = &kept;
                    body.poll_recv(context)
                }));
                response
            }
        };
        self.add_headers(&mut response, pairs(&head["headers"]));
        response
    }

    fn add_headers(&self, response: &mut Response, headers: Vec<(HeaderName, HeaderValue)>) {
        let taken: Vec<HeaderName> = response.headers.iter().map(|(name, _)| name.clone()).collect();
        response.headers.extend(headers.into_iter().filter(|(name, _)| !taken.contains(name)));
    }

    pub fn finish(&self, response: &mut Response) {
        let headers = std::mem::take(&mut *hold(&self.headers));
        self.add_headers(response, headers);
    }

    pub fn is_modifying(&self) -> bool {
        self.app.plugins.host().is_some_and(|(_, known)| known.track_modifiers > 0)
    }

    pub async fn modified(&self, data: Value) -> Value {
        if !self.is_modifying() || !(data.is_object() || data.is_array()) {
            return data;
        }
        let Some(host) = self.host() else { return data };
        match host.engine.call("__plugins.modify", json!([data])).await {
            Ok(modified) => modified,
            Err(failure) => {
                log!("error", "PluginManager", "Track modifier error: {}", failure.message);
                data
            }
        }
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        if let Some((host, _)) = self.app.plugins.host() {
            hold(&host.heads).remove(&self.id);
            hold(&host.pipes).remove(&self.id);
            host.engine.post("__plugins.leave", &json!([self.id]));
        }
    }
}
