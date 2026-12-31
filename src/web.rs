use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use async_compression::tokio::bufread::{BrotliEncoder, GzipEncoder, ZlibEncoder, ZstdEncoder};
use bytes::Bytes;
use futures_util::stream::poll_fn;
use futures_util::{Stream, StreamExt, TryStreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::Receiver;
use url::Url;

use crate::app::App;
use crate::audio::input::Chunk;
use crate::js;
use crate::log;
use crate::plugins::Exchange;

pub type Body = BoxBody<Bytes, std::io::Error>;

const SINGLE_HEADERS: &[&str] = &[
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

pub struct Request {
    pub method: Method,
    pub target: String,
    pub url: Url,
    pub headers: HeaderMap,
    pub remote: SocketAddr,
    pub raw: Bytes,
    pub body: Value,
    pub exchange: Option<Arc<Exchange>>,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: Body,
}

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never: Infallible| match never {}).boxed()
}

pub fn is_internal(remote: SocketAddr) -> bool {
    matches!(remote.ip().to_string().as_str(), "127.0.0.1" | "::1")
}

pub fn address_of(remote: SocketAddr) -> String {
    let kind = if is_internal(remote) { "[Internal]" } else { "[External]" };
    format!("{kind} ({}:{})", remote.ip(), remote.port())
}

pub fn flowing(first: Bytes, mut rest: Receiver<Result<Bytes, String>>, held: impl Send + Sync + 'static) -> Body {
    let first = futures_util::stream::iter([Ok(first)]);
    streamed(first.chain(poll_fn(move |context| {
        let _open = &held;
        rest.poll_recv(context)
    })))
}

pub fn streamed(chunks: impl Stream<Item = Chunk> + Send + Sync + 'static) -> Body {
    BodyExt::boxed(StreamBody::new(chunks.map_err(std::io::Error::other).map_ok(Frame::data)))
}

impl Request {
    pub fn path(&self) -> &str {
        self.url.path()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    pub fn query(&self, name: &str) -> Option<String> {
        self.url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned())
    }

    pub fn trace(&self) -> bool {
        self.query("trace").as_deref() == Some("true")
    }

    pub fn is_internal(&self) -> bool {
        is_internal(self.remote)
    }

    pub fn client_address(&self) -> String {
        address_of(self.remote)
    }

    pub fn headers_json(&self) -> String {
        let mut map = Map::new();
        for name in self.headers.keys() {
            let values: Vec<String> = self
                .headers
                .get_all(name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect();
            let name = name.as_str();
            let value = if matches!(name, "authorization" | "host") {
                Value::from("[REDACTED]")
            } else if name == "set-cookie" {
                Value::from(values)
            } else if SINGLE_HEADERS.contains(&name) {
                Value::from(values.into_iter().next())
            } else {
                Value::from(values.join(if name == "cookie" { "; " } else { ", " }))
            };
            map.insert(name.to_owned(), value);
        }
        js::stringify(&Value::Object(map))
    }

    #[cfg(test)]
    pub fn synthetic(method: &str, target: &str, headers: &[(&str, &str)]) -> Result<Self, String> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            let name = name.parse::<HeaderName>().map_err(|error| error.to_string())?;
            map.insert(name, value.parse().map_err(|_| String::from("invalid header"))?);
        }
        Ok(Self {
            method: method.parse().map_err(|_| String::from("invalid method"))?,
            target: target.to_owned(),
            url: Url::parse(&format!("http://localhost{target}")).map_err(|error| error.to_string())?,
            headers: map,
            remote: SocketAddr::from(([127, 0, 0, 1], 40_000)),
            raw: Bytes::new(),
            body: Value::Null,
            exchange: None,
        })
    }
}

impl Response {
    pub fn empty(status: u16) -> Self {
        Self { status, headers: Vec::new(), body: full(Bytes::new()) }
    }

    pub fn typed(status: u16, content_type: &'static str, body: impl Into<Bytes>) -> Self {
        let mut response = Self { status, headers: Vec::new(), body: full(body) };
        response.set("content-type", content_type);
        response
    }

    pub fn text(status: u16, body: impl Into<Bytes>) -> Self {
        Self::typed(status, "text/plain", body)
    }

    pub fn set(&mut self, name: &'static str, value: &str) {
        if let Ok(value) = HeaderValue::from_str(value) {
            let name = HeaderName::from_static(name);
            self.headers.retain(|(existing, _)| *existing != name);
            self.headers.push((name, value));
        }
    }
}

async fn compress(encoding: &str, body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() / 4 + 64);
    let done = match encoding {
        "zstd" => ZstdEncoder::new(body).read_to_end(&mut out).await,
        "br" => BrotliEncoder::with_quality(body, async_compression::Level::Precise(4)).read_to_end(&mut out).await,
        "gzip" => GzipEncoder::new(body).read_to_end(&mut out).await,
        _ => ZlibEncoder::new(body).read_to_end(&mut out).await,
    };
    done.ok().map(|_| out)
}

pub async fn json<T: Serialize + ?Sized>(request: &Request, status: u16, data: &T) -> Response {
    let modifying = request.exchange.as_ref().filter(|exchange| exchange.is_modifying());
    let text = match (modifying, serde_json::to_value(data)) {
        (Some(exchange), Ok(data)) => js::stringify(&exchange.modified(data).await),
        _ => js::stringify(data),
    };
    encoded(request.header("accept-encoding").unwrap_or_default(), status, text).await
}

pub async fn encoded(accepted: &str, status: u16, text: String) -> Response {
    let encoding = ["zstd", "br", "gzip", "deflate"].into_iter().find(|name| accepted.contains(name));
    if let Some(encoding) = encoding {
        return match compress(encoding, text.as_bytes()).await {
            Some(body) => {
                let mut response = Response::typed(status, "application/json", body);
                response.set("content-encoding", encoding);
                response
            }
            None => Response::typed(500, "application/json", r#"{"error":"Compression failed"}"#),
        };
    }
    Response::typed(status, "application/json", text)
}

pub async fn error(request: &Request, status: u16, title: &str, message: &str, trace: bool) -> Response {
    error_at(request, status, title, message, request.path(), trace).await
}

pub async fn error_at(request: &Request, status: u16, title: &str, message: &str, path: &str, trace: bool) -> Response {
    let mut payload = Map::new();
    payload.insert(String::from("timestamp"), Value::from(js::now_ms()));
    payload.insert(String::from("status"), Value::from(status));
    payload.insert(String::from("error"), Value::from(title));
    if trace {
        payload.insert(String::from("trace"), Value::from("Error\n    at sendErrorResponse (rustlink)"));
    }
    payload.insert(String::from("message"), Value::from(message));
    payload.insert(String::from("path"), Value::from(path));
    json(request, status, &payload).await
}

pub async fn method_not_allowed(request: &Request, allowed: &[&str]) -> Response {
    let method = &request.method;
    log!("warn", "Server", "Method not allowed: {method} {} from {}", request.path(), request.client_address());
    let mut payload = Map::new();
    payload.insert(String::from("timestamp"), Value::from(js::now_ms()));
    payload.insert(String::from("status"), Value::from(405));
    payload.insert(String::from("error"), Value::from("Method Not Allowed"));
    payload.insert(String::from("message"), Value::from(format!("Method must be one of {}", allowed.join(", "))));
    payload.insert(String::from("path"), Value::from(request.path()));
    if request.trace() {
        payload.insert(String::from("trace"), Value::from("Error\n    at verifyMethod (rustlink)"));
    }
    json(request, 405, &payload).await
}

pub fn bare(response: Response) -> hyper::Response<Body> {
    let mut answer = hyper::Response::new(response.body);
    *answer.status_mut() =
        http::StatusCode::from_u16(response.status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR);
    answer.headers_mut().extend(response.headers);
    answer
}

pub fn finish(app: &App, requested_headers: Option<&str>, response: Response) -> hyper::Response<Body> {
    let mut answer = hyper::Response::new(response.body);
    *answer.status_mut() =
        http::StatusCode::from_u16(response.status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR);
    let headers = answer.headers_mut();
    if app.cors {
        let allowed = requested_headers.filter(|value| !value.is_empty()).unwrap_or(
            "Authorization, Content-Type, Accept, Origin, User-Agent, Client-Name, User-Id, Session-Id, X-Requested-With, Access-Control-Request-Method, Access-Control-Request-Headers",
        );
        headers.insert("access-control-allow-origin", HeaderValue::from_static("*"));
        headers.insert(
            "access-control-allow-methods",
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS, HEAD"),
        );
        if let Ok(value) = HeaderValue::from_str(allowed) {
            headers.insert("access-control-allow-headers", value);
        }
        headers.insert("access-control-max-age", HeaderValue::from_static("86400"));
    }
    headers.insert("rustlink-api-version", HeaderValue::from_static("4"));
    headers.insert("iamrustlink", HeaderValue::from_static("true"));
    for (name, _) in &response.headers {
        headers.remove(name);
    }
    for (name, value) in response.headers {
        headers.append(name, value);
    }
    answer
}
