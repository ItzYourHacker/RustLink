use std::io::Cursor;

use bytes::Bytes;
use serde_json::{Value, json};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use tokio::sync::mpsc::UnboundedSender;

use super::beats::{Analysis, Branches, Span, Tuning};
use crate::audio::input::Output;
use crate::js;
use crate::streams::Notice;

const HEADER: usize = 7;

pub struct Chances {
    least: f64,
    most: f64,
    step: f64,
}

impl Chances {
    pub fn new(config: &Value) -> Self {
        let number = |name: &str, usual: f64| js::at(config, name).as_f64().unwrap_or(usual);
        Self {
            least: number("minRandomBranchChance", 0.18),
            most: number("maxRandomBranchChance", 0.5),
            step: number("randomBranchChanceDelta", 0.018),
        }
    }
}

struct Frame {
    start: f64,
    end: f64,
    ends_at: usize,
}

pub struct Jukebox {
    beats: Vec<Bytes>,
    branches: Branches,
    pub size: usize,
}

fn header(length: usize, config: &[u8]) -> Option<[u8; HEADER]> {
    let &[first, second, ..] = config else { return None };
    let profile = (first >> 3).saturating_sub(1) & 3;
    let rate = ((first & 7) << 1) | (second >> 7);
    let channels = (second >> 3) & 15;
    let length = u16::try_from(length + HEADER).ok().filter(|length| *length < 1 << 13)?;
    let [high, low] = length.to_be_bytes();
    Some([
        0xff,
        0xf1,
        (profile << 6) | (rate << 2) | ((channels >> 2) & 1),
        ((channels & 3) << 6) | (high >> 3),
        (high << 5) | (low >> 3),
        (low << 5) | 0x1f,
        0xfc,
    ])
}

fn frames_of(file: Vec<u8>) -> Result<(Bytes, Vec<Frame>), String> {
    let failed = |reason: Error| reason.to_string();
    let source = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let probe = symphonia::default::get_probe();
    let mut reader =
        probe.probe(&hint, source, FormatOptions::default(), MetadataOptions::default()).map_err(failed)?;
    let track = reader.default_track(TrackType::Audio).ok_or("no audio track")?;
    let (id, base) = (track.id, track.time_base.ok_or("no time base")?);
    let Some(CodecParameters::Audio(params)) = &track.codec_params else { return Err(String::from("no audio codec")) };
    let config = params.extra_data.clone().ok_or("no audio configuration")?;
    let seconds = |ticks: f64| ticks * f64::from(base.numer.get()) / f64::from(base.denom.get());
    let (mut audio, mut frames) = (Vec::new(), Vec::new());
    while let Some(packet) = reader.next_packet().map_err(failed)? {
        if packet.track_id != id {
            continue;
        }
        audio.extend_from_slice(&header(packet.data.len(), &config).ok_or("unsupported audio")?);
        audio.extend_from_slice(&packet.data);
        let start = packet.pts.get() as f64;
        let end = seconds(start + packet.dur.get() as f64);
        frames.push(Frame { start: seconds(start), end, ends_at: audio.len() });
    }
    Ok((audio.into(), frames))
}

fn cut(beats: &[Span], audio: &Bytes, frames: &[Frame]) -> Vec<Bytes> {
    let last = frames.len() - 1;
    let cut = |beat: &Span| {
        let first = frames.partition_point(|frame| frame.start < beat.start).min(last);
        let end = frames.partition_point(|frame| frame.end < beat.start + beat.duration).min(last).max(first);
        let from = first.checked_sub(1).map_or(0, |before| frames[before].ends_at);
        audio.slice(from..frames[end].ends_at)
    };
    beats.iter().map(cut).collect()
}

struct Walk<'a> {
    jukebox: &'a Jukebox,
    chances: &'a Chances,
    chance: f64,
    turns: Vec<usize>,
}

struct Step {
    beat: usize,
    jumps: Vec<(usize, usize, &'static str)>,
}

impl Walk<'_> {
    fn next(&mut self, beat: usize, luck: f64) -> Step {
        let mut jumps = Vec::new();
        let mut next = beat + 1;
        if next >= self.jukebox.beats.len() {
            jumps.push((beat, 0, "loop"));
            next = 0;
        }
        let branches = &self.jukebox.branches.from[next];
        if branches.is_empty() {
            return Step { beat: next, jumps };
        }
        if next != self.jukebox.branches.last {
            self.chance = (self.chance + self.chances.step).min(self.chances.most);
            if luck >= self.chance {
                return Step { beat: next, jumps };
            }
        }
        self.chance = self.chances.least;
        let turn = &mut self.turns[next];
        let to = branches[*turn];
        *turn = (*turn + 1) % branches.len();
        jumps.push((next, to, "jump"));
        Step { beat: to, jumps }
    }
}

impl Jukebox {
    pub fn new(analysis: &Analysis, tuning: &Tuning, file: Vec<u8>) -> Result<Self, String> {
        let (audio, frames) = frames_of(file)?;
        if frames.is_empty() {
            return Err(String::from("no audio frames"));
        }
        let beats = cut(&analysis.beats, &audio, &frames);
        Ok(Self { beats, branches: analysis.branches(tuning), size: audio.len() })
    }

    pub async fn play(&self, id: &str, chances: &Chances, output: Output, notices: UnboundedSender<Notice>) {
        let mut walk = Walk { jukebox: self, chances, chance: chances.least, turns: vec![0; self.beats.len()] };
        let mut beat = 0;
        while output.give(self.beats[beat].clone()).await {
            let step = walk.next(beat, rand::random());
            for (from, to, kind) in step.jumps {
                let jump = json!({"id": id, "fromBeat": from, "toBeat": to, "type": kind});
                let _ = notices.send(("EternalBoxJumpEvent", "eternalbox", jump));
            }
            beat = step.beat;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_describe_the_frame() {
        assert_eq!(header(100, &[0x12, 0x10]), Some([0xff, 0xf1, 0x50, 0x80, 0x0d, 0x7f, 0xfc]));
        assert_eq!(header(9000, &[0x12, 0x10]), None);
    }

    #[test]
    fn beats_take_every_frame_they_touch() {
        let audio = Bytes::from_static(&[0, 1, 2, 3, 4, 5]);
        let frame = |index: usize| Frame { start: index as f64, end: index as f64 + 1.0, ends_at: index + 1 };
        let frames: Vec<Frame> = (0..6).map(frame).collect();
        let span = |start, duration| Span { start, duration };
        let beats = [span(0.0, 2.0), span(2.0, 1.5), span(9.0, 1.0)];
        assert_eq!(cut(&beats, &audio, &frames), [&[0, 1][..], &[2, 3], &[5]]);
    }

    #[test]
    fn the_last_exit_is_always_taken_in_turn() {
        let branches = Branches { from: vec![vec![], vec![0, 2], vec![]], last: 1 };
        let jukebox = Jukebox { beats: vec![Bytes::new(); 3], branches, size: 0 };
        let chances = Chances { least: 0.1, most: 0.5, step: 0.1 };
        let mut walk = Walk { jukebox: &jukebox, chances: &chances, chance: 0.1, turns: vec![0; 3] };
        let mut go = |beat| {
            let step = walk.next(beat, 0.99);
            (step.beat, step.jumps)
        };
        assert_eq!(go(0), (0, vec![(1, 0, "jump")]));
        assert_eq!(go(0), (2, vec![(1, 2, "jump")]));
        assert_eq!(go(2), (0, vec![(2, 0, "loop")]));
    }
}
