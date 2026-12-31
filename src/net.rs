use std::collections::HashSet;
use std::error::Error;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_compression::tokio::bufread::GzipEncoder;
use bytes::{Bytes, BytesMut};
use futures_util::stream;
use http::Version;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use indexmap::IndexMap;
use reqwest::{Body, Certificate, Client, Response, ResponseBuilderExt};
use rustls::RootCertStore;
use rustls::pki_types::TrustAnchor;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use url::Url;
use webpki_roots::TLS_SERVER_ROOTS;

use crate::dns::Names;
use crate::js;
use crate::json_error;
use crate::log;
use crate::route_planner::RoutePlanner;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_RETRIES: u32 = 3;
const MOST_CLIENTS: usize = 64;
const FORGET_HTTP1_HOSTS: Duration = Duration::from_secs(6 * 60 * 60);
const POOL_IDLE: Duration = Duration::from_secs(90);
const FAST_AGENT: &str = "Mozilla/5.0 (Node.js Http2Client)";
const BROWSER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Proxy {
    pub url: String,
    pub kind: Option<String>,
    pub username: String,
    pub password: String,
}

#[derive(Clone, Default)]
pub enum Payload {
    #[default]
    None,
    Json(Value),
    Text(String),
    Bytes(Bytes),
}

#[derive(Clone)]
pub struct Call {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub payload: Payload,
    pub gzip_payload: bool,
    pub http1: bool,
    pub timeout: Duration,
    pub proxy: Option<Proxy>,
    pub max_redirects: usize,
    pub max_retries: u32,
    pub max_body: usize,
}

#[derive(Default)]
pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Value,
    pub error: Option<String>,
    pub final_url: String,
    pub http1: bool,
}

pub struct Net {
    clients: Mutex<IndexMap<ClientKey, Client>>,
    own_certificates: OnceLock<Vec<Certificate>>,
    planner: Arc<RoutePlanner>,
    fallen: Mutex<(HashSet<String>, Instant)>,
}

fn refused_by_http2(call: &Call) -> bool {
    let object_body = !matches!(call.method, Method::GET | Method::HEAD)
        && matches!(call.payload, Payload::Json(_) | Payload::Bytes(_));
    call.headers.iter().any(|(name, value)| {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "user-agent" | "dnt" => *name != lower,
            "content-type" => object_body && name != "Content-Type",
            "te" => value != "trailers",
            "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade" | "http2-settings" => {
                true
            }
            _ => false,
        }
    })
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    http1: bool,
    old_tls: bool,
    local: Option<IpAddr>,
    proxy: Option<String>,
}

impl Call {
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::GET, url)
    }

    pub fn post(url: impl Into<String>, body: Value) -> Self {
        Self { payload: Payload::Json(body), ..Self::new(Method::POST, url) }
    }

    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            payload: Payload::None,
            gzip_payload: true,
            http1: false,
            timeout: DEFAULT_TIMEOUT,
            proxy: None,
            max_redirects: MAX_REDIRECTS,
            max_retries: MAX_RETRIES,
            max_body: MAX_BODY,
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn to(mut self, url: &str) -> Self {
        url.clone_into(&mut self.url);
        self
    }

    pub fn plain(mut self) -> Self {
        self.gzip_payload = false;
        self
    }

    pub fn http1(mut self) -> Self {
        self.http1 = true;
        self
    }

    pub fn timeout(mut self, milliseconds: u64) -> Self {
        self.timeout = Duration::from_millis(milliseconds);
        self
    }

    pub fn via(mut self, proxy: Option<Proxy>) -> Self {
        self.proxy = proxy;
        self
    }
}

impl Proxy {
    pub fn read(value: &Value) -> Option<Self> {
        let text = |name: &str| js::at(value, name).as_str().unwrap_or_default().to_owned();
        Some(Self {
            url: Some(text("url")).filter(|url| !url.is_empty())?,
            kind: js::at(value, "type").as_str().map(str::to_owned),
            username: text("username"),
            password: text("password"),
        })
    }

    fn has_port(&self) -> bool {
        Url::parse(&self.url)
            .is_ok_and(|url| url.port().is_some() || lazy_regex::regex_is_match!(r":[0-9]+(?:/|$)", &self.url))
    }

    fn is_reverse(&self) -> bool {
        match &self.kind {
            Some(kind) => kind == "reverse",
            None => self.username.is_empty() && self.password.is_empty() && !self.has_port(),
        }
    }
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    pub fn text(&self) -> &str {
        self.body.as_str().unwrap_or_default()
    }

    pub fn failed(&self) -> bool {
        self.error.is_some() || self.status != 200
    }
}

fn root_cause<'a>(error: &'a (dyn Error + 'static)) -> &'a (dyn Error + 'static) {
    let mut current = error;
    while let Some(source) = current.source() {
        current = source;
    }
    current
}

fn cut_without_goodbye(error: &(dyn Error + 'static)) -> bool {
    root_cause(error).to_string().contains("close_notify")
}

fn io_kind(error: &(dyn Error + 'static)) -> Option<std::io::ErrorKind> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            return Some(io.kind());
        }
        current = error.source();
    }
    None
}

fn describe(error: &reqwest::Error, call: &Call, url: &Url) -> String {
    use std::io::ErrorKind;
    if error.is_timeout() {
        return if call.http1 {
            format!("Request timed out after {}ms for {url}", call.timeout.as_millis())
        } else {
            format!("HTTP/2 request timeout for {url}")
        };
    }
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or_default();
    let cause = root_cause(error).to_string();
    match io_kind(error) {
        Some(ErrorKind::ConnectionRefused) => format!("connect ECONNREFUSED {host}:{port}"),
        Some(ErrorKind::ConnectionReset) => String::from("read ECONNRESET"),
        Some(ErrorKind::BrokenPipe) => String::from("write EPIPE"),
        Some(ErrorKind::TimedOut) => format!("connect ETIMEDOUT {host}:{port}"),
        Some(ErrorKind::HostUnreachable) => format!("connect EHOSTUNREACH {host}:{port}"),
        Some(ErrorKind::NetworkUnreachable) => format!("connect ENETUNREACH {host}:{port}"),
        _ if cause.contains("lookup") || cause.contains("resolve") => format!("getaddrinfo ENOTFOUND {host}"),
        _ => cause,
    }
}

fn is_retryable(error: &reqwest::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, HostUnreachable, NetworkUnreachable, TimedOut};
    matches!(io_kind(error), Some(ConnectionReset | TimedOut | BrokenPipe | NetworkUnreachable | HostUnreachable))
}

async fn gzip(body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(body.len() / 2 + 32);
    GzipEncoder::new(body).read_to_end(&mut out).await.map_err(|error| error.to_string())?;
    Ok(out)
}

pub fn parse_json(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).or_else(|error| {
        if let Some(reason) = json_error::describe(text) {
            return Err(reason);
        }
        serde_json::from_str(&replace_lone_surrogates(text)).map_err(|_| error.to_string())
    })
}

fn replace_lone_surrogates(text: &str) -> String {
    let pairs = lazy_regex::regex!(
        r"\\\\|\\u[dD][89abAB][0-9a-fA-F]{2}\\u[dD][c-fC-F][0-9a-fA-F]{2}|\\u[dD][89a-fA-F][0-9a-fA-F]{2}"
    );
    pairs
        .replace_all(text, |found: &lazy_regex::regex::Captures<'_>| {
            let part = &found[0];
            if part.len() == 6 { String::from("\\ufffd") } else { part.to_owned() }
        })
        .into_owned()
}

fn failing_when_silent(response: Response, longest: Duration) -> Result<Response, String> {
    let mut answer = http::Response::builder()
        .status(response.status())
        .version(response.version())
        .url(response.url().clone())
        .body(())
        .map_err(|error| error.to_string())?;
    *answer.headers_mut() = response.headers().clone();
    let body = stream::try_unfold(response, move |mut response| async move {
        let chunk = tokio::time::timeout(longest, response.chunk()).await??;
        Ok::<_, Box<dyn Error + Send + Sync>>(chunk.map(|chunk| (chunk, response)))
    });
    Ok(answer.map(|()| Body::wrap_stream(body)).into())
}

impl Net {
    pub fn new(planner: Arc<RoutePlanner>) -> Self {
        let fallen = Mutex::new((HashSet::new(), Instant::now()));
        Self { clients: Mutex::new(IndexMap::new()), planner, fallen, own_certificates: OnceLock::new() }
    }

    fn over_http1(&self, call: &Call) -> bool {
        if call.http1 {
            return true;
        }
        let host = Url::parse(&call.url).ok().and_then(|url| {
            let host = url.host_str()?;
            Some(url.port().map_or_else(|| host.to_owned(), |port| format!("{host}:{port}")))
        });
        let Some(host) = host else { return true };
        let Ok(mut fallen) = self.fallen.lock() else { return false };
        if fallen.1.elapsed() >= FORGET_HTTP1_HOSTS {
            *fallen = (HashSet::new(), Instant::now());
        }
        if fallen.0.contains(&host) {
            return true;
        }
        let refused = refused_by_http2(call);
        if refused {
            fallen.0.insert(host);
        }
        refused
    }

    fn own_certificates(&self) -> &[Certificate] {
        self.own_certificates.get_or_init(|| {
            let is_built_in = |found: &TrustAnchor<'_>| {
                TLS_SERVER_ROOTS.iter().any(|known| {
                    known.subject == found.subject && known.subject_public_key_info == found.subject_public_key_info
                })
            };
            let certificates = rustls_native_certs::load_native_certs().certs.into_iter();
            let own = certificates.filter(|certificate| {
                let mut store = RootCertStore::empty();
                store.add(certificate.clone()).is_ok() && !store.roots.iter().any(is_built_in)
            });
            own.filter_map(|certificate| Certificate::from_der(&certificate).ok()).collect()
        })
    }

    fn client(&self, key: ClientKey) -> Result<Client, String> {
        let mut clients = self.clients.lock().map_err(|error| error.to_string())?;
        if let Some(client) = clients.shift_remove(&key) {
            clients.insert(key, client.clone());
            return Ok(client);
        }
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(POOL_IDLE)
            .pool_max_idle_per_host(32)
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .local_address(key.local)
            .dns_resolver(Arc::new(Names));
        builder = builder.http1_title_case_headers();
        if key.http1 {
            builder = builder.http1_only();
        }
        if key.old_tls {
            builder = builder.max_tls_version(reqwest::tls::Version::TLS_1_2);
        }
        builder = builder.tls_built_in_native_certs(false);
        for certificate in self.own_certificates() {
            builder = builder.add_root_certificate(certificate.clone());
        }
        builder = match &key.proxy {
            Some(url) => builder.proxy(reqwest::Proxy::all(url).map_err(|error| error.to_string())?),
            None => builder.no_proxy(),
        };
        let client = builder.build().map_err(|error| error.to_string())?;
        if clients.len() >= MOST_CLIENTS {
            clients.shift_remove_index(0);
        }
        clients.insert(key, client.clone());
        Ok(client)
    }

    pub fn plain_clients(&self) -> Result<(Client, Client), String> {
        let following =
            Client::builder().no_proxy().dns_resolver(Arc::new(Names)).build().map_err(|error| error.to_string())?;
        let direct = ClientKey { http1: false, old_tls: false, proxy: None, local: None };
        Ok((following, self.client(direct)?))
    }

    pub async fn stream(&self, call: &Call) -> Result<Response, String> {
        failing_when_silent(self.open(call).await?, call.timeout)
    }

    async fn open(&self, call: &Call) -> Result<Response, String> {
        let mut call = call.clone();
        let mut followed = 0;
        loop {
            if followed >= call.max_redirects {
                return Err(format!("Too many redirects ({}) for {}", call.max_redirects, call.url));
            }
            call.http1 = self.over_http1(&call);
            let response = self.send(&call).await?;
            let status = response.status().as_u16();
            let location = response.headers().get("location").and_then(|value| value.to_str().ok());
            let (301 | 302 | 303 | 307 | 308, Some(location)) = (status, location) else {
                return Ok(response);
            };
            let next = response.url().join(location).map_err(|_| String::from("Invalid URL"))?;
            if status <= 303 && call.method != Method::HEAD {
                call.method = Method::GET;
                call.payload = Payload::None;
            }
            if call.http1 {
                let cookies: Vec<String> = response
                    .headers()
                    .get_all("set-cookie")
                    .iter()
                    .filter_map(|value| value.to_str().ok())
                    .filter_map(|cookie| cookie.split(';').next().map(str::to_owned))
                    .collect();
                if !cookies.is_empty() {
                    let existing = call.headers.iter().position(|(name, _)| name.eq_ignore_ascii_case("cookie"));
                    let mut parts: Vec<String> = existing
                        .map(|index| call.headers.remove(index).1)
                        .into_iter()
                        .filter(|c| !c.is_empty())
                        .collect();
                    parts.extend(cookies);
                    call.headers.push((String::from("cookie"), parts.join("; ")));
                }
            }
            call.url = next.into();
            followed += 1;
        }
    }

    async fn send(&self, call: &Call) -> Result<Response, String> {
        let reverse = call.proxy.as_ref().filter(|proxy| proxy.is_reverse());
        let target = match reverse {
            Some(proxy) => format!("{}/{}", proxy.url.trim_end_matches('/'), call.url),
            None => call.url.clone(),
        };
        let url = Url::parse(&target).map_err(|_| String::from("Invalid URL"))?;
        let forward = call.proxy.as_ref().filter(|proxy| !proxy.is_reverse()).map(|proxy| {
            let mut url = proxy.url.clone();
            if !proxy.username.is_empty()
                && !proxy.password.is_empty()
                && let Ok(mut parsed) = Url::parse(&proxy.url)
            {
                let _ = parsed.set_username(&proxy.username);
                let _ = parsed.set_password(Some(&proxy.password));
                url = parsed.into();
            }
            url
        });
        let http1 = call.http1 || call.proxy.is_some();
        let local = self.planner.next_ip();
        let mut key =
            ClientKey { http1, old_tls: false, local: local.as_deref().and_then(|ip| ip.parse().ok()), proxy: forward };
        let mut client = self.client(key.clone())?;
        let (headers, body) = self.prepare(call, http1).await?;

        let mut attempt = 0;
        loop {
            let mut request = client.request(call.method.clone(), url.clone()).headers(headers.clone());
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let sent = tokio::time::timeout(call.timeout, request.send()).await;
            match sent {
                Ok(Ok(response)) => {
                    if response.status() == 429
                        && let Some(ip) = &local
                    {
                        self.planner.ban(ip);
                    }
                    return Ok(response);
                }
                Ok(Err(error))
                    if http1
                        && !key.old_tls
                        && matches!(call.method, Method::GET | Method::HEAD)
                        && cut_without_goodbye(&error) =>
                {
                    key.old_tls = true;
                    client = self.client(key.clone())?;
                }
                Ok(Err(error)) if is_retryable(&error) && attempt < call.max_retries => {
                    attempt += 1;
                    let delay = 100 * 2_u64.pow(attempt);
                    let reason = describe(&error, call, &url);
                    log!(
                        "warn",
                        "Network",
                        "Request for {url} failed with {reason}. Retrying in {delay}ms... (Attempt {attempt}/{})",
                        call.max_retries
                    );
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Ok(Err(error)) => return Err(describe(&error, call, &url)),
                Err(_) if http1 => {
                    return Err(format!("Request timed out after {}ms for {url}", call.timeout.as_millis()));
                }
                Err(_) => return Err(format!("HTTP/2 request timeout for {url}")),
            }
        }
    }

    async fn prepare(&self, call: &Call, http1: bool) -> Result<(HeaderMap, Option<Bytes>), String> {
        let mut headers = HeaderMap::new();
        let mut set = |name: &str, value: &str| {
            if let (Ok(name), Ok(value)) = (name.parse::<HeaderName>(), HeaderValue::from_str(value)) {
                headers.insert(name, value);
            }
        };
        if http1 {
            set("user-agent", BROWSER_AGENT);
        } else {
            set("user-agent", FAST_AGENT);
            set("dnt", "1");
        }
        for (name, value) in &call.headers {
            set(name, value);
        }
        if matches!(call.method, Method::GET | Method::HEAD) {
            return Ok((headers, None));
        }
        let body = match &call.payload {
            Payload::None => return Ok((headers, None)),
            Payload::Bytes(bytes) => return Ok((headers, Some(bytes.clone()))),
            Payload::Json(value) => {
                headers.insert("content-type", HeaderValue::from_static("application/json"));
                js::stringify(value)
            }
            Payload::Text(text) => {
                headers.entry("content-type").or_insert(HeaderValue::from_static("application/json"));
                text.clone()
            }
        };
        if !call.gzip_payload {
            return Ok((headers, Some(Bytes::from(body))));
        }
        headers.insert("content-encoding", HeaderValue::from_static("gzip"));
        Ok((headers, Some(Bytes::from(gzip(body.as_bytes()).await?))))
    }

    pub async fn bytes(&self, call: &Call) -> Result<(Reply, Bytes), String> {
        let fallback = self.over_http1(call);
        let mut response = self.open(call).await?;
        let negotiated = response.version() <= Version::HTTP_11;
        let mut reply = Reply {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: Value::Null,
            error: None,
            final_url: response.url().to_string(),
            http1: fallback || negotiated,
        };
        let mut body = BytesMut::new();
        loop {
            match tokio::time::timeout(call.timeout, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    body.extend_from_slice(&chunk);
                    if body.len() > call.max_body {
                        let size = body.len();
                        reply.error = Some(format!(
                            "Response body too large for {} ({size} bytes > {} bytes)",
                            call.url, call.max_body
                        ));
                        return Ok((reply, Bytes::new()));
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(error)) if cut_without_goodbye(&error) => break,
                Ok(Err(error)) => {
                    reply.error = Some(root_cause(&error).to_string());
                    return Ok((reply, Bytes::new()));
                }
                Err(_) => {
                    reply.error = Some(format!("HTTP/2 request timeout for {}", call.url));
                    return Ok((reply, Bytes::new()));
                }
            }
        }
        Ok((reply, body.freeze()))
    }

    pub async fn request(&self, call: &Call) -> Result<Reply, String> {
        let (mut reply, bytes) = self.bytes(call).await?;
        if reply.error.is_some() {
            return if reply.http1 { Err(reply.error.unwrap_or_default()) } else { Ok(reply) };
        }
        let text = String::from_utf8_lossy(&bytes);
        let is_json =
            reply.header("content-type").is_some_and(|kind| kind.to_lowercase().starts_with("application/json"));
        if !is_json || text.is_empty() {
            reply.body = Value::String(text.into_owned());
            return Ok(reply);
        }
        match parse_json(&text) {
            Ok(value) => reply.body = value,
            Err(reason) if reply.http1 => {
                return Err(format!("Error processing response body for {}: {reason}", call.url));
            }
            Err(reason) => reply.error = Some(reason),
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_silent_stream_fails_and_a_slow_one_goes_on() -> Result<(), Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/song", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            socket.write_all(b"HTTP/1.1 200 OK\r\nx-kept: yes\r\ncontent-length: 9\r\n\r\nabc").await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            socket.write_all(b"def").await?;
            tokio::time::sleep(Duration::from_secs(20)).await;
            Ok::<_, std::io::Error>(())
        });
        let response = Client::builder().no_proxy().build()?.get(&url).send().await?;
        let mut response = failing_when_silent(response, Duration::from_millis(1000))?;
        assert_eq!(response.url().as_str(), url);
        assert_eq!(response.headers()["x-kept"], "yes");
        assert_eq!(response.chunk().await?.as_deref(), Some(b"abc".as_slice()));
        assert_eq!(response.chunk().await?.as_deref(), Some(b"def".as_slice()));
        assert!(response.chunk().await.is_err());
        server.abort();
        Ok(())
    }

    #[test]
    fn clients_for_changing_addresses_do_not_pile_up() -> Result<(), String> {
        let net = Net::new(Arc::new(RoutePlanner::new(&Value::Null)));
        let key = |last: u32| ClientKey {
            http1: true,
            old_tls: false,
            proxy: None,
            local: Some(std::net::Ipv4Addr::from(0x7f00_0000 + last).into()),
        };
        net.client(key(0))?;
        let began = Instant::now();
        for last in 1..200 {
            net.client(key(last))?;
            net.client(key(0))?;
        }
        println!("{:?} for each client", began.elapsed() / 199);
        let clients = net.clients.lock().map_err(|error| error.to_string())?;
        assert_eq!(clients.len(), MOST_CLIENTS);
        assert!(clients.contains_key(&key(0)) && clients.contains_key(&key(199)) && !clients.contains_key(&key(1)));
        Ok(())
    }

    #[test]
    fn headers_http2_refuses_send_the_request_over_http1() {
        let call = |name: &str| Call::get("https://example.com/a").header(name, "x");
        assert!(refused_by_http2(&call("User-Agent")));
        assert!(!refused_by_http2(&call("user-agent")));
        assert!(refused_by_http2(&call("Connection")));
        assert!(!refused_by_http2(&call("Referer")));
        assert!(!refused_by_http2(&call("content-type")));
        let post = Call::post("https://example.com/a", Value::Null).header("content-type", "x");
        assert!(refused_by_http2(&post));
    }

    #[test]
    fn reverse_proxies_are_recognised_like_the_original() {
        let proxy = |url: &str, kind: Option<&str>| Proxy {
            url: url.to_owned(),
            kind: kind.map(str::to_owned),
            ..Proxy::default()
        };
        assert!(proxy("https://proxy.example", None).is_reverse());
        assert!(!proxy("http://proxy.example:8080", None).is_reverse());
        assert!(!proxy("https://proxy.example:443/", None).is_reverse());
        assert!(!proxy("https://proxy.example", Some("forward")).is_reverse());
    }

    #[test]
    fn upstream_json_may_hold_half_an_emoji() {
        assert_eq!(parse_json(r#"{"a":"x\ud83d"}"#), Ok(serde_json::json!({"a": "x\u{fffd}"})));
        assert_eq!(parse_json(r#"{"a":"\ud83c\udfb5"}"#), Ok(serde_json::json!({"a": "🎵"})));
        assert_eq!(
            parse_json("{"),
            Err(String::from("Expected property name or '}' in JSON at position 1 (line 1 column 2)"))
        );
    }
}
