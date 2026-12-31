use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use super::dave::{self, Dave, SILENCE, Say};
use super::packet::{Cipher, ssrc_of};
use crate::audio::resource::Resource;
use crate::dns;
use crate::js;
use crate::player::{Player, Timer, after, every, within};

static GATEWAYS: AtomicU64 = AtomicU64::new(1);

const AGENT: &str = concat!("DiscordBot (https://github.com/ItzYourHacker/RustLink, ", env!("CARGO_PKG_VERSION"), ")");
const FRAME: Duration = Duration::from_millis(20);
const FAREWELL: Duration = Duration::from_secs(2);
const FRAME_SAMPLES: u32 = 960;
const LATE: Duration = Duration::from_millis(100);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const KEEPALIVE: Duration = Duration::from_secs(5);
const SILENCE_FRAMES: u8 = 5;
const STABLE_MS: i64 = 30_000;
const BREAKER_WINDOW_MS: i64 = 60_000;
const BREAKER_LIMIT: u32 = 5;
const FIRST_WAIT: Duration = Duration::from_millis(500);
const MISSED_HEARTBEATS: u32 = 3;
const PROPOSAL_LIMIT: usize = 50;
const MAX_DATAGRAM: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Disconnected,
    Connecting,
    Connected,
    Destroyed,
}

#[derive(Clone, Copy, PartialEq)]
pub enum After {
    Nothing,
    VoiceUpdate,
}

pub enum Event {
    Connection { status: Status, reason: Option<&'static str>, code: Option<u16>, close_reason: Option<String> },
    Playing(&'static str),
    Idle { reason: &'static str, packets: u64 },
    Ready,
    Failed(String),
    Dropped(String),
    Repairing(String),
    Stuck,
    SpeakStart { user: String, ssrc: u32 },
    Speech { ssrc: u32, frame: Vec<u8> },
    SpeakEnd { user: String, ssrc: u32 },
}

#[derive(Clone, Copy, Default)]
pub struct Statistics {
    pub sent: u64,
    pub lost: u64,
    pub expected: u64,
}

struct Server {
    token: String,
    endpoint: String,
}

struct Gateway {
    id: u64,
    out: UnboundedSender<Message>,
}

struct Udp {
    ssrc: u32,
    cipher: Option<Cipher>,
    socket: Option<Arc<UdpSocket>>,
    _receiver: Option<Timer>,
    _keepalive: Option<Timer>,
}

struct Speaker {
    user: String,
    speaking: bool,
}

pub struct Connection {
    handle: Weak<Player>,
    guild: String,
    user: String,
    channel: Option<String>,
    mode: Option<String>,
    pub status: Status,
    pub idle_reason: Option<&'static str>,
    session: Option<String>,
    server: Option<Server>,
    gateway: Option<Gateway>,
    heartbeat: Option<Timer>,
    missed_heartbeats: u32,
    connect_timer: Option<Timer>,
    udp: Option<Udp>,
    keepalives: u32,
    pub ping: i64,
    pub statistics: Statistics,
    sequence: u16,
    timestamp: u32,
    counter: u32,
    next_packet: Instant,
    last_packet: Option<Instant>,
    ticking: Option<Timer>,
    ticks: u64,
    starving: Option<Timer>,
    silence_keepalive: Option<Timer>,
    silence_frames: Option<Timer>,
    pub audio: Option<Resource>,
    upcoming: Option<Timer>,
    last_sequence: i64,
    dave: Option<Dave>,
    dave_version: u16,
    external_sender: Option<Vec<u8>>,
    proposals: VecDeque<Vec<u8>>,
    connected: BTreeSet<String>,
    speakers: HashMap<u32, Speaker>,
    reconnects: u32,
    failures: u32,
    last_reconnect: i64,
    reconnected: Option<bool>,
    after: After,
    missing_key_reported: bool,
    pub stuck_after: Duration,
    pub events: VecDeque<Event>,
}

fn number(value: &Value, path: &str) -> Option<u64> {
    js::at(value, path).as_u64()
}

impl Connection {
    pub fn new(handle: Weak<Player>, guild: &str, user: &str, channel: &str, mode: Option<&str>) -> Self {
        Self {
            handle,
            guild: guild.to_owned(),
            user: user.to_owned(),
            channel: Some(channel.to_owned()).filter(|channel| !channel.is_empty()),
            mode: mode.map(str::to_owned),
            status: Status::Disconnected,
            idle_reason: None,
            session: None,
            server: None,
            gateway: None,
            heartbeat: None,
            missed_heartbeats: 0,
            connect_timer: None,
            udp: None,
            keepalives: 0,
            ping: -1,
            statistics: Statistics::default(),
            sequence: rand::random(),
            timestamp: rand::random(),
            counter: 0,
            next_packet: Instant::now(),
            last_packet: None,
            ticking: None,
            ticks: 0,
            starving: None,
            silence_keepalive: None,
            silence_frames: None,
            audio: None,
            upcoming: None,
            last_sequence: -1,
            dave: None,
            dave_version: dave::LATEST,
            external_sender: None,
            proposals: VecDeque::new(),
            connected: BTreeSet::new(),
            speakers: HashMap::new(),
            reconnects: 0,
            failures: 0,
            last_reconnect: 0,
            reconnected: None,
            after: After::Nothing,
            missing_key_reported: false,
            stuck_after: Duration::from_secs(2),
            events: VecDeque::new(),
        }
    }

    pub fn has_server(&self) -> bool {
        self.server.is_some()
    }

    pub fn is_ready(&self) -> bool {
        self.udp.as_ref().is_some_and(|udp| udp.cipher.is_some())
    }

    fn fail(&mut self, reason: impl Into<String>) {
        self.events.push_back(Event::Failed(reason.into()));
    }

    fn drop_link(&mut self, reason: impl Into<String>) {
        self.events.push_back(Event::Dropped(reason.into()));
    }

    fn move_to(
        &mut self,
        status: Status,
        reason: Option<&'static str>,
        code: Option<u16>,
        close_reason: Option<String>,
    ) {
        self.status = status;
        self.events.push_back(Event::Connection { status, reason, code, close_reason });
    }

    fn idle(&mut self, reason: &'static str) {
        self.idle_reason = Some(reason);
        self.events.push_back(Event::Idle { reason, packets: self.statistics.expected });
    }

    fn say(&self, op: u8, data: Value) {
        if let Some(gateway) = &self.gateway {
            let text = js::stringify(&json!({"op": op, "d": data}));
            let _ = gateway.out.send(Message::Text(Utf8Bytes::from(text)));
        }
    }

    fn say_binary(&self, op: u8, payload: &[u8]) {
        if let Some(gateway) = &self.gateway {
            let _ = gateway.out.send(Message::Binary(Bytes::from([&[op], payload].concat())));
        }
    }

    fn flush_dave(&mut self) {
        for say in self.dave.as_mut().map(Dave::take_outbox).unwrap_or_default() {
            match say {
                Say::Json(op, data) => self.say(op, data),
                Say::Binary(op, payload) => self.say_binary(op, &payload),
            }
        }
    }

    fn set_speaking(&self, speaking: u8) {
        if let Some(udp) = &self.udp {
            self.say(5, json!({"speaking": speaking, "delay": 0, "ssrc": udp.ssrc}));
        }
    }

    fn start_dave(&mut self, version: u16) {
        let Some(channel) = self.channel.as_deref().and_then(|channel| channel.parse().ok()) else { return };
        if self.dave.is_some() {
            return;
        }
        match Dave::new(version, self.user.parse().unwrap_or_default(), channel) {
            Ok(mut dave) => {
                if let Some(sender) = &self.external_sender
                    && let Err(reason) = dave.set_external_sender(sender)
                {
                    self.fail(format!("[DAVE] Failed to apply external sender: {reason}"));
                }
                self.dave = Some(dave);
                self.flush_dave();
                self.drain_proposals();
            }
            Err(reason) => self.fail(format!("[DAVE] Failed to initialize session: {reason}")),
        }
    }

    fn with_dave<T>(&mut self, act: impl FnOnce(&mut Dave) -> Result<T, String>, problem: &str) -> Option<T> {
        let result = act(self.dave.as_mut()?);
        self.flush_dave();
        match result {
            Ok(value) => Some(value),
            Err(reason) => {
                self.fail(format!("[DAVE] {problem}: {reason}"));
                None
            }
        }
    }

    fn propose(&mut self, payload: &[u8], problem: &str) -> bool {
        let connected: Vec<u64> = self.connected.iter().filter_map(|user| user.parse().ok()).collect();
        let Some(dave) = &mut self.dave else { return true };
        match dave.process_proposals(payload, &connected) {
            Ok(Some(commit)) => self.say_binary(dave::COMMIT_WELCOME, &commit),
            Ok(None) => {}
            Err(reason) => {
                if self.with_dave(Dave::recover, "recovery from failed proposals failed").is_some() {
                    self.events.push_back(Event::Repairing(format!("[DAVE] {problem}: {reason}")));
                }
                return false;
            }
        }
        true
    }

    fn drain_proposals(&mut self) {
        while self.dave.as_ref().is_some_and(|dave| dave.external_sender_set)
            && let Some(payload) = self.proposals.pop_front()
        {
            if !self.propose(&payload, "processProposals failed") {
                self.proposals.clear();
            }
        }
    }

    fn group_change(&mut self, payload: &[u8], welcome: bool) {
        let problem = if welcome { "Failed to process welcome" } else { "Failed to process commit" };
        let transition = self.with_dave(|dave| dave.process_group_change(payload, welcome), problem);
        if let Some(Some(id)) = transition {
            self.say(dave::TRANSITION_READY, json!({"transition_id": id}));
        }
    }

    pub fn connect(&mut self, after_connect: After, reconnection: bool) {
        if self.gateway.is_some() {
            self.close_connection(1000, "Normal close", false);
            self.move_to(Status::Disconnected, Some("closed"), Some(4014), Some(String::from("Disconnected.")));
            self.idle("destroyed");
        }
        if reconnection && !self.may_reconnect() {
            return;
        }
        self.move_to(Status::Connecting, None, None, None);
        self.after = after_connect;
        let Some(server) = &self.server else { return };
        let id = GATEWAYS.fetch_add(1, Ordering::Relaxed);
        let (out, outgoing) = unbounded_channel();
        let url = format!("wss://{}/?v=8", server.endpoint);
        let wait = if reconnection { reconnect_delay(self.failures) } else { Duration::ZERO };
        tokio::spawn(run_gateway(self.handle.clone(), id, url, (reconnection, wait), outgoing));
        self.gateway = Some(Gateway { id, out });
        self.connect_timer = Some(after(&self.handle, CONNECT_TIMEOUT, move |state| {
            within(state, |voice| {
                if voice.is_current(id) {
                    voice.drop_link("Voice connection timed out");
                    voice.on_close(id, 1006, None);
                }
            });
        }));
    }

    fn may_reconnect(&mut self) -> bool {
        let now = js::now_ms();
        if now - self.last_reconnect < BREAKER_WINDOW_MS || self.reconnected == Some(false) {
            self.reconnects += 1;
        } else {
            self.reconnects = 0;
        }
        self.last_reconnect = now;
        self.failures = if self.reconnected == Some(false) { self.failures + 1 } else { 0 };
        self.reconnected = Some(false);
        if self.reconnects < BREAKER_LIMIT {
            return true;
        }
        self.fail(format!(
            "Reconnection circuit breaker triggered ({} reconnects). Stopping voice connection for guild {}.",
            self.reconnects, self.guild
        ));
        self.shut_down(
            Status::Disconnected,
            Some("reconnect_circuit_breaker"),
            Some(4015),
            Some(String::from("Too many reconnections")),
        );
        false
    }

    fn is_current(&self, id: u64) -> bool {
        self.gateway.as_ref().is_some_and(|gateway| gateway.id == id)
    }

    fn on_open(&mut self, id: u64, reconnection: bool) {
        if !self.is_current(id) {
            return;
        }
        self.connect_timer = None;
        let token = self.server.as_ref().map(|server| server.token.clone());
        if reconnection && self.is_ready() {
            let resume = json!({
                "server_id": self.guild,
                "session_id": self.session,
                "token": token,
                "seq_ack": self.last_sequence
            });
            self.say(7, resume);
            return;
        }
        self.last_sequence = -1;
        let identify = json!({
            "server_id": self.guild,
            "user_id": self.user,
            "session_id": self.session,
            "token": token,
            "max_dave_protocol_version": if self.channel.is_some() { self.dave_version } else { 0 }
        });
        self.say(0, identify);
    }

    fn on_message(&mut self, id: u64, message: &Message) {
        if !self.is_current(id) {
            return;
        }
        let bytes = match message {
            Message::Text(text) => text.as_bytes(),
            Message::Binary(bytes) => bytes.as_ref(),
            _ => return,
        };
        if let Ok(payload) = serde_json::from_slice::<Value>(bytes)
            && js::at(&payload, "op").is_number()
        {
            if let Some(sequence) = js::at(&payload, "seq").as_i64() {
                self.last_sequence = sequence;
            }
            self.on_json(id, &payload);
            return;
        }
        let ([high, low, op], payload) = match bytes.split_first_chunk::<3>() {
            Some((head, payload)) if matches!(message, Message::Binary(_)) => (*head, payload),
            _ => return,
        };
        self.last_sequence = i64::from(u16::from_be_bytes([high, low]));
        match op {
            dave::EXTERNAL_SENDER => {
                self.external_sender = Some(payload.to_vec());
                if self.dave.is_some() {
                    self.with_dave(|dave| dave.set_external_sender(payload), "Failed to set external sender");
                    self.drain_proposals();
                }
            }
            dave::PROPOSALS => {
                self.start_dave(self.dave_version);
                let Some(dave) = &self.dave else { return };
                if dave.external_sender_set {
                    self.propose(payload, "Failed to process proposals");
                    return;
                }
                if self.proposals.len() >= PROPOSAL_LIMIT {
                    self.proposals.pop_front();
                }
                self.proposals.push_back(payload.to_vec());
            }
            dave::ANNOUNCE_COMMIT => self.group_change(payload, false),
            dave::WELCOME => {
                self.start_dave(self.dave_version);
                self.group_change(payload, true);
            }
            _ => {}
        }
    }

    fn mark_stable(&mut self) {
        self.reconnected = Some(true);
        if js::now_ms() - self.last_reconnect > STABLE_MS {
            self.reconnects = 0;
            self.last_reconnect = 0;
        }
    }

    fn announce_ready(&mut self, reason: &'static str) {
        match std::mem::replace(&mut self.after, After::Nothing) {
            After::Nothing => {}
            After::VoiceUpdate => self.events.push_back(Event::Ready),
        }
        self.move_to(Status::Connected, None, None, None);
        self.idle(reason);
    }

    fn on_json(&mut self, id: u64, payload: &Value) {
        let data = js::at(payload, "d");
        let op = js::at(payload, "op").as_u64().and_then(|op| u8::try_from(op).ok()).unwrap_or(u8::MAX);
        let version = || number(data, "protocol_version").and_then(|version| u16::try_from(version).ok());
        let transition = || number(data, "transition_id").and_then(|id| u16::try_from(id).ok());
        match op {
            2 => self.discover(id, data),
            4 => self.on_session(data),
            5 => {
                let Some(ssrc) = number(data, "ssrc").and_then(|ssrc| u32::try_from(ssrc).ok()) else { return };
                let user = js::to_text(js::at(data, "user_id"));
                self.speakers.insert(ssrc, Speaker { user: user.clone(), speaking: true });
                self.events.push_back(Event::SpeakStart { user, ssrc });
            }
            6 => {
                self.missed_heartbeats = 0;
                self.ping = js::now_ms() - js::at(data, "t").as_i64().unwrap_or_default();
            }
            8 => {
                let interval = js::at(data, "heartbeat_interval").as_f64().unwrap_or(41_250.0).max(1.0);
                self.heartbeat = Some(every(&self.handle, js::pause(interval), move |state| {
                    within(state, |voice| voice.beat(id));
                }));
            }
            9 => {
                self.mark_stable();
                self.announce_ready("reconnected");
            }
            11 => {
                let users = js::at(data, "user_ids").as_array().into_iter().flatten().map(js::to_text);
                self.connected.extend(users.filter(|user| *user != self.user));
                if !self.connected.is_empty() {
                    self.stop_silence_keepalive();
                }
            }
            13 => {
                let user = js::at(data, "user_id");
                if js::truthy(user) {
                    let user = js::to_text(user);
                    self.connected.remove(&user);
                    self.forget_speaker(&user);
                }
                if self.connected.is_empty() {
                    self.start_silence_keepalive();
                }
            }
            dave::PREPARE_TRANSITION => {
                let (Some(version), Some(transition)) = (version(), transition()) else { return };
                if version > 0 {
                    self.start_dave(version);
                }
                let prepared =
                    self.with_dave(|dave| dave.prepare_transition(transition, version), "Failed to prepare transition");
                if prepared == Some(true) {
                    self.say(dave::TRANSITION_READY, json!({"transition_id": transition}));
                }
            }
            dave::EXECUTE_TRANSITION => {
                if let Some(transition) = transition() {
                    self.with_dave(|dave| dave.execute_transition(transition), "Failed to execute transition");
                }
            }
            dave::PREPARE_EPOCH => {
                let epoch = number(data, "epoch").unwrap_or_default();
                let version = version().unwrap_or_default();
                if version > 0 {
                    self.start_dave(version);
                }
                let prepared = self.with_dave(|dave| dave.prepare_epoch(epoch, version), "Failed to prepare epoch");
                if prepared.is_some()
                    && let Some(transition) = transition()
                {
                    self.say(dave::TRANSITION_READY, json!({"transition_id": transition}));
                }
            }
            _ => {}
        }
    }

    fn on_session(&mut self, data: &Value) {
        self.mark_stable();
        if let Some(mode) = js::at(data, "mode").as_str().filter(|mode| !mode.is_empty()) {
            self.mode = Some(mode.to_owned());
        }
        let key: Vec<u8> = js::at(data, "secret_key")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|byte| byte.as_u64().and_then(|byte| u8::try_from(byte).ok()))
            .collect();
        if key.is_empty() {
            self.fail("Select protocol ACK (op 4) returned empty secret_key");
        }
        let cipher = self.mode.as_deref().and_then(|mode| Cipher::new(mode, &key));
        if let Some(udp) = &mut self.udp {
            udp.cipher = cipher;
        }
        self.counter = 0;
        self.announce_ready("connected");

        let version = number(data, "dave_protocol_version").unwrap_or_default();
        self.dave_version = u16::try_from(version).unwrap_or(dave::LATEST).min(dave::LATEST);
        if version == 0 {
            self.with_dave(Dave::turn_off, "Failed to turn off");
        } else if self.dave.is_none() {
            self.start_dave(self.dave_version);
        } else {
            self.with_dave(Dave::offer_key_package, "Failed to send key package");
        }
    }

    fn beat(&mut self, id: u64) {
        if self.missed_heartbeats >= MISSED_HEARTBEATS {
            self.heartbeat = None;
            self.on_close(id, 4015, Some(String::from("Heartbeat timeout")));
            return;
        }
        self.missed_heartbeats += 1;
        self.say(3, json!({"t": js::now_ms(), "seq_ack": self.last_sequence}));
    }

    fn discover(&mut self, id: u64, data: &Value) {
        let Some(ssrc) = number(data, "ssrc").and_then(|ssrc| u32::try_from(ssrc).ok()) else { return };
        let address = js::to_text(js::at(data, "ip"));
        let port = number(data, "port").and_then(|port| u16::try_from(port).ok()).unwrap_or_default();
        self.udp = Some(Udp { ssrc, cipher: None, socket: None, _receiver: None, _keepalive: None });
        let handle = self.handle.clone();
        tokio::spawn(async move {
            let found = match tokio::time::timeout(DISCOVERY_TIMEOUT, find_own_address(&address, port, ssrc)).await {
                Ok(found) => found,
                Err(_) => Err(format!("IP discovery timed out after {}ms", DISCOVERY_TIMEOUT.as_millis())),
            };
            if let Some(player) = handle.upgrade() {
                player.run(|state| within(state, |voice| voice.on_discovered(id, ssrc, found)));
            }
        });
    }

    fn on_discovered(&mut self, id: u64, ssrc: u32, found: Result<(UdpSocket, String, u16), String>) {
        if !self.is_current(id) || self.udp.as_ref().is_none_or(|udp| udp.ssrc != ssrc) {
            return;
        }
        let (socket, own_address, own_port) = match found {
            Ok(found) => found,
            Err(reason) => {
                self.drop_link(format!("IP discovery failed: {reason}"));
                self.udp = None;
                self.on_close(id, 1006, None);
                return;
            }
        };
        let socket = Arc::new(socket);
        let receiver = tokio::spawn(receive(self.handle.clone(), Arc::clone(&socket)));
        if let Some(udp) = &mut self.udp {
            udp.socket = Some(socket);
            udp._receiver = Some(Timer::of(&receiver));
            udp._keepalive = Some(every(&self.handle, KEEPALIVE, |state| {
                within(state, Self::keep_alive);
            }));
        }
        let select = json!({
            "protocol": "udp",
            "data": {"address": own_address, "port": own_port, "mode": self.mode}
        });
        self.say(1, select);
    }

    fn keep_alive(&mut self) {
        let mut packet = [0; 8];
        packet[..4].copy_from_slice(&self.keepalives.to_le_bytes());
        self.keepalives = self.keepalives.wrapping_add(1);
        if let Some(socket) = self.udp.as_ref().and_then(|udp| udp.socket.as_ref()) {
            let _ = socket.try_send(&packet);
        }
    }

    fn on_packet(&mut self, packet: &[u8]) {
        let Some(ssrc) = ssrc_of(packet) else { return };
        let Some(speaker) = self.speakers.get(&ssrc) else { return };
        let Some(cipher) = self.udp.as_ref().and_then(|udp| udp.cipher.as_ref()) else { return };
        let user = speaker.user.clone();
        let mut frame = match cipher.unpack(packet) {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(()) => {
                let mode = if self.mode.as_deref() == Some("aead_aes256_gcm_rtpsize") {
                    "AES-256-GCM"
                } else {
                    "XChaCha20-Poly1305"
                };
                self.fail(format!("Failed to decrypt {mode} packet: Unsupported state or unable to authenticate data"));
                return;
            }
        };
        if let Some(dave) = &mut self.dave {
            let opened = dave.decrypt(frame, user.parse().unwrap_or_default());
            self.flush_dave();
            let Some(opened) = opened else { return };
            frame = opened;
        }
        let Some(speaker) = self.speakers.get_mut(&ssrc) else { return };
        let was_speaking = std::mem::replace(&mut speaker.speaking, frame != SILENCE);
        match (was_speaking, speaker.speaking) {
            (true, false) => self.events.push_back(Event::SpeakEnd { user, ssrc }),
            (false, false) => {}
            (was_speaking, true) => {
                if !was_speaking {
                    self.events.push_back(Event::SpeakStart { user, ssrc });
                }
                self.events.push_back(Event::Speech { ssrc, frame });
            }
        }
    }

    fn forget_speaker(&mut self, user: &str) {
        let gone: HashSet<u32> =
            self.speakers.iter().filter(|(_, speaker)| speaker.user == user).map(|(ssrc, _)| *ssrc).collect();
        for ssrc in gone {
            self.speakers.remove(&ssrc);
            self.events.push_back(Event::SpeakEnd { user: user.to_owned(), ssrc });
        }
    }

    fn on_close(&mut self, id: u64, code: u16, reason: Option<String>) {
        if !self.is_current(id) {
            return;
        }
        self.connect_timer = None;
        if !matches!(code, 1006 | 4015) {
            self.shut_down(Status::Disconnected, Some("closed"), Some(code), reason);
            return;
        }
        let shown = reason.as_deref().unwrap_or("null");
        self.drop_link(format!(
            "Voice WS closed with reconnect code {code} ({shown}). Reconnect attempt {}/{BREAKER_LIMIT}.",
            self.reconnects + 1
        ));
        self.close_connection(code, reason.as_deref().unwrap_or("Closing"), true);
        self.idle("reconnecting");
        self.connect(After::VoiceUpdate, true);
    }

    fn lose_port(&mut self, lost: &Arc<UdpSocket>, reason: &str) {
        let current = self.udp.as_ref().and_then(|udp| udp.socket.as_ref());
        if !current.is_some_and(|socket| Arc::ptr_eq(socket, lost)) {
            return;
        }
        self.udp = None;
        self.drop_link(reason);
        if let Some(id) = self.gateway.as_ref().map(|gateway| gateway.id) {
            self.on_close(id, 1006, None);
        }
    }

    fn start_silence_keepalive(&mut self) {
        if self.silence_keepalive.is_some() {
            return;
        }
        self.set_speaking(1);
        if self.dave.as_ref().is_some_and(|dave| dave.version > 0) {
            return;
        }
        self.silence_keepalive = Some(every(&self.handle, KEEPALIVE, |state| {
            within(state, |voice| {
                if voice.is_ready() && voice.connected.is_empty() {
                    voice.send_frame(SILENCE);
                } else {
                    voice.stop_silence_keepalive();
                }
            });
        }));
    }

    fn stop_silence_keepalive(&mut self) {
        if self.silence_keepalive.take().is_some() {
            self.set_speaking(0);
        }
    }

    fn send_frame(&mut self, frame: &[u8]) {
        if !self.is_ready() {
            if !std::mem::replace(&mut self.missing_key_reported, true) {
                self.fail(format!("sendAudioChunk: UDP secretKey missing (udpInfo={})", self.udp.is_some()));
            }
            return;
        }
        self.missing_key_reported = false;
        let sealed = match &mut self.dave {
            Some(dave) => {
                let sealed = dave.encrypt(frame);
                self.flush_dave();
                sealed
            }
            None => Some(frame.to_vec()),
        };
        let (Some(sealed), Some(udp)) = (sealed, &self.udp) else { return };
        let packet = udp
            .cipher
            .as_ref()
            .and_then(|cipher| cipher.pack(self.sequence, self.timestamp, udp.ssrc, self.counter, &sealed));
        let (Some(packet), Some(socket)) = (packet, &udp.socket) else { return };
        match send_packet(socket, &packet) {
            Ok(_) => self.statistics.sent += 1,
            Err(_) => self.statistics.lost += 1,
        }
        self.statistics.expected += 1;
        self.last_packet = Some(Instant::now());
        self.timestamp = self.timestamp.wrapping_add(FRAME_SAMPLES);
        self.sequence = self.sequence.wrapping_add(1);
        self.counter = self.counter.wrapping_add(1);
    }

    pub fn play(&mut self, resource: Resource) {
        if self.udp.is_none() {
            self.fail("Cannot play audio without UDP info.");
            return;
        }
        let handle = self.handle.clone();
        let task = tokio::spawn(async move {
            resource.readable().await;
            if let Some(player) = handle.upgrade() {
                player.run(|state| within(state, |voice| voice.start(resource)));
            }
        });
        self.upcoming = Some(Timer::of(&task));
    }

    pub fn hold(&mut self, resource: Resource) {
        self.upcoming = None;
        self.audio = Some(resource);
    }

    fn start(&mut self, resource: Resource) {
        if self.audio.is_some() && self.ticking.take().is_some() {
            self.starving = None;
            self.statistics = Statistics::default();
        }
        self.audio = Some(resource);
        self.unpause("requested");
    }

    pub fn unpause(&mut self, reason: &'static str) {
        self.silence_frames = None;
        self.idle_reason = None;
        self.events.push_back(Event::Playing(reason));
        self.set_speaking(1);
        let now = Instant::now();
        if let Some(last) = self.last_packet {
            let gap = now - last;
            if gap > FRAME * 2 {
                let lost = u32::try_from(gap.as_millis() / FRAME.as_millis()).unwrap_or_default();
                self.timestamp = self.timestamp.wrapping_add(lost.wrapping_mul(FRAME_SAMPLES));
            }
        }
        self.next_packet = now;
        self.ticks += 1;
        let id = self.ticks;
        let handle = self.handle.clone();
        let task = tokio::spawn(async move {
            while let Some(player) = handle.upgrade() {
                let next = player.run(|state| within(state, |voice| voice.tick(id)).flatten());
                drop(player);
                let Some(next) = next else { break };
                tokio::time::sleep_until(next).await;
            }
        });
        self.ticking = Some(Timer::of(&task));
    }

    fn tick(&mut self, id: u64) -> Option<Instant> {
        if id != self.ticks || self.ticking.is_none() {
            return None;
        }
        let audio = self.audio.as_ref()?;
        let now = Instant::now();
        if now.saturating_duration_since(self.next_packet) > LATE {
            self.next_packet = now;
        }
        if let Some(frame) = audio.read() {
            self.starving = None;
            self.send_frame(&frame);
        } else if audio.is_finished() {
            let reason = if audio.is_broken() { "dropped" } else { "finished" };
            self.stop(reason);
            return None;
        } else {
            self.send_frame(SILENCE);
            if self.starving.is_none() {
                self.starving = Some(after(&self.handle, self.stuck_after, |state| {
                    within(state, |voice| {
                        voice.events.push_back(Event::Stuck);
                        voice.pause("stuck");
                    });
                }));
            }
        }
        self.next_packet += FRAME;
        Some(self.next_packet)
    }

    fn halt(&mut self) {
        self.ticking = None;
        self.ticks += 1;
        self.starving = None;
    }

    pub fn stop(&mut self, reason: &'static str) {
        self.stop_silence_keepalive();
        self.halt();
        self.upcoming = None;
        if let Some(audio) = self.audio.take() {
            audio.destroy();
        }
        self.idle(reason);
        self.statistics = Statistics::default();
        self.send_silence(0);
    }

    pub fn pause(&mut self, reason: &'static str) {
        self.idle(reason);
        self.halt();
        self.send_silence(0);
    }

    fn send_silence(&mut self, sent: u8) {
        if !self.is_ready() {
            self.silence_frames = None;
            self.set_speaking(0);
            return;
        }
        self.send_frame(SILENCE);
        if sent + 1 < SILENCE_FRAMES {
            self.silence_frames = Some(after(&self.handle, FRAME, move |state| {
                within(state, |voice| voice.send_silence(sent + 1));
            }));
        } else {
            self.silence_frames = None;
            self.set_speaking(0);
        }
    }

    fn close_connection(&mut self, code: u16, reason: &str, keep_udp: bool) {
        self.heartbeat = None;
        self.missed_heartbeats = 0;
        self.silence_keepalive = None;
        self.silence_frames = None;
        self.connect_timer = None;
        self.halt();
        self.connected.clear();
        if let Some(gateway) = self.gateway.take() {
            let code = if matches!(code, 1005 | 1006 | 1015) { 1000 } else { code };
            let frame = CloseFrame { code: code.into(), reason: Utf8Bytes::from(reason) };
            let _ = gateway.out.send(Message::Close(Some(frame)));
        }
        if !keep_udp {
            self.sequence = 0;
            self.timestamp = 0;
            self.udp = None;
        }
        self.last_packet = None;
    }

    fn shut_down(&mut self, status: Status, reason: Option<&'static str>, code: Option<u16>, close: Option<String>) {
        self.close_connection(1000, "Normal closure", false);
        self.server = None;
        self.session = None;
        self.dave = None;
        self.proposals.clear();
        self.speakers.clear();
        self.move_to(status, reason, code, close);
        self.idle("destroyed");
    }

    pub fn destroy(&mut self) {
        self.upcoming = None;
        self.shut_down(Status::Destroyed, None, None, None);
        if let Some(audio) = self.audio.take() {
            audio.destroy();
        }
    }

    fn change_channel(&mut self, channel: Option<&str>) {
        let Some(channel) = channel.filter(|channel| !channel.is_empty() && self.channel.as_deref() != Some(channel))
        else {
            return;
        };
        self.channel = Some(channel.to_owned());
        self.dave = None;
        self.external_sender = None;
        self.proposals.clear();
        self.connected.clear();
    }

    pub fn update_state(&mut self, session: &str, channel: Option<&str>) {
        self.session = Some(session.to_owned());
        self.change_channel(channel);
    }

    pub fn update_server(&mut self, token: &str, endpoint: &str, channel: Option<&str>, forget: bool) {
        if forget {
            self.server = None;
        }
        self.change_channel(channel);
        if self.server.as_ref().is_some_and(|server| server.token == token && server.endpoint == endpoint) {
            return;
        }
        self.server = Some(Server { token: token.to_owned(), endpoint: endpoint.to_owned() });
        if self.gateway.is_some() && matches!(self.status, Status::Connected | Status::Connecting) {
            self.connect(After::Nothing, false);
        }
    }
}

fn reconnect_delay(earlier: u32) -> Duration {
    if earlier == 0 { Duration::ZERO } else { FIRST_WAIT * 2_u32.pow(earlier.min(BREAKER_LIMIT) - 1) }
}

async fn find_own_address(address: &str, port: u16, ssrc: u32) -> Result<(UdpSocket, String, u16), String> {
    let failed = |reason: std::io::Error| reason.to_string();
    let socket = UdpSocket::bind("0.0.0.0:0").await.map_err(failed)?;
    socket.connect((address, port)).await.map_err(failed)?;
    let mut request = [0; 74];
    request[..2].copy_from_slice(&1_u16.to_be_bytes());
    request[2..4].copy_from_slice(&70_u16.to_be_bytes());
    request[4..8].copy_from_slice(&ssrc.to_be_bytes());
    socket.send(&request).await.map_err(failed)?;
    let mut buffer = [0; MAX_DATAGRAM];
    loop {
        let length = socket.recv(&mut buffer).await.map_err(failed)?;
        let answer = &buffer[..length];
        if length < 10 || answer[..2] != 2_u16.to_be_bytes() {
            continue;
        }
        let Some(end) = answer[8..].iter().position(|byte| *byte == 0) else { continue };
        let own = String::from_utf8_lossy(&answer[8..8 + end]).into_owned();
        let port = u16::from_be_bytes([answer[length - 2], answer[length - 1]]);
        if own.is_empty() || port == 0 {
            return Err(String::from("invalid data"));
        }
        return Ok((socket, own, port));
    }
}

async fn next_packet(socket: &UdpSocket, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match socket.recv(buffer).await {
            Err(reason) if reason.kind() == ErrorKind::ConnectionRefused => tokio::time::sleep(FRAME).await,
            received => return received,
        }
    }
}

fn send_packet(socket: &UdpSocket, packet: &[u8]) -> std::io::Result<usize> {
    match socket.try_send(packet) {
        Err(reason) if reason.kind() == ErrorKind::ConnectionRefused => socket.try_send(packet),
        sent => sent,
    }
}

async fn receive(handle: Weak<Player>, socket: Arc<UdpSocket>) {
    let mut buffer = [0; MAX_DATAGRAM];
    loop {
        match next_packet(&socket, &mut buffer).await {
            Ok(length) => {
                let Some(player) = handle.upgrade() else { break };
                player.run(|state| within(state, |voice| voice.on_packet(&buffer[..length])));
            }
            Err(reason) => {
                if let Some(player) = handle.upgrade() {
                    player.run(|state| within(state, |voice| voice.lose_port(&socket, &reason.to_string())));
                }
                break;
            }
        }
    }
}

async fn run_gateway(
    handle: Weak<Player>,
    id: u64,
    url: String,
    (reconnection, wait): (bool, Duration),
    mut outgoing: UnboundedReceiver<Message>,
) {
    let tell = |act: &dyn Fn(&mut Connection)| {
        if let Some(player) = handle.upgrade() {
            player.run(|state| within(state, |voice| act(voice)));
        }
    };
    let attempt = async {
        tokio::time::sleep(wait).await;
        let mut request = url.as_str().into_client_request().map_err(|reason| reason.to_string())?;
        request.headers_mut().insert("User-Agent", HeaderValue::from_static(AGENT));
        let host = request.uri().host().ok_or("The voice address has no host.")?.to_owned();
        let usual = if request.uri().scheme_str() == Some("ws") { 80 } else { 443 };
        let port = request.uri().port_u16().unwrap_or(usual);
        let stream = dns::connect(&host, port).await.map_err(|reason| reason.to_string())?;
        stream.set_nodelay(true).map_err(|reason| reason.to_string())?;
        tokio_tungstenite::client_async_tls(request, stream).await.map_err(|reason| reason.to_string())
    };
    let mut socket = match attempt.await {
        Ok((socket, _)) => socket,
        Err(reason) => {
            tell(&|voice| {
                if voice.is_current(id) {
                    voice.drop_link(reason.clone());
                    voice.on_close(id, 1006, None);
                }
            });
            return;
        }
    };
    tell(&|voice| voice.on_open(id, reconnection));
    let mut close: (u16, Option<String>) = (1006, None);
    loop {
        tokio::select! {
            message = outgoing.recv() => {
                let Some(message) = message else { break };
                let closing = matches!(message, Message::Close(_));
                if socket.send(message).await.is_err() || closing {
                    break;
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Close(frame))) => {
                    close = frame.map_or((1005, Some(String::new())), |frame| {
                        (frame.code.into(), Some(frame.reason.as_str().to_owned()))
                    });
                    break;
                }
                Some(Ok(message)) => {
                    tell(&|voice| voice.on_message(id, &message));
                }
                Some(Err(reason)) => {
                    tell(&|voice| {
                        if voice.is_current(id) {
                            voice.drop_link(reason.to_string());
                        }
                    });
                    break;
                }
                None => break,
            },
        }
    }
    tell(&|voice| voice.on_close(id, close.0, close.1.clone()));
    let farewell = async { while matches!(socket.next().await, Some(Ok(_))) {} };
    let _ = tokio::time::timeout(FAREWELL, farewell).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failed_attempts_are_waited_for() {
        assert_eq!([0, 1, 2, 3, 4].map(|failures| reconnect_delay(failures).as_millis()), [0, 500, 1000, 2000, 4000]);
    }

    #[tokio::test]
    async fn a_voice_port_that_blinks_is_waited_for() -> std::io::Result<()> {
        let far = UdpSocket::bind("127.0.0.1:0").await?;
        let address = far.local_addr()?;
        let near = UdpSocket::bind("127.0.0.1:0").await?;
        near.connect(address).await?;
        drop(far);
        near.writable().await?;
        for _ in 0..3 {
            assert_eq!(send_packet(&near, b"sound").ok(), Some(5));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut buffer = [0; 16];
        assert!(tokio::time::timeout(Duration::from_millis(100), next_packet(&near, &mut buffer)).await.is_err());
        let far = UdpSocket::bind(address).await?;
        far.send_to(b"back", near.local_addr()?).await?;
        assert_eq!(next_packet(&near, &mut buffer).await?, 4);
        Ok(())
    }
}
