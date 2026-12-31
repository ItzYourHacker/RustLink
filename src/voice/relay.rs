use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use bytes::{BufMut, Bytes, BytesMut};

use crate::app::App;
use crate::audio::{CHANNELS, RATE};
use crate::js;
use crate::log;
use crate::websocket::Socket;

const START: u8 = 1;
const STOP: u8 = 2;
const DATA: u8 = 3;
const LONGEST_FRAME: usize = 5760 * CHANNELS;

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Opus = 0,
    Pcm = 2,
}

struct Speaker {
    user: String,
    format: Format,
    decoder: Option<opus::Decoder>,
}

pub struct Relay {
    format: Format,
    speakers: HashMap<u32, Speaker>,
}

#[derive(Default)]
pub struct Listeners(Mutex<HashMap<String, Vec<Socket>>>);

impl Listeners {
    pub fn add(&self, guild: &str, socket: Socket) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).entry(guild.to_owned()).or_default().push(socket);
    }

    pub fn forget_closed(&self, guild: &str) {
        self.keep(guild, |socket| !socket.is_closed());
    }

    fn send(&self, guild: &str, frame: &Bytes) {
        self.keep(guild, |socket| socket.send_bytes(frame.clone()));
    }

    fn keep(&self, guild: &str, wanted: impl Fn(&Socket) -> bool) {
        let mut listeners = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sockets) = listeners.get_mut(guild) {
            sockets.retain(wanted);
            if sockets.is_empty() {
                listeners.remove(guild);
            }
        }
    }
}

fn frame(op: u8, format: Format, guild: &str, user: &str, ssrc: u32, now: i64, payload: &[u8]) -> Option<Bytes> {
    let mut frame = BytesMut::with_capacity(12 + guild.len() + user.len() + payload.len());
    frame.put_u8(op);
    frame.put_u8(format as u8);
    for id in [guild, user] {
        frame.put_u8(u8::try_from(id.len()).ok()?);
        frame.put_slice(id.as_bytes());
    }
    frame.put_u32(ssrc);
    frame.put_u32(now as u32);
    frame.put_slice(payload);
    Some(frame.freeze())
}

fn send(app: &App, op: u8, format: Format, guild: &str, user: &str, ssrc: u32, payload: &[u8]) {
    match frame(op, format, guild, user, ssrc, js::now_ms(), payload) {
        Some(frame) => app.listeners.send(guild, &frame),
        None => log!("error", "Voice", "Failed to send voice frame: Voice frame id too long."),
    }
}

impl Relay {
    pub fn new(app: &App) -> Option<Self> {
        if !app.enabled("playback.voiceReceive.enabled") {
            return None;
        }
        let wanted = app.setting("playback.voiceReceive.format");
        let format = match js::to_text(wanted).to_lowercase().as_str() {
            "pcm_s16le" => Format::Pcm,
            "opus" => Format::Opus,
            _ => {
                if js::truthy(wanted) {
                    let shown = js::to_text(wanted);
                    log!("warn", "Voice", "Unsupported voiceReceive.format \"{shown}\", using \"opus\".");
                }
                Format::Opus
            }
        };
        Some(Self { format, speakers: HashMap::new() })
    }

    pub fn start(&mut self, app: &App, guild: &str, user: &str, ssrc: u32) {
        if self.speakers.contains_key(&ssrc) {
            return;
        }
        let decoder = (self.format == Format::Pcm).then(|| opus::Decoder::new(RATE, opus::Channels::Stereo));
        let decoder = match decoder {
            Some(Err(reason)) => {
                self.format = Format::Opus;
                log!("warn", "Voice", "PCM decode unavailable ({reason}); sending opus instead.");
                None
            }
            Some(Ok(decoder)) => Some(decoder),
            None => None,
        };
        send(app, START, self.format, guild, user, ssrc, &[]);
        self.speakers.insert(ssrc, Speaker { user: user.to_owned(), format: self.format, decoder });
    }

    pub fn data(&mut self, app: &App, guild: &str, ssrc: u32, packet: &[u8]) {
        let Some(speaker) = self.speakers.get_mut(&ssrc) else { return };
        let Some(decoder) = &mut speaker.decoder else {
            send(app, DATA, speaker.format, guild, &speaker.user, ssrc, packet);
            return;
        };
        let mut samples = vec![0; LONGEST_FRAME];
        match decoder.decode(packet, &mut samples, false) {
            Ok(frames) => {
                let pcm: Vec<u8> =
                    samples[..frames * CHANNELS].iter().flat_map(|sample| sample.to_le_bytes()).collect();
                send(app, DATA, speaker.format, guild, &speaker.user, ssrc, &pcm);
            }
            Err(reason) => {
                log!("warn", "Voice", "Voice stream error: {reason}");
                let user = speaker.user.clone();
                self.stop(app, guild, &user, ssrc);
            }
        }
    }

    pub fn stop(&mut self, app: &App, guild: &str, user: &str, ssrc: u32) {
        let speaker = self.speakers.remove(&ssrc);
        let (user, format) = speaker.map_or((user.to_owned(), self.format), |speaker| (speaker.user, speaker.format));
        if !user.is_empty() {
            send(app, STOP, format, guild, &user, ssrc, &[]);
        }
    }

    pub fn close(&mut self) {
        self.speakers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listeners_who_left_are_forgotten() {
        let listeners = Listeners::default();
        let (staying, _reader) = Socket::pair();
        listeners.add("1", staying);
        listeners.add("1", Socket::pair().0);
        listeners.add("2", Socket::pair().0);
        listeners.forget_closed("1");
        listeners.forget_closed("2");
        let left = listeners.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!((left.len(), left.get("1").map(Vec::len)), (1, Some(1)));
    }

    #[test]
    fn frames_carry_who_spoke() {
        let built = frame(DATA, Format::Pcm, "12", "345", 7, 0x1_0000_0002, b"xy");
        let expected = [&[3, 2, 2][..], b"12", &[3], b"345", &[0, 0, 0, 7, 0, 0, 0, 2], b"xy"].concat();
        assert_eq!(built.as_deref(), Some(expected.as_slice()));
        assert_eq!(frame(STOP, Format::Opus, &"1".repeat(256), "", 0, 0, &[]), None);
    }
}
