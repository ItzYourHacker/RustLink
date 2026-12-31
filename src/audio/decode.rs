use std::collections::VecDeque;
use std::f32::consts::FRAC_1_SQRT_2;
use std::io::{Cursor, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use rusty_aac::{AacDecoder, parse_adts};
use samplerate::{ConverterType, Samplerate};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use super::demux::{Flv, Packet, WebmOpus};
use super::flac_seek;
use super::input::Feed;
use super::mpegts::TransportStream;
use super::webm_seek;
use super::{CHANNELS, RATE};

const WEBM_BUFFER: usize = 512 * 1024;
const LONGEST_OPUS_FRAME: usize = 5760 * CHANNELS;
const ADTS_HEADER: usize = 7;
const READ: usize = 4096;
const LARGEST_BOX: u64 = 1024 * 1024;
const LARGEST_MP4: u64 = 256 * 1024 * 1024;
const OPUS_WARM_UP: u64 = 3840;
const FULL_SCALE: f32 = 32767.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Opus,
    Aac,
    Mpeg,
    Flac,
    Ogg,
    Wav,
    Flv,
    Alac,
    Pcm,
}

impl Format {
    pub fn of(kind: &str) -> Option<Self> {
        let kind = kind.to_lowercase();
        let has = |names: &[&str]| names.iter().any(|name| kind.contains(name));
        Some(match () {
            () if kind == "pcm" => Self::Pcm,
            () if has(&["alac"]) => Self::Alac,
            () if has(&["opus", "webm", "weba"]) => Self::Opus,
            () if has(&["aac", "mp4", "m4a", "m4v", "mov", "quicktime", "hls", "mpegurl", "fmp4", "mpegts"]) => {
                Self::Aac
            }
            () if has(&["mpeg", "mp3"]) => Self::Mpeg,
            () if has(&["flac"]) => Self::Flac,
            () if has(&["ogg", "vorbis"]) => Self::Ogg,
            () if has(&["wav"]) => Self::Wav,
            () if has(&["flv"]) => Self::Flv,
            () => return None,
        })
    }
}

pub fn unsupported(kind: &str) -> String {
    let supported = [
        "MP3 (audio/mpeg)",
        "AAC (audio/aac, audio/aacp, video/quicktime, mp4, m4a, m4v, mov, hls, mpegurl, fmp4, mpegts)",
        "FLAC (audio/flac)",
        "OGG Vorbis (audio/ogg, audio/vorbis)",
        "WAV (audio/wav)",
        "Opus (webm/opus, ogg/opus, webm, weba)",
        "FLV (video/x-flv, flv)",
    ];
    let list = supported.map(|format| format!("  • {format}")).join("\n");
    format!("Unsupported audio format: '{kind}'.\nSupported formats:\n{list}")
}

pub trait Decode {
    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String>;

    fn drop_until(&mut self, _seconds: f64) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
pub struct Quality(ConverterType);

impl Quality {
    pub fn named(name: &str) -> Self {
        Self(match name {
            "best" => ConverterType::SincBestQuality,
            "medium" => ConverterType::SincMediumQuality,
            "zero order holder" => ConverterType::ZeroOrderHold,
            "linear" => ConverterType::Linear,
            _ => ConverterType::SincFastest,
        })
    }
}

struct Converter {
    quality: Quality,
    resampler: Option<(u32, Samplerate)>,
}

fn to_stereo(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels == CHANNELS {
        return samples.to_vec();
    }
    let mut stereo = Vec::with_capacity(samples.len() / channels.max(1) * CHANNELS);
    for frame in samples.chunks_exact(channels.max(1)) {
        let at = |index: usize| frame.get(index).copied().unwrap_or_default();
        let (left, right) = match channels {
            0 | 1 => (at(0), at(0)),
            3 | 5 => (
                at(0) + at(2) * FRAC_1_SQRT_2 + at(3) * FRAC_1_SQRT_2,
                at(1) + at(2) * FRAC_1_SQRT_2 + at(4) * FRAC_1_SQRT_2,
            ),
            4 => {
                let shared = at(2) * FRAC_1_SQRT_2 + at(3) * FRAC_1_SQRT_2 * 0.5;
                (at(0) + shared, at(1) + shared)
            }
            6 => {
                let shared = at(2) * FRAC_1_SQRT_2 + at(3) * 0.5;
                (at(0) + shared + at(4) * FRAC_1_SQRT_2, at(1) + shared + at(5) * FRAC_1_SQRT_2)
            }
            _ => (at(0), at(1)),
        };
        stereo.extend([left, right]);
    }
    stereo
}

impl Converter {
    fn new(quality: Quality) -> Self {
        Self { quality, resampler: None }
    }

    fn convert(&mut self, samples: &[f32], channels: usize, rate: u32, pcm: &mut Vec<i16>) -> Result<(), String> {
        let mut stereo = to_stereo(samples, channels);
        if rate != RATE {
            if self.resampler.as_ref().is_none_or(|(known, _)| *known != rate) {
                let resampler =
                    Samplerate::new(self.quality.0, rate, RATE, CHANNELS).map_err(|reason| reason.to_string())?;
                self.resampler = Some((rate, resampler));
            }
            if let Some((_, resampler)) = &self.resampler {
                stereo = resampler.process(&stereo).map_err(|reason| reason.to_string())?;
            }
        }
        pcm.extend(stereo.iter().map(|sample| (sample.clamp(-1.0, 1.0) * FULL_SCALE) as i16));
        Ok(())
    }
}

struct Pcm(Feed, Vec<u8>);

impl Decode for Pcm {
    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String> {
        let Some(chunk) = self.0.next_chunk() else { return Ok(false) };
        self.1.extend_from_slice(&chunk?);
        let whole = self.1.len() - self.1.len() % 2;
        pcm.extend(self.1[..whole].as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)));
        self.1.drain(..whole);
        Ok(true)
    }
}

struct Webm {
    feed: Feed,
    demuxer: WebmOpus,
    packets: VecDeque<Packet>,
    decoder: opus::Decoder,
    skipped: u64,
}

impl Webm {
    fn new(feed: Feed) -> Result<Self, String> {
        let demuxer = WebmOpus::new(WEBM_BUFFER);
        Ok(Self { feed, demuxer, packets: VecDeque::new(), decoder: opus_decoder()?, skipped: 0 })
    }

    fn starting_at(mut feed: Feed, seconds: f64) -> Result<Self, String> {
        let landing = webm_seek::land(&mut feed, seconds).map_err(|reason| format!("Seek failed: {reason}"))?;
        let mut webm = Self::new(feed)?;
        webm.demuxer.push(&landing.header, &mut Vec::new());
        webm.skipped = ((seconds - landing.seconds).max(0.0) * f64::from(RATE)) as u64;
        Ok(webm)
    }

    fn decode(&mut self, packet: &[u8], pcm: &mut Vec<i16>) -> Result<(), String> {
        if self.skipped == 0 {
            return decode_opus(&mut self.decoder, packet, pcm);
        }
        let samples = opus::packet::get_nb_samples(packet, RATE).map_err(|reason| reason.to_string())? as u64;
        if self.skipped > samples + OPUS_WARM_UP {
            self.skipped -= samples;
            return Ok(());
        }
        let start = pcm.len();
        decode_opus(&mut self.decoder, packet, pcm)?;
        let early = self.skipped.min(((pcm.len() - start) / CHANNELS) as u64);
        pcm.drain(start..start + early as usize * CHANNELS);
        self.skipped -= early;
        Ok(())
    }
}

fn opus_decoder() -> Result<opus::Decoder, String> {
    opus::Decoder::new(RATE, opus::Channels::Stereo).map_err(|reason| reason.to_string())
}

fn decode_opus(decoder: &mut opus::Decoder, packet: &[u8], pcm: &mut Vec<i16>) -> Result<(), String> {
    let start = pcm.len();
    pcm.resize(start + LONGEST_OPUS_FRAME, 0);
    let frames = decoder.decode(packet, &mut pcm[start..], false).map_err(|reason| reason.to_string());
    pcm.truncate(start + frames.as_ref().map_or(0, |frames| frames * CHANNELS));
    frames.map(|_| ())
}

impl Decode for Webm {
    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String> {
        while self.packets.is_empty() {
            let Some(chunk) = self.feed.next_chunk() else { return Ok(false) };
            let mut found = Vec::new();
            self.demuxer.push(&chunk?, &mut found);
            self.packets.extend(found);
        }
        if let Some(Packet::Audio(packet)) = self.packets.pop_front() {
            self.decode(&packet, pcm)?;
        }
        Ok(true)
    }
}

struct Adts {
    source: Box<dyn Read>,
    pending: Vec<u8>,
    ended: bool,
    decoder: AacDecoder,
    converter: Converter,
}

impl Adts {
    fn new(source: impl Read + 'static, quality: Quality) -> Self {
        let converter = Converter::new(quality);
        Self { source: Box::new(source), pending: Vec::new(), ended: false, decoder: AacDecoder::new(), converter }
    }

    fn frame(&mut self) -> Option<Vec<u8>> {
        while self.pending.len() > ADTS_HEADER {
            let sync = self.pending.windows(2).position(|pair| pair[0] == 0xff && pair[1] & 0xf6 == 0xf0);
            let Some(sync) = sync else {
                self.pending.drain(..self.pending.len() - 1);
                return None;
            };
            self.pending.drain(..sync);
            if self.pending.len() <= ADTS_HEADER {
                return None;
            }
            match parse_adts(&self.pending) {
                Ok(header) if header.frame_length > ADTS_HEADER => {
                    let whole = header.frame_length <= self.pending.len();
                    return whole.then(|| self.pending.drain(..header.frame_length).collect());
                }
                _ => drop(self.pending.drain(..1)),
            }
        }
        None
    }
}

impl Decode for Adts {
    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String> {
        let mut buffer = [0; READ];
        loop {
            if let Some(frame) = self.frame() {
                if let Ok(audio) = self.decoder.decode(&frame, None) {
                    self.converter.convert(&audio.samples, usize::from(audio.channels), audio.sample_rate, pcm)?;
                }
                return Ok(true);
            }
            if self.ended {
                return Ok(false);
            }
            let length = self.source.read(&mut buffer).map_err(|reason| reason.to_string())?;
            self.ended = length == 0;
            self.pending.extend_from_slice(&buffer[..length]);
        }
    }
}

struct TransportReader {
    feed: Feed,
    demuxer: TransportStream,
    audio: Vec<u8>,
    ended: bool,
}

impl TransportReader {
    fn new(feed: Feed) -> Self {
        Self { feed, demuxer: TransportStream::default(), audio: Vec::new(), ended: false }
    }

    fn fill(&mut self) -> std::io::Result<()> {
        match self.feed.next_chunk() {
            Some(Ok(chunk)) => self.demuxer.push(&chunk, &mut self.audio),
            Some(Err(reason)) => return Err(std::io::Error::other(reason)),
            None => {
                self.demuxer.finish(&mut self.audio);
                self.ended = true;
            }
        }
        Ok(())
    }

    fn holds_mp3(&mut self) -> Result<bool, String> {
        loop {
            match self.demuxer.is_mp3() {
                Some(mp3) => return Ok(mp3),
                None if self.ended => return Ok(false),
                None => self.fill().map_err(|reason| reason.to_string())?,
            }
        }
    }
}

impl Read for TransportReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.audio.is_empty() && !self.ended {
            self.fill()?;
        }
        let length = buffer.len().min(self.audio.len());
        buffer[..length].copy_from_slice(&self.audio[..length]);
        self.audio.drain(..length);
        Ok(length)
    }
}

struct FlvStream {
    feed: Feed,
    demuxer: Flv,
    tags: Vec<Bytes>,
    decoder: Option<AacDecoder>,
    converter: Converter,
}

impl Decode for FlvStream {
    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String> {
        const AAC: u8 = 10;
        let Some(chunk) = self.feed.next_chunk() else { return Ok(false) };
        self.demuxer.push(&chunk?, &mut self.tags).map_err(str::to_owned)?;
        for tag in self.tags.drain(..) {
            let (packet, data) = match tag.split_first_chunk::<2>() {
                Some(([kind, packet], data)) if kind >> 4 == AAC => (*packet, data),
                _ => continue,
            };
            if packet == 0 {
                self.decoder = AacDecoder::with_config_bytes(data).ok();
            } else if let Some(Ok(audio)) = self.decoder.as_mut().map(|decoder| decoder.decode(data, None)) {
                self.converter.convert(&audio.samples, usize::from(audio.channels), audio.sample_rate, pcm)?;
            }
        }
        Ok(true)
    }
}

enum Codec {
    Aac(Box<AacDecoder>),
    Opus(opus::Decoder),
    Other(Box<dyn AudioDecoder>),
}

struct Container {
    reader: Box<dyn FormatReader>,
    track: u32,
    codec: Codec,
    converter: Converter,
    end: Option<f64>,
    skipped_until: Option<f64>,
    samples: Vec<f32>,
}

impl Container {
    fn open(
        source: MediaSourceStream<'static>,
        hint: Option<&str>,
        quality: Quality,
        window: Window,
    ) -> Result<Self, String> {
        let mut guess = Hint::new();
        if let Some(hint) = hint {
            guess.with_extension(hint);
        }
        let failed = |reason: Error| match reason {
            Error::IoError(reason) => format!("Symphonia init failed: {reason}"),
            reason => format!("Symphonia init failed: {reason}"),
        };
        let reader = symphonia::default::get_probe()
            .probe(&guess, source, FormatOptions::default(), MetadataOptions::default())
            .map_err(failed)?;
        let track = reader.default_track(TrackType::Audio).ok_or("Symphonia init failed: no audio track")?;
        let id = track.id;
        let Some(CodecParameters::Audio(params)) = &track.codec_params else {
            return Err(String::from("Symphonia init failed: unknown codec"));
        };
        let codec = match params.codec {
            CODEC_ID_AAC => {
                let config = params.extra_data.as_deref().unwrap_or_default();
                Codec::Aac(Box::new(AacDecoder::with_config_bytes(config).map_err(|reason| reason.to_string())?))
            }
            CODEC_ID_OPUS => Codec::Opus(opus_decoder()?),
            _ => {
                let decoder =
                    symphonia::default::get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default());
                Codec::Other(decoder.map_err(failed)?)
            }
        };
        let mut container = Self {
            reader,
            track: id,
            codec,
            converter: Converter::new(quality),
            end: window.end,
            skipped_until: None,
            samples: Vec::new(),
        };
        if window.start > 0.0 {
            container.seek(window.start)?;
        }
        Ok(container)
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let time = Time::try_from_secs_f64(seconds).ok_or("Seek failed: invalid position")?;
        let to = SeekTo::Time { time, track_id: Some(self.track) };
        self.reader.seek(SeekMode::Accurate, to).map_err(|reason| format!("Seek failed: {reason}"))?;
        if let Codec::Other(decoder) = &mut self.codec {
            decoder.reset();
        }
        self.skipped_until = Some(seconds);
        Ok(())
    }
}

impl Container {
    fn time_of(&self, packet: &symphonia::core::packet::Packet) -> Option<f64> {
        let base = self.reader.tracks().iter().find(|track| track.id == self.track).and_then(|track| track.time_base);
        base.and_then(|base| base.calc_time(packet.pts)).map(|time| time.as_secs_f64())
    }
}

impl Decode for Container {
    fn drop_until(&mut self, seconds: f64) -> bool {
        let is_timed = self.reader.tracks().iter().any(|track| track.id == self.track && track.time_base.is_some());
        if is_timed {
            self.skipped_until = Some(seconds);
        }
        is_timed
    }

    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String> {
        let packet = match self.reader.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) | Err(Error::ResetRequired) => return Ok(false),
            Err(Error::IoError(reason)) if reason.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(reason) => return Err(format!("Symphonia decode failed: {reason}")),
        };
        if packet.track_id != self.track {
            return Ok(true);
        }
        let time = self.time_of(&packet);
        if self.skipped_until.zip(time).is_some_and(|(from, time)| from - time > WARM_UP_SECONDS) {
            return Ok(true);
        }
        if self.end.zip(time).is_some_and(|(end, time)| time >= end) {
            return Ok(false);
        }
        let start = pcm.len();
        match &mut self.codec {
            Codec::Aac(decoder) => {
                if let Ok(audio) = decoder.decode(&packet.data, None) {
                    self.converter.convert(&audio.samples, usize::from(audio.channels), audio.sample_rate, pcm)?;
                }
            }
            Codec::Opus(decoder) => decode_opus(decoder, &packet.data, pcm)?,
            Codec::Other(decoder) => match decoder.decode(&packet) {
                Ok(audio) => {
                    let (channels, rate) = (audio.spec().channels().count(), audio.spec().rate());
                    audio.copy_to_vec_interleaved(&mut self.samples);
                    self.converter.convert(&self.samples, channels, rate, pcm)?;
                }
                Err(Error::DecodeError(_)) => {}
                Err(reason) => return Err(format!("Symphonia decode failed: {reason}")),
            },
        }
        if let Some((from, time)) = self.skipped_until.zip(time) {
            let early = ((from - time).max(0.0) * f64::from(RATE)).round() as usize * CHANNELS;
            let early = early.min(pcm.len() - start);
            pcm.drain(start..start + early);
            if start < pcm.len() {
                self.skipped_until = None;
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Copy, Default)]
pub struct Window {
    pub start: f64,
    pub end: Option<f64>,
    pub dropped: f64,
}

fn hint(kind: &str) -> Option<&'static str> {
    let kind = kind.to_lowercase();
    let hints = [
        (&["flac"][..], "flac"),
        (&["mp3", "mpeg"], "mp3"),
        (&["ogg", "vorbis"], "ogg"),
        (&["wav", "wave"], "wav"),
        (&["alac", "mp4", "m4a"], "m4a"),
    ];
    hints.iter().find(|(names, _)| names.iter().any(|name| kind.contains(name))).map(|(_, hint)| *hint)
}

fn arranged_mp4(mut feed: Feed) -> Result<Box<dyn MediaSource>, String> {
    let failed = |reason: std::io::Error| format!("Symphonia init failed: {reason}");
    let mut head = Vec::new();
    loop {
        let start = head.len();
        feed.by_ref().take(8).read_to_end(&mut head).map_err(failed)?;
        let Some((size, name)) = head[start..].split_first_chunk::<4>() else { break };
        let size = u64::from(u32::from_be_bytes(*size));
        match name {
            b"mdat" => {
                feed.take(LARGEST_MP4).read_to_end(&mut head).map_err(failed)?;
                return Ok(Box::new(Cursor::new(head)));
            }
            b"moov" => break,
            _ if (8..LARGEST_BOX).contains(&size) => {
                feed.by_ref().take(size - 8).read_to_end(&mut head).map_err(failed)?;
            }
            _ => break,
        }
    }
    Ok(Box::new(ReadOnlySource::new(Cursor::new(head).chain(feed))))
}

const WARM_UP_SECONDS: f64 = 1.0;

struct Late {
    inner: Box<dyn Decode>,
    dropped: f64,
    starts_ms: Arc<AtomicU64>,
    left: Option<usize>,
}

impl Decode for Late {
    fn next(&mut self, pcm: &mut Vec<i16>) -> Result<bool, String> {
        let start = pcm.len();
        let goes_on = self.inner.next(pcm)?;
        if self.left == Some(0) || pcm.len() == start {
            return Ok(goes_on);
        }
        let left = self.left.unwrap_or_else(|| {
            let starts = self.starts_ms.load(Ordering::Relaxed) as f64 / 1000.0;
            ((self.dropped - starts).max(0.0) * f64::from(RATE)).round() as usize * CHANNELS
        });
        let early = left.min(pcm.len() - start);
        pcm.drain(start..start + early);
        self.left = Some(left - early);
        Ok(goes_on)
    }
}

pub fn open(feed: Feed, kind: &str, quality: Quality, window: Window) -> Result<Box<dyn Decode>, String> {
    if window.dropped <= 0.0 {
        return open_whole(feed, kind, quality, window);
    }
    let starts_ms = feed.starts_ms();
    let mut inner = open_whole(feed, kind, quality, window)?;
    if inner.drop_until(window.dropped - starts_ms.load(Ordering::Relaxed) as f64 / 1000.0) {
        return Ok(inner);
    }
    Ok(Box::new(Late { inner, dropped: window.dropped, starts_ms, left: None }))
}

fn flac_from(mut feed: Feed, quality: Quality, window: Window) -> Result<Box<dyn Decode>, String> {
    let length = feed.length().ok_or("Seek failed: unknown length")?;
    let landing =
        flac_seek::land(&mut feed, length, window.start).map_err(|reason| format!("Seek failed: {reason}"))?;
    let source = ReadOnlySource::new(Cursor::new(landing.start).chain(feed));
    let source = MediaSourceStream::new(Box::new(source), Default::default());
    let mut container = Container::open(source, Some("flac"), quality, Window { start: 0.0, ..window })?;
    container.skipped_until = Some(window.start);
    Ok(Box::new(container))
}

fn open_whole(feed: Feed, kind: &str, quality: Quality, window: Window) -> Result<Box<dyn Decode>, String> {
    let lower = kind.to_lowercase();
    let has = |names: &[&str]| names.iter().any(|name| lower.contains(name));
    let container = |feed: Feed| {
        let is_mp4 = has(&["mp4", "m4a", "m4v", "mov", "quicktime", "alac"]);
        let source: Box<dyn MediaSource> =
            if is_mp4 && !feed.is_seekable() { arranged_mp4(feed)? } else { Box::new(feed) };
        let source = MediaSourceStream::new(source, Default::default());
        Container::open(source, hint(kind), quality, window).map(|container| Box::new(container) as Box<dyn Decode>)
    };
    let webm = has(&["webm", "weba"]);
    if window.start > 0.0 {
        if webm {
            return Ok(Box::new(Webm::starting_at(feed, window.start)?));
        }
        if has(&["flac"]) {
            return flac_from(feed, quality, window);
        }
        return container(feed);
    }
    match Format::of(kind).ok_or_else(|| unsupported(kind))? {
        Format::Pcm => Ok(Box::new(Pcm(feed, Vec::new()))),
        Format::Opus if webm => Ok(Box::new(Webm::new(feed)?)),
        Format::Aac if has(&["mpegts", "video/mp2t"]) => {
            let mut reader = TransportReader::new(feed);
            if !reader.holds_mp3()? {
                return Ok(Box::new(Adts::new(reader, quality)));
            }
            let source = MediaSourceStream::new(Box::new(ReadOnlySource::new(reader)), Default::default());
            Ok(Box::new(Container::open(source, Some("mp3"), quality, window)?))
        }
        Format::Aac if !has(&["mp4", "m4a", "m4v", "mov", "quicktime", "hls", "mpegurl"]) => {
            Ok(Box::new(Adts::new(feed, quality)))
        }
        Format::Flv => Ok(Box::new(FlvStream {
            feed,
            demuxer: Flv::default(),
            tags: Vec::new(),
            decoder: None,
            converter: Converter::new(quality),
        })),
        _ => container(feed),
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use futures_util::future::BoxFuture;
    use tokio::runtime::Handle;
    use tokio::sync::mpsc::Receiver;

    use super::*;
    use crate::audio::input::{Chunk, Reopen, pipe, queue};

    #[test]
    fn formats_are_recognised_like_the_original() {
        assert_eq!(Format::of("webm/opus"), Some(Format::Opus));
        assert_eq!(Format::of("audio/mpegurl"), Some(Format::Aac));
        assert_eq!(Format::of("audio/mpeg"), Some(Format::Mpeg));
        assert_eq!(Format::of("mpegts"), Some(Format::Aac));
        assert_eq!(Format::of("fmp4"), Some(Format::Aac));
        assert_eq!(Format::of("arbitrary"), None);
    }

    struct File(&'static [u8]);

    impl Reopen for File {
        fn open(&self, offset: u64) -> BoxFuture<'_, Result<Receiver<Chunk>, String>> {
            async move {
                let (output, receiver) = queue(0);
                let rest = Bytes::from_static(&self.0[offset as usize..]);
                tokio::spawn(async move { output.give(rest).await });
                Ok(receiver)
            }
            .boxed()
        }
    }

    async fn heard(ranges: bool, window: Window) -> Result<Vec<i16>, String> {
        const SONG: &[u8] = include_bytes!("../../tests/seek.flac");
        let first = File(SONG).open(0).await?;
        let feed = if ranges {
            Feed::seekable(Arc::new(File(SONG)), first, SONG.len() as u64, Handle::current())
        } else {
            let (output, feed) = pipe(Handle::current());
            tokio::spawn(async move { output.give(Bytes::from_static(SONG)).await });
            feed
        };
        let work = move || {
            let mut decoder = open(feed, "flac", Quality::named("fastest"), window)?;
            let mut pcm = Vec::new();
            while decoder.next(&mut pcm)? {}
            Ok(pcm)
        };
        tokio::task::spawn_blocking(work).await.map_err(|reason| reason.to_string())?
    }

    #[tokio::test]
    async fn a_flac_jump_continues_with_the_same_samples() -> Result<(), String> {
        let whole = heard(true, Window::default()).await?;
        assert_eq!(whole.len(), 9 * RATE as usize * CHANNELS);
        for seconds in [0.01, 1.0, 4.321, 8.9] {
            let from = (seconds * f64::from(RATE)).round() as usize * CHANNELS;
            let jumped = heard(true, Window { start: seconds, ..Window::default() }).await?;
            let dropped = heard(false, Window { dropped: seconds, ..Window::default() }).await?;
            assert!(jumped == whole[from..], "{seconds} {} {}", jumped.len(), whole.len() - from);
            assert!(dropped == whole[from..], "{seconds}");
        }
        let until = heard(true, Window { start: 2.0, end: Some(3.0), dropped: 0.0 }).await?;
        assert!(until.len().abs_diff(RATE as usize * CHANNELS) < 10_000);
        assert!(heard(true, Window { start: 9.5, ..Window::default() }).await.is_err());
        Ok(())
    }

    #[test]
    fn surround_sound_is_folded_to_stereo() {
        let half = FRAC_1_SQRT_2;
        assert_eq!(to_stereo(&[0.5], 1), [0.5, 0.5]);
        assert_eq!(to_stereo(&[0.1, 0.2, 0.3], 3), [0.1 + 0.3 * half, 0.2 + 0.3 * half]);
        assert_eq!(to_stereo(&[0.1, 0.2, 0.0, 0.4, 0.0, 0.0], 6), [0.1 + 0.2, 0.2 + 0.2]);
    }
}
