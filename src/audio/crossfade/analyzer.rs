use std::collections::VecDeque;
use std::f64::consts::PI;
use std::fmt;

use crate::audio::{CHANNELS, RATE};
use crate::js;

const FRAME_MS: f64 = 20.0;
const FRAME: usize = 960 * CHANNELS;
const STRIDE: usize = 4 * CHANNELS;
const FULL: f64 = 32768.0;
const HISTORY: usize = 1000;
const FRAMES_PER_SECOND: f64 = 1000.0 / FRAME_MS;
const SLOWEST_BPM: f64 = 60.0;
const FASTEST_BPM: f64 = 200.0;
const LEAST_ONSETS: usize = 200;
const ESTIMATE_EVERY: u32 = 50;
const ANALYSIS_RATE: f64 = RATE as f64 / 4.0;
const LOW_HZ: f64 = 150.0;
const BODY_HZ: f64 = 2500.0;
const MIDDLE_C_HZ: f64 = 261.63;
const NOTE_WIDTH: f64 = 16.0;

const NOTES: [&str; 12] = ["C", "Db", "D", "Eb", "E", "F", "Gb", "G", "Ab", "A", "Bb", "B"];
const MAJOR_WHEEL: [u8; 12] = [8, 3, 10, 5, 12, 7, 2, 9, 4, 11, 6, 1];
const MINOR_WHEEL: [u8; 12] = [5, 12, 7, 2, 9, 4, 11, 6, 1, 8, 3, 10];
const MAJOR: [f64; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
const MINOR: [f64; 12] = [6.33, 2.68, 3.52, 5.38, 2.6, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    root: usize,
    minor: bool,
}

impl Key {
    pub fn wheel(self) -> (u8, bool) {
        let wheel = if self.minor { MINOR_WHEEL } else { MAJOR_WHEEL };
        (wheel[self.root], self.minor)
    }

    #[cfg(test)]
    pub fn on_wheel(place: &str) -> Option<Self> {
        let keys = (0..12).flat_map(|root| [false, true].map(|minor| Self { root, minor }));
        keys.into_iter().find(|key| key.to_string().ends_with(&format!("({place})")))
    }
}

impl fmt::Display for Key {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        let (scale, letter) = if self.minor { ("Minor", 'A') } else { ("Major", 'B') };
        write!(out, "{} {scale} ({}{letter})", NOTES[self.root], self.wheel().0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tempo {
    pub bpm: f64,
    pub confidence: f64,
    pub phase: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Profile {
    pub tempo: Option<Tempo>,
    pub energy: f64,
    pub fading_out: f64,
    pub impact: f64,
    pub low: f64,
    pub high: f64,
    pub duration: f64,
    pub vocals: f64,
    pub loudness: f64,
    pub key: Option<Key>,
    pub key_confidence: f64,
    pub brightness: f64,
}

impl Profile {
    pub fn bpm(&self) -> Option<f64> {
        self.tempo.map(|tempo| tempo.bpm).filter(|bpm| *bpm > 0.0)
    }

    pub fn confidence(&self) -> f64 {
        self.tempo.map_or(0.0, |tempo| tempo.confidence)
    }
}

pub fn hundredths(value: f64) -> f64 {
    js::round(value * 100.0) / 100.0
}

pub fn low_pass(hertz: f64, rate: f64) -> f64 {
    (-2.0 * PI * hertz / rate).exp()
}

#[derive(Clone, Copy, Default)]
struct Note {
    gain: f64,
    decay: f64,
    before: [f64; 2],
    power: f32,
}

#[derive(Clone, Copy, Default)]
struct Bands {
    low: f64,
    mid: f64,
    high: f64,
}

pub struct Analyzer {
    pending: Vec<i16>,
    onsets: VecDeque<f64>,
    previous: f64,
    energy: f64,
    section: f64,
    reference: f64,
    impact: f64,
    bands: Bands,
    vocals: f64,
    weighted: f64,
    low: [f64; 2],
    body: [f64; 2],
    low_alpha: f64,
    body_alpha: f64,
    frames: u32,
    since_estimate: u32,
    tempo: Option<Tempo>,
    key: Option<(Key, f64)>,
    notes: [Note; 12],
}

impl Default for Analyzer {
    fn default() -> Self {
        let notes = std::array::from_fn(|index| {
            let angle = 2.0 * PI * MIDDLE_C_HZ * 2_f64.powf(index as f64 / 12.0) / ANALYSIS_RATE;
            let alpha = angle.sin() / (2.0 * NOTE_WIDTH);
            Note { gain: alpha / (1.0 + alpha), decay: (1.0 - alpha) / (1.0 + alpha), ..Note::default() }
        });
        Self {
            pending: Vec::with_capacity(FRAME),
            onsets: VecDeque::with_capacity(HISTORY + 1),
            previous: 0.0,
            energy: 0.0,
            section: 0.0,
            reference: 0.0,
            impact: 0.0,
            bands: Bands::default(),
            vocals: 0.0,
            weighted: 0.0,
            low: [0.0; 2],
            body: [0.0; 2],
            low_alpha: low_pass(LOW_HZ, ANALYSIS_RATE),
            body_alpha: low_pass(BODY_HZ, ANALYSIS_RATE),
            frames: 0,
            since_estimate: 0,
            tempo: None,
            key: None,
            notes,
        }
    }
}

impl Analyzer {
    pub fn push(&mut self, mut samples: &[i16]) {
        if !self.pending.is_empty() {
            let needed = (FRAME - self.pending.len()).min(samples.len());
            self.pending.extend_from_slice(&samples[..needed]);
            samples = &samples[needed..];
            if self.pending.len() == FRAME {
                let frame = std::mem::take(&mut self.pending);
                self.frame(&frame);
            }
        }
        let (frames, rest) = samples.as_chunks::<FRAME>();
        for frame in frames {
            self.frame(frame);
        }
        self.pending.extend_from_slice(rest);
    }

    fn frame(&mut self, frame: &[i16]) {
        let (mut sum, mut bands) = (0.0, Bands::default());
        let steps = (frame.len() / STRIDE) as f64;
        for step in frame.as_chunks::<STRIDE>().0 {
            let pair = [f64::from(step[0]), f64::from(step[1])];
            let mono = (pair[0] + pair[1]) * 0.5;
            sum += mono * mono;
            for (side, sample) in pair.into_iter().enumerate() {
                self.low[side] = sample + self.low_alpha * (self.low[side] - sample);
                self.body[side] = sample + self.body_alpha * (self.body[side] - sample);
                bands.low += self.low[side].powi(2) * 0.5;
                bands.mid += (self.body[side] - self.low[side]).powi(2) * 0.5;
                bands.high += (sample - self.body[side]).powi(2) * 0.5;
            }
            let input = mono / FULL;
            for note in &mut self.notes {
                let heard = note.gain * input - note.gain * note.before[1];
                note.before = [input, note.before[0]];
                note.power = (f64::from(note.power) + heard * heard) as f32;
            }
        }
        let level = |sum: f64| (sum / steps).sqrt() / FULL;
        let (loud, low, mid, high) = (level(sum), level(bands.low), level(bands.mid), level(bands.high));
        let onset = (loud - self.previous).max(0.0);
        self.previous = loud;
        let first = self.frames == 0;
        let glide = |old: f64, new: f64, keep: f64| if first { new } else { old * keep + new * (1.0 - keep) };
        self.energy = glide(self.energy, loud, 0.92);
        self.section = glide(self.section, loud, 0.99);
        self.bands = Bands {
            low: glide(self.bands.low, low, 0.92),
            mid: glide(self.bands.mid, mid, 0.92),
            high: glide(self.bands.high, high, 0.92),
        };
        let frames = f64::from(self.frames);
        self.reference = if self.frames < 250 {
            (self.reference * frames + loud) / (frames + 1.0)
        } else {
            self.reference * 0.999 + loud * 0.001
        };
        self.impact = (onset / (self.reference * 0.25).max(0.006)).max(self.impact * 0.5);
        let sung = mid / (low + mid + high).max(0.001) > 0.46 && mid > 0.02;
        self.vocals = if sung { (self.vocals * 0.85 + 0.15).min(1.0) } else { self.vocals * 0.98 };
        self.weighted += (bands.mid * 1.4 + bands.high * 1.1 + bands.low * 0.5) / (steps * FULL * FULL);
        self.onsets.push_back(onset);
        if self.onsets.len() > HISTORY {
            self.onsets.pop_front();
        }
        self.frames += 1;
        self.since_estimate += 1;
    }

    pub fn profile(&mut self) -> Profile {
        if self.onsets.len() >= LEAST_ONSETS && (self.tempo.is_none() || self.since_estimate >= ESTIMATE_EVERY) {
            self.tempo = tempo_of(&self.onsets);
            self.key = self.find_key();
            self.since_estimate = 0;
        }
        let frames = f64::from(self.frames);
        let weighted = if self.frames > 0 { self.weighted / frames } else { self.energy * self.energy };
        let loudness = -0.691 + 10.0 * weighted.max(1e-9).log10();
        let Bands { low, mid, high } = self.bands;
        let brightness = if low + mid + high > 0.001 { high / (low + mid).max(0.001) } else { 0.25 };
        Profile {
            tempo: self.tempo,
            energy: self.energy,
            fading_out: ((self.reference - self.section) / (self.reference * 0.35).max(0.006)).clamp(0.0, 1.0),
            impact: self.impact,
            low,
            high,
            duration: frames * FRAME_MS,
            vocals: hundredths(self.vocals),
            loudness: (js::round(loudness * 10.0) / 10.0).clamp(-70.0, 0.0),
            key: self.key.map(|(key, _)| key),
            key_confidence: self.key.map_or(0.0, |(_, confidence)| confidence),
            brightness: hundredths(brightness),
        }
    }

    pub fn final_profile(&mut self) -> Profile {
        self.tempo = None;
        self.profile()
    }

    fn find_key(&self) -> Option<(Key, f64)> {
        let total: f64 = self.notes.iter().map(|note| f64::from(note.power)).sum();
        if self.frames < 100 || total < 1e-6 {
            return None;
        }
        let chroma = self.notes.map(|note| (f64::from(note.power) / total) as f32);
        let mut best = (Key { root: 0, minor: false }, -1.0);
        let mut second = -1.0;
        for root in 0..12 {
            for (minor, shape) in [(false, MAJOR), (true, MINOR)] {
                let score: f64 =
                    shape.iter().enumerate().map(|(step, weight)| f64::from(chroma[(root + step) % 12]) * weight).sum();
                if score > best.1 {
                    second = best.1;
                    best = (Key { root, minor }, score);
                } else if score > second {
                    second = score;
                }
            }
        }
        let separation = ((best.1 - second.max(0.0)) / best.1.max(1e-6)).max(0.0);
        Some((best.0, hundredths((separation * 3.5).clamp(0.0, 1.0))))
    }
}

fn normalized(onsets: &VecDeque<f64>) -> Vec<f32> {
    const WINDOW: usize = 10;
    let mut rolling = 0.0;
    let mut out = Vec::with_capacity(onsets.len());
    for (index, onset) in onsets.iter().enumerate() {
        if index > 0 {
            rolling += onsets[index - 1];
        }
        if index > WINDOW {
            rolling -= onsets[index - WINDOW - 1];
        }
        let mean = if index > 0 { rolling / index.min(WINDOW) as f64 } else { 0.0 };
        out.push((onset - mean).max(0.0) as f32);
    }
    out
}

fn correlation(onsets: &[f32], lag: usize) -> f64 {
    let (mut product, mut left_power, mut right_power) = (0.0, 0.0, 0.0);
    for (left, right) in onsets[lag..].iter().zip(onsets) {
        let (left, right) = (f64::from(*left), f64::from(*right));
        product += left * right;
        left_power += left * left;
        right_power += right * right;
    }
    let power = (left_power * right_power).sqrt();
    if power > 1e-12 { product / power } else { 0.0 }
}

fn tempo_of(onsets: &VecDeque<f64>) -> Option<Tempo> {
    let onsets = normalized(onsets);
    let lag_of = |bpm: f64| js::round(FRAMES_PER_SECOND * 60.0 / bpm) as usize;
    let bpm_of = |lag: f64| FRAMES_PER_SECOND * 60.0 / lag;
    let least = lag_of(FASTEST_BPM).max(1);
    let most = lag_of(SLOWEST_BPM).min(onsets.len().saturating_sub(2));
    if most <= least {
        return None;
    }
    let lags = least..=most;
    let mut mean = 0.0;
    let mut found = vec![0_f32; most + 1];
    for lag in lags.clone() {
        let value = correlation(&onsets, lag);
        found[lag] = value as f32;
        mean += value;
    }
    mean /= lags.clone().count() as f64;
    let at = |lag: usize| found.get(lag).copied().map_or(0.0, f64::from);
    let (mut best, mut score) = (least, -1.0);
    for lag in lags.clone() {
        let usual = (-((bpm_of(lag as f64) - 118.0) / 75.0).powi(2)).exp();
        let value = at(lag) + 0.42 * at(lag * 2) + 0.08 * usual;
        if value > score {
            (best, score) = (lag, value);
        }
    }
    let mut metrical = -1.0;
    let mut chosen = best;
    for ratio in [0.5, 1.0, 2.0] {
        let lag = js::round(best as f64 * ratio) as usize;
        if !lags.contains(&lag) {
            continue;
        }
        let octaves = (bpm_of(lag as f64) / 120.0).log2() / 0.7;
        let value = at(lag) * (-0.5 * octaves * octaves).exp();
        if value > metrical {
            (metrical, chosen) = (value, lag);
        }
    }
    let mut lag = chosen as f64;
    if chosen > least && chosen < most {
        let (left, center, right) = (at(chosen - 1), at(chosen), at(chosen + 1));
        let curve = left - 2.0 * center + right;
        if curve.abs() > 1e-9 {
            lag += (0.5 * (left - right) / curve).clamp(-0.5, 0.5);
        }
    }
    if score < 0.08 {
        return None;
    }
    let second = lags.filter(|lag| lag.abs_diff(chosen) > 2).map(at).fold(-1.0, f64::max);
    let separation = ((score - mean.max(second)) / score.max(1e-6)).max(0.0);
    Some(Tempo {
        bpm: js::round(bpm_of(lag) * 10.0) / 10.0,
        confidence: (score * 0.72 + separation * 0.28).clamp(0.0, 1.0),
        phase: phase_of(&onsets, lag),
    })
}

fn phase_of(onsets: &[f32], lag: f64) -> f64 {
    let (mut best, mut most) = (0, -1.0);
    for phase in 0..lag.ceil() as usize {
        let (mut score, mut weight, mut index) = (0.0, 0.35, phase as f64);
        while index < onsets.len() as f64 {
            if index.fract() == 0.0 {
                score += f64::from(onsets[index as usize]) * weight;
            }
            weight = f64::min(1.0, weight + 0.08);
            index += lag;
        }
        if score > most {
            (best, most) = (phase, score);
        }
    }
    (onsets.len() as f64 - 1.0 - best as f64).rem_euclid(lag) / lag
}
