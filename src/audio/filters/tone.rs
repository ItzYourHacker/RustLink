use std::f64::consts::{FRAC_1_SQRT_2, PI};

use serde_json::Value;

use super::dsp::{SAMPLE_RATE, clamp16};
use super::settings::{coalesce, number};

#[derive(Clone, Copy)]
struct Section {
    b: [f64; 3],
    a: [f64; 2],
}

const THROUGH: Section = Section { b: [1.0, 0.0, 0.0], a: [0.0, 0.0] };

fn angle(frequency: f64) -> (f64, f64) {
    let omega = (2.0 * PI * frequency) / SAMPLE_RATE;
    (libm::cos(omega), libm::sin(omega))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Band {
    Low,
    High,
}

pub struct Pass {
    band: Band,
    state: [[f64; 2]; 2],
    section: Section,
    pub level: f64,
}

impl Pass {
    pub fn new(band: Band) -> Self {
        Self { band, state: [[0.0; 2]; 2], section: THROUGH, level: 0.0 }
    }

    pub fn target(&self, settings: &Value) -> f64 {
        let smoothing = coalesce(settings, "smoothing", 0.0);
        if smoothing <= 1.0 {
            return 0.0;
        }
        match self.band {
            Band::Low => libm::log10(smoothing),
            Band::High => (0.5 * libm::log10(smoothing) / libm::log10(1000.0)).min(0.5),
        }
    }

    pub fn set(&mut self, level: f64) {
        self.level = level;
        self.compute(level);
    }

    fn compute(&mut self, level: f64) {
        if level <= 0.001 {
            self.section = THROUGH;
            return;
        }
        let cutoff = match self.band {
            Band::Low => (20000.0 / libm::pow(10.0, level)).clamp(200.0, 23000.0),
            Band::High => ((-SAMPLE_RATE / (2.0 * PI)) * libm::log(1.0 - level.min(0.499))).clamp(20.0, 23000.0),
        };
        let (cos, sin) = angle(cutoff);
        let alpha = sin / (2.0 * FRAC_1_SQRT_2);
        let inverse = 1.0 / (1.0 + alpha);
        let (first, middle) = match self.band {
            Band::Low => ((1.0 - cos) * 0.5 * inverse, (1.0 - cos) * inverse),
            Band::High => ((1.0 + cos) * 0.5 * inverse, -(1.0 + cos) * inverse),
        };
        self.section = Section { b: [first, middle, first], a: [-2.0 * cos * inverse, (1.0 - alpha) * inverse] };
    }

    fn block(&mut self, samples: &mut [i16]) {
        let Section { b, a } = self.section;
        for frame in samples.as_chunks_mut::<2>().0 {
            for (sample, state) in frame.iter_mut().zip(&mut self.state) {
                let input = f64::from(*sample);
                let output = b[0] * input + state[0];
                state[0] = b[1] * input - a[0] * output + state[1];
                state[1] = b[2] * input - a[1] * output;
                *sample = clamp16(output);
            }
        }
    }

    pub fn process(&mut self, samples: &mut [i16], start: f64) {
        let end = self.level;
        if start <= 0.001 && end <= 0.001 {
            self.state = [[0.0; 2]; 2];
            return;
        }
        let total = samples.len() / 2;
        if (end - start).abs() <= 0.0001 {
            self.compute(end);
            self.block(samples);
            return;
        }
        let mut offset = 0;
        for chunk in samples.chunks_mut(128) {
            let frames = chunk.len() / 2;
            let progress = (offset as f64 + frames as f64 * 0.5) / total as f64;
            self.compute(start + (end - start) * progress);
            self.block(chunk);
            offset += frames;
        }
    }

    pub fn flush(&mut self) {
        self.state = [[0.0; 2]; 2];
        self.level = 0.0;
    }
}

const BANDS: [f64; 15] =
    [25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1000.0, 1600.0, 2500.0, 4000.0, 6300.0, 10000.0, 16000.0];

#[derive(Clone, Copy, Default)]
struct History {
    x: [f64; 2],
    y: [f64; 2],
}

pub struct Equalizer {
    gains: [f64; 15],
    sections: [Section; 15],
    history: [[History; 15]; 2],
    active: Vec<usize>,
}

impl Default for Equalizer {
    fn default() -> Self {
        let sections = BANDS.map(|frequency| {
            let (cos, sin) = angle(frequency);
            let alpha = sin / 2.0;
            let a0 = 1.0 + alpha;
            Section { b: [alpha / a0, 0.0, -alpha / a0], a: [(-2.0 * cos) / a0, (1.0 - alpha) / a0] }
        });
        Self { gains: [1.0; 15], sections, history: [[History::default(); 15]; 2], active: Vec::new() }
    }
}

impl Equalizer {
    pub fn mapped(settings: &Value) -> (Value, [Option<f64>; 15]) {
        let mut raw = serde_json::Map::new();
        if let Some(transition) = settings.get("transition") {
            raw.insert(String::from("transition"), transition.clone());
        }
        let mut values = [None; 15];
        for band in settings.get("bands").and_then(Value::as_array).into_iter().flatten() {
            let Some(index) = number(band, "band").filter(|index| index.fract() == 0.0) else { continue };
            let Some(value) = (index >= 0.0).then(|| values.get_mut(index as usize)).flatten() else { continue };
            *value = Some(number(band, "gain").map_or(f64::NAN, |gain| (gain + 1.0).clamp(0.0, 2.0)));
        }
        (Value::Object(raw), values)
    }

    pub fn set(&mut self, gains: &[f64]) {
        for (slot, gain) in self.gains.iter_mut().zip(gains) {
            *slot = *gain;
        }
        self.active.clear();
        for (index, (frequency, gain)) in BANDS.iter().zip(self.gains).enumerate() {
            if (gain - 1.0).abs() <= 0.001 {
                continue;
            }
            self.active.push(index);
            let (cos, sin) = angle(*frequency);
            let alpha = sin / 2.0;
            let amplitude = gain.sqrt();
            let a0 = 1.0 + alpha / amplitude;
            self.sections[index] = Section {
                b: [(1.0 + alpha * amplitude) / a0, (-2.0 * cos) / a0, (1.0 - alpha * amplitude) / a0],
                a: [(-2.0 * cos) / a0, (1.0 - alpha / amplitude) / a0],
            };
        }
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if self.active.is_empty() {
            return;
        }
        for frame in samples.as_chunks_mut::<2>().0 {
            for (sample, history) in frame.iter_mut().zip(&mut self.history) {
                let mut value = f64::from(*sample);
                for &index in &self.active {
                    let Section { b, a } = self.sections[index];
                    let past = &mut history[index];
                    let output =
                        b[0] * value + b[1] * past.x[0] + b[2] * past.x[1] - a[0] * past.y[0] - a[1] * past.y[1];
                    past.x = [value, past.x[0]];
                    past.y = [output, past.y[0]];
                    value = output;
                }
                *sample = clamp16(value);
            }
        }
    }

    pub fn flush(&mut self) {
        self.history = [[History::default(); 15]; 2];
    }
}

const MAX_OUTPUT: f64 = 0.98;

pub struct Karaoke {
    level: f64,
    mono: f64,
    target_level: f64,
    target_mono: f64,
    band: f64,
    width: f64,
    low: Section,
    high: Section,
    past: [[History; 2]; 2],
    previous_gain: f64,
}

impl Default for Karaoke {
    fn default() -> Self {
        Self {
            level: 0.0,
            mono: 0.0,
            target_level: 0.0,
            target_mono: 0.0,
            band: 0.0,
            width: 0.0,
            low: THROUGH,
            high: THROUGH,
            past: [[History::default(); 2]; 2],
            previous_gain: MAX_OUTPUT,
        }
    }
}

fn step(section: Section, past: &mut History, input: f64) -> f64 {
    let Section { b, a } = section;
    let output = b[0] * input + b[1] * past.x[0] + b[2] * past.x[1] - a[0] * past.y[0] - a[1] * past.y[1];
    past.x = [input, past.x[0]];
    past.y = [output, past.y[0]];
    output
}

impl Karaoke {
    pub fn configure(&mut self, settings: &Value) {
        self.target_level = coalesce(settings, "level", 1.0);
        self.target_mono = coalesce(settings, "monoLevel", 1.0);
        self.band = coalesce(settings, "filterBand", 220.0);
        self.width = coalesce(settings, "filterWidth", 100.0);
        if self.band == 0.0 || self.width == 0.0 {
            self.low = THROUGH;
            self.high = THROUGH;
            return;
        }
        let frequency = self.band.clamp(1.0, SAMPLE_RATE * 0.49);
        let quality = (frequency / self.width.max(1e-6)).max(1e-4);
        let (cos, sin) = angle(frequency);
        let alpha = sin / (2.0 * quality);
        let inverse = 1.0 / (1.0 + alpha);
        let a = [-2.0 * cos * inverse, (1.0 - alpha) * inverse];
        let low = (1.0 - cos) * 0.5 * inverse;
        self.low = Section { b: [low, (1.0 - cos) * inverse, low], a };
        let high = (1.0 + cos) * 0.5 * inverse;
        self.high = Section { b: [high, -(1.0 + cos) * inverse, high], a };
    }

    pub fn apply(&mut self) {
        self.level = self.target_level.clamp(0.0, 1.0);
        self.mono = self.target_mono.clamp(0.0, 1.0);
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let frames = samples.len() / 2;
        if (self.level == 0.0 && self.mono == 0.0) || frames == 0 {
            return;
        }
        let filtered = self.level != 0.0 && self.band != 0.0 && self.width != 0.0;
        let mut output = Vec::with_capacity(frames);
        let (mut original, mut processed) = (0.0, 0.0);
        for frame in samples.as_chunks::<2>().0 {
            let mut left = f64::from(frame[0]) * (1.0 / 32768.0);
            let mut right = f64::from(frame[1]) * (1.0 / 32768.0);
            original += left * left + right * right;
            if self.mono != 0.0 {
                let removed = (left + right) * 0.5 * self.mono * alpha;
                left -= removed;
                right -= removed;
            }
            if filtered {
                let [low_left, low_right] = &mut self.past[0];
                let lows = [step(self.low, low_left, left), step(self.low, low_right, right)];
                let [high_left, high_right] = &mut self.past[1];
                let highs = [step(self.high, high_left, left), step(self.high, high_right, right)];
                let cancelled = highs[0] - highs[1];
                left = lows[0] + (highs[0] + (cancelled * self.level - highs[0]) * alpha);
                right = lows[1] + (highs[1] + (cancelled * self.level - highs[1]) * alpha);
            }
            output.push([left as f32, right as f32]);
            processed += left * left + right * right;
        }
        let count = (frames * 2) as f64;
        original /= count;
        processed /= count;
        let gain =
            if processed > 1e-15 { (original.max(1e-12) / processed).sqrt().min(MAX_OUTPUT) } else { MAX_OUTPUT };
        let previous = if self.previous_gain != 0.0 { self.previous_gain } else { MAX_OUTPUT };
        let smoothing = if gain > previous { 0.06 } else { 0.3 };
        let target = previous + (gain - previous) * smoothing;
        let mut current = previous;
        let increment = (target - previous) / frames as f64;
        for (frame, [left, right]) in samples.as_chunks_mut::<2>().0.iter_mut().zip(output) {
            current += increment;
            let mut left = f64::from(left) * current;
            let mut right = f64::from(right) * current;
            let peak = left.abs().max(right.abs());
            if peak > 0.9999 {
                left *= 0.9999 / peak;
                right *= 0.9999 / peak;
            }
            frame[0] = clamp16(left * 32768.0);
            frame[1] = clamp16(right * 32768.0);
        }
        self.previous_gain = target;
    }

    pub fn flush(&mut self) {
        self.past = [[History::default(); 2]; 2];
        self.previous_gain = MAX_OUTPUT;
    }
}

#[derive(Default)]
pub struct Distortion {
    sin: [f64; 2],
    cos: [f64; 2],
    tan: [f64; 2],
    linear: [f64; 2],
}

impl Distortion {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let pair = |offset: &str, scale: &str| [coalesce(settings, offset, 0.0), coalesce(settings, scale, 1.0)];
        self.sin = pair("sinOffset", "sinScale");
        self.cos = pair("cosOffset", "cosScale");
        self.tan = pair("tanOffset", "tanScale");
        self.linear = pair("offset", "scale");
        [self.sin, self.cos, self.tan, self.linear].iter().any(|pair| *pair != [0.0, 1.0])
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        for sample in samples {
            let input = f64::from(*sample) / 32768.0;
            let processed = libm::sin(input * self.sin[1] + self.sin[0])
                + libm::cos(input * self.cos[1] + self.cos[0])
                + libm::tan(input * self.tan[1] + self.tan[0])
                + (input * self.linear[1] + self.linear[0]);
            let processed = processed.clamp(-1.0, 1.0);
            *sample = clamp16((input + alpha * (processed - input)) * 32768.0);
        }
    }
}

pub struct ChannelMix {
    mix: [f64; 4],
}

pub const CHANNEL_NAMES: [&str; 4] = ["leftToLeft", "leftToRight", "rightToLeft", "rightToRight"];
pub const CHANNEL_DEFAULTS: [f64; 4] = [1.0, 0.0, 0.0, 1.0];

impl Default for ChannelMix {
    fn default() -> Self {
        Self { mix: CHANNEL_DEFAULTS }
    }
}

impl ChannelMix {
    pub fn set(&mut self, values: &[f64]) {
        for (slot, value) in self.mix.iter_mut().zip(values) {
            *slot = value.clamp(0.0, 1.0);
        }
    }

    pub fn is_active(&self) -> bool {
        self.mix.iter().zip(CHANNEL_DEFAULTS).any(|(value, default)| (value - default).abs() > 0.001)
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        let [left_left, left_right, right_left, right_right] = self.mix;
        if left_left >= 0.999 && left_right <= 0.001 && right_left <= 0.001 && right_right >= 0.999 {
            return;
        }
        for frame in samples.as_chunks_mut::<2>().0 {
            let (left, right) = (f64::from(frame[0]), f64::from(frame[1]));
            frame[0] = clamp16(left * left_left + right * right_left);
            frame[1] = clamp16(left * left_right + right * right_right);
        }
    }
}

#[derive(Default)]
pub struct Compressor {
    threshold: f64,
    ratio: f64,
    attack: f64,
    release: f64,
    makeup: f64,
    envelope: f64,
}

fn gain_of(decibels: f64) -> f64 {
    libm::pow(10.0, decibels / 20.0)
}

impl Compressor {
    pub fn configure(&mut self, settings: &Value) {
        self.threshold = coalesce(settings, "threshold", -24.0);
        self.ratio = coalesce(settings, "ratio", 4.0).max(1.0);
        self.attack = coalesce(settings, "attack", 0.01).max(0.001);
        self.release = coalesce(settings, "release", 0.1).max(0.01);
        self.makeup = coalesce(settings, "makeupGain", 0.0);
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let attack = libm::exp(-1.0 / (self.attack * 44100.0));
        let release = libm::exp(-1.0 / (self.release * 44100.0));
        let makeup = gain_of(self.makeup);
        for frame in samples.as_chunks_mut::<2>().0 {
            let (left, right) = (f64::from(frame[0]) / 32768.0, f64::from(frame[1]) / 32768.0);
            let peak = left.abs().max(right.abs());
            let coefficient = if peak > self.envelope { attack } else { release };
            self.envelope = coefficient * (self.envelope - peak) + peak;
            let level = 20.0 * libm::log10(self.envelope.max(1e-10));
            let reduction =
                if level > self.threshold { (self.threshold - level) * (1.0 - 1.0 / self.ratio) } else { 0.0 };
            let effective = 1.0 + alpha * (gain_of(reduction) * makeup - 1.0);
            frame[0] = clamp16(left * effective * 32768.0);
            frame[1] = clamp16(right * effective * 32768.0);
        }
    }

    pub fn flush(&mut self) {
        self.envelope = 0.0;
    }
}
