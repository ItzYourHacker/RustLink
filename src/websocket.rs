use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue, StatusCode};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use lazy_regex::{regex_captures, regex_is_match};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::{Bytes, Message, Utf8Bytes};
use url::Url;

use crate::api::profiler;
use crate::app::App;
use crate::log;
use crate::plugins::packed;
use crate::sessions::{self, Client};
use crate::track::{self, TrackInfo};
use crate::web::{self, Body};

const LOST_CONNECTION: u16 = 1006;
const NO_CODE: u16 = 1005;
const ENCODED_LENGTH: usize = 50;
const FAILED: u16 = 1011;
const LONGEST_WRITE: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Socket(UnboundedSender<Message>);

impl Socket {
    pub fn pair() -> (Self, UnboundedReceiver<Message>) {
        let (sender, outgoing) = unbounded_channel();
        (Self(sender), outgoing)
    }

    pub fn send(&self, text: String) {
        let _ = self.0.send(Message::text(text));
    }

    pub fn send_bytes(&self, bytes: Bytes) -> bool {
        self.0.send(Message::Binary(bytes)).is_ok()
    }

    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    pub fn ping(&self) {
        let _ = self.0.send(Message::Ping(Bytes::new()));
    }

    pub fn close(&self, code: u16, reason: &str) {
        let frame = CloseFrame { code: code.into(), reason: Utf8Bytes::from(reason) };
        let _ = self.0.send(Message::Close(Some(frame)));
    }
}

enum Route {
    Gateway,
    Voice(String),
    LiveChat(String),
}

struct Refusal(u16, String);

fn route(path: &str) -> Option<Route> {
    if path == "/v4/websocket" {
        return Some(Route::Gateway);
    }
    if let Some((_, guild)) = regex_captures!(r"^/v4/websocket/voice/([A-Za-z0-9]+)/?$", path) {
        return Some(Route::Voice(guild.to_owned()));
    }
    regex_captures!(r"^/v4/websocket/youtube/live/([^/]+)/?$", path).map(|(_, id)| Route::LiveChat(id.to_owned()))
}

pub fn matches_secret(provided: Option<&str>, expected: &str) -> bool {
    provided.is_some_and(|provided| {
        !provided.is_empty() && !expected.is_empty() && bool::from(provided.as_bytes().ct_eq(expected.as_bytes()))
    })
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok()).filter(|value| !value.is_empty())
}

struct Admitted {
    route: Route,
    client: Client,
    user: String,
    previous: Option<String>,
}

fn admit(app: &App, path: &str, headers: &HeaderMap, address: &str) -> Result<Admitted, Refusal> {
    let refuse = |status: u16, reason: &str| Refusal(status, reason.to_owned());
    if !matches_secret(header(headers, "authorization"), &app.password) {
        return Err(refuse(401, "Invalid password provided."));
    }
    let client = header(headers, "client-name").and_then(Client::parse);
    let client = client.ok_or_else(|| refuse(400, "Invalid or missing Client-Name header."))?;
    let previous = header(headers, "session-id").map(str::to_owned).filter(|id| {
        let known = app.sessions.is_resumable(id);
        if !known {
            log!("warn", "Server", "Session-ID {id} from {address} does not exist or expired. Creating new session.");
        }
        known
    });
    let route = route(path).ok_or_else(|| refuse(404, "Invalid path for WebSocket upgrade."))?;
    let user = header(headers, "user-id").filter(|user| regex_is_match!(r"^[0-9]{18,19}$", user));
    let user = user.ok_or_else(|| refuse(400, "Missing or invalid User-Id header."))?.to_owned();
    if matches!(route, Route::Voice(_)) && !app.enabled("playback.voiceReceive.enabled") {
        return Err(refuse(404, "Voice receive is disabled on this server."));
    }
    Ok(Admitted { route, client, user, previous })
}

pub fn is_upgrade(headers: &HeaderMap) -> bool {
    let asked = headers.get_all("connection").iter().filter_map(|value| value.to_str().ok());
    headers.contains_key("upgrade")
        && asked.flat_map(|value| value.split(',')).any(|value| value.trim().eq_ignore_ascii_case("upgrade"))
}

pub fn refuse(status: u16, reason: String) -> hyper::Response<Body> {
    let mut response = hyper::Response::new(web::full(reason));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    let headers = response.headers_mut();
    headers.insert("rustlink-api-version", HeaderValue::from_static("4"));
    headers.insert("iamrustlink", HeaderValue::from_static("true"));
    headers.insert("content-type", HeaderValue::from_static("text/plain"));
    headers.insert("connection", HeaderValue::from_static("close"));
    response
}

type Stream = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

async fn relay<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: WebSocketStream<S>,
    mut outgoing: UnboundedReceiver<Message>,
    listen: impl Fn(Message),
) -> (u16, String) {
    let lost = |reason: Option<String>| (LOST_CONNECTION, reason.unwrap_or_else(|| String::from("none")));
    loop {
        tokio::select! {
            message = stream.next() => match message {
                Some(Ok(Message::Close(Some(frame)))) => return (frame.code.into(), frame.reason.to_string()),
                Some(Ok(Message::Close(None))) => return (NO_CODE, String::new()),
                Some(Ok(message)) => listen(message),
                Some(Err(reason)) => return lost(Some(format!("Error: {reason}"))),
                None => return lost(None),
            },
            message = outgoing.recv() => {
                let Some(message) = message else { return lost(None) };
                let closing = matches!(message, Message::Close(_));
                match timeout(LONGEST_WRITE, stream.send(message)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(reason)) => return lost(Some(format!("Error: {reason}"))),
                    Err(_) => return lost(Some(String::from("Error: the client stopped reading"))),
                }
                if closing {
                    return lost(None);
                }
            }
        }
    }
}

fn video_of(app: &App, id: &str) -> String {
    let is_video = |track: &TrackInfo| track.source_name.contains("youtube");
    let track = if regex_is_match!("^[0-9]{17,20}$", id) {
        app.sessions
            .player(id)
            .and_then(|player| player.run(|state| state.track.as_ref().map(|track| track.info.clone())))
    } else if id.len() > ENCODED_LENGTH {
        track::decode(id).ok().map(|track| track.info)
    } else {
        None
    };
    track.filter(is_video).map_or_else(|| id.to_owned(), |track| track.identifier)
}

async fn serve(app: Arc<App>, admitted: Admitted, stream: Stream) {
    let (socket, outgoing) = Socket::pair();
    match admitted.route {
        Route::Gateway => {
            let Admitted { client, user, previous, .. } = admitted;
            let about = json!({"name": client.name, "version": client.version});
            let plugged = app.plugins.connected(&socket, &about, previous.as_deref());
            let session = sessions::connect(&app, &socket, &client, &user, previous.as_deref());
            drop(socket);
            let listen = |message| match (plugged, message) {
                (Some(id), Message::Text(text)) => app.plugins.heard(id, &json!(text.as_str()), false),
                (Some(id), Message::Binary(data)) => app.plugins.heard(id, &json!(packed(&data)), true),
                _ => {}
            };
            let (code, reason) = relay(stream, outgoing, listen).await;
            if let Some(id) = plugged {
                app.plugins.disconnected(id, code, &reason);
            }
            sessions::disconnect(&app, &session, &client, code, &reason);
        }
        Route::Voice(guild) => {
            log!("info", "Voice", "Voice socket linked for guild {guild}");
            app.listeners.add(&guild, socket);
            relay(stream, outgoing, drop).await;
            app.listeners.forget_closed(&guild);
        }
        Route::LiveChat(id) => {
            let talk = async {
                match app.sources.youtube(&app).await {
                    Some(youtube) => youtube.live_chat(&app, &video_of(&app, &id), &socket).await,
                    None => socket.close(FAILED, "Worker stream failed"),
                }
            };
            let talk = async {
                talk.await;
                std::future::pending::<()>().await;
            };
            tokio::select! {
                _ = relay(stream, outgoing, drop) => {}
                () = talk => {}
            }
        }
    }
}

pub fn upgrade(app: Arc<App>, remote: SocketAddr, request: hyper::Request<Incoming>) -> hyper::Response<Body> {
    let address = web::address_of(remote);
    let admitted = match admit(&app, request.uri().path(), request.headers(), &address) {
        Ok(admitted) => admitted,
        Err(Refusal(status, reason)) => {
            log!("warn", "Server", "Connection from {address} rejected: {reason}");
            return refuse(status, reason);
        }
    };
    let client = &admitted.client;
    let version = client.version.as_ref().map(|version| format!(" v{version}")).unwrap_or_default();
    log!("info", "Server", "{}{version} connected from {address}", client.name);
    open(request, move |stream| serve(app, admitted, stream))
}

pub fn watch_profiler(app: Arc<App>, remote: SocketAddr, request: hyper::Request<Incoming>) -> hyper::Response<Body> {
    let target = request.uri().path_and_query().map_or("/", |path| path.as_str()).to_owned();
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else { return refuse(400, String::new()) };
    if let Some(reason) = profiler::socket_refusal(&app, &url, request.headers(), web::is_internal(remote)) {
        return refuse(403, reason.to_owned());
    }
    log!("info", "ProfilerSocket", "Profiler socket connected from {} | URL: {target}", web::address_of(remote));
    open(request, async move |stream| {
        let (socket, outgoing) = Socket::pair();
        tokio::select! {
            _ = relay(stream, outgoing, drop) => {}
            () = profiler::watch(&app, &url, &socket) => {}
        }
    })
}

fn open<F>(
    mut request: hyper::Request<Incoming>,
    act: impl FnOnce(Stream) -> F + Send + 'static,
) -> hyper::Response<Body>
where
    F: Future<Output = ()> + Send,
{
    let key = header(request.headers(), "sec-websocket-key").map(|key| derive_accept_key(key.as_bytes()));
    let Some(accepted) = key.and_then(|key| HeaderValue::from_str(&key).ok()) else {
        return refuse(400, String::new());
    };
    let upgraded = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        if let Ok(upgraded) = upgraded.await {
            act(WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await).await;
        }
    });
    let mut response = hyper::Response::new(web::full(""));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert("upgrade", HeaderValue::from_static("websocket"));
    headers.insert("connection", HeaderValue::from_static("Upgrade"));
    headers.insert("sec-websocket-version", HeaderValue::from_static("13"));
    headers.insert("sec-websocket-accept", accepted);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_paths_are_recognised() {
        assert!(matches!(route("/v4/websocket"), Some(Route::Gateway)));
        assert!(route("/v4/websocket/").is_none());
        assert!(matches!(route("/v4/websocket/voice/123/"), Some(Route::Voice(guild)) if guild == "123"));
        assert!(matches!(route("/v4/websocket/youtube/live/abc"), Some(Route::LiveChat(id)) if id == "abc"));
        assert!(route("/v4/stats").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_is_let_go() {
        let (near, _far) = tokio::io::duplex(64);
        let stream = WebSocketStream::from_raw_socket(near, Role::Server, None).await;
        let (socket, outgoing) = Socket::pair();
        socket.send("x".repeat(1000));
        let (code, reason) = relay(stream, outgoing, drop).await;
        assert_eq!((code, reason.as_str()), (LOST_CONNECTION, "Error: the client stopped reading"));
        assert!(socket.is_closed());
    }

    #[test]
    fn secrets_must_match_exactly() {
        assert!(matches_secret(Some("a"), "a"));
        assert!(!matches_secret(Some("a"), "ab"));
        assert!(!matches_secret(None, "a"));
        assert!(!matches_secret(Some(""), ""));
    }
}
