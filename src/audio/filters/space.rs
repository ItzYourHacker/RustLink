use std::f64::consts::{FRAC_1_SQRT_2, PI};

use serde_json::Value;

use super::dsp::{Lfo, SAMPLE_RATE, clamp16};
use super::settings::{clamped, coalesce, number};

const COMB_DELAYS: [u32; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASS_DELAYS: [u32; 4] = [556, 441, 341, 225];
const SPREAD: u32 = 23;
const LONGEST_COMB: f64 = SAMPLE_RATE * 30.0;

struct Comb {
    buffer: Vec<f64>,
    write: usize,
    store: f64,
    damp: f64,
    feedback: f64,
}

impl Comb {
    fn new(size: f64) -> Self {
        let size = size.clamp(1.0, LONGEST_COMB) as usize;
        Self { buffer: vec![0.0; size], write: 0, store: 0.0, damp: 0.0, feedback: 0.0 }
    }

    fn process(&mut self, input: f64) -> f64 {
        let size = self.buffer.len();
        let Some(slot) = self.buffer.get_mut(self.write) else { return 0.0 };
        let output = *slot;
        self.store = output * (1.0 - self.damp) + self.store * self.damp;
        *slot = input + self.store * self.feedback;
        self.write = (self.write + 1) % size;
        output
    }

    fn clear(&mut self) {
        self.buffer.fill(0.0);
        self.store = 0.0;
        self.write = 0;
    }
}

struct Diffuser {
    buffer: Vec<f64>,
    write: usize,
    state: f64,
}

impl Diffuser {
    fn new(delay: u32) -> Self {
        let size = (f64::from(delay) * SAMPLE_RATE / 44100.0).floor().max(1.0) as usize;
        Self { buffer: vec![0.0; size], write: 0, state: 0.0 }
    }

    fn process(&mut self, input: f64) -> f64 {
        let size = self.buffer.len();
        let Some(slot) = self.buffer.get_mut(self.write) else { return input };
        let output = -input + *slot + 0.5 * (input - self.state);
        *slot = input;
        self.write = (self.write + 1) % size;
        self.state = output;
        output
    }

    fn clear(&mut self) {
        self.buffer.fill(0.0);
        self.write = 0;
        self.state = 0.0;
    }
}

struct Side {
    combs: Vec<Comb>,
    custom: Vec<Comb>,
    diffusers: Vec<Diffuser>,
    low: f64,
    high: f64,
}

impl Side {
    fn new(spread: u32) -> Self {
        Self {
            combs: COMB_DELAYS
                .iter()
                .map(|delay| Comb::new((f64::from(delay + spread) * SAMPLE_RATE / 44100.0).floor()))
                .collect(),
            custom: Vec::new(),
            diffusers: ALLPASS_DELAYS.iter().map(|delay| Diffuser::new(delay + spread)).collect(),
            low: 0.0,
            high: 0.0,
        }
    }
}

pub struct Reverb {
    sides: [Side; 2],
    custom: bool,
    norm: f64,
    wet: f64,
    dry: f64,
    width: f64,
}

impl Default for Reverb {
    fn default() -> Self {
        Self { sides: [Side::new(0), Side::new(SPREAD)], custom: false, norm: 0.12, wet: 0.0, dry: 1.0, width: 1.0 }
    }
}

impl Reverb {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let list = |name: &str| settings.get(name).and_then(Value::as_array).cloned().unwrap_or_default();
        let delays = list("delays");
        let gains = list("gains");
        let gain = |index: usize| gains.get(index).and_then(Value::as_f64).unwrap_or(0.5).min(0.95);
        self.custom = !delays.is_empty() && !gains.is_empty();
        if self.custom {
            for (side, offset) in self.sides.iter_mut().zip([0.0, 0.0005]) {
                side.custom = delays
                    .iter()
                    .take(64)
                    .enumerate()
                    .map(|(index, delay)| {
                        let delay = delay.as_f64().unwrap_or_default();
                        let mut comb = Comb::new(((delay + offset) * SAMPLE_RATE).floor());
                        comb.feedback = gain(index);
                        comb.damp = 0.4;
                        comb
                    })
                    .collect();
            }
        }
        self.wet = clamped(coalesce(settings, "mix", 0.5), 0.0, 1.0);
        self.dry = 1.0 - self.wet;
        let room = clamped(coalesce(settings, "roomSize", 0.5), 0.0, 1.0) * 0.28 + 0.7;
        let damping = clamped(number(settings, "damping").unwrap_or(0.5), 0.0, 1.0) * 0.4;
        self.width = clamped(coalesce(settings, "width", 1.0), 0.0, 1.0);
        if self.custom {
            let loudest = (0..gains.len()).map(gain).fold(0.5, f64::max);
            let count = self.sides[0].custom.len().max(1);
            self.norm = (1.0 / (count as f64 * 0.5)) * (1.0 - loudest).max(0.02);
        } else {
            for comb in self.sides.iter_mut().flat_map(|side| &mut side.combs) {
                comb.feedback = room;
                comb.damp = damping;
            }
            self.norm = 0.12 * (1.0 - room).max(0.02);
        }
        self.wet > 0.0
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let wet_direct = self.wet * (self.width * 0.5 + 0.5);
        let wet_crossed = self.wet * ((1.0 - self.width) * 0.5);
        for frame in samples.as_chunks_mut::<2>().0 {
            let input = [f64::from(frame[0]), f64::from(frame[1])];
            let mono = (input[0] + input[1]) * 0.5;
            let mut tail = [0.0; 2];
            for (side, tail) in self.sides.iter_mut().zip(&mut tail) {
                let combs = if self.custom { &mut side.custom } else { &mut side.combs };
                let mut out = 0.0;
                for comb in combs {
                    out += comb.process(mono);
                }
                if !self.custom {
                    for diffuser in &mut side.diffusers {
                        out = diffuser.process(out);
                    }
                }
                out *= self.norm;
                let saturated = libm::tanh(out * (1.0 / 32767.0)) * 32767.0;
                side.low += 0.2 * (saturated - side.low);
                side.high += 0.011 * (side.low - side.high);
                *tail = side.low - side.high;
            }
            for (index, sample) in frame.iter_mut().enumerate() {
                let reverb = input[index] * self.dry + (tail[index] * wet_direct + tail[1 - index] * wet_crossed);
                *sample = clamp16(input[index] + alpha * (reverb - input[index]));
            }
        }
    }

    pub fn flush(&mut self) {
        for side in &mut self.sides {
            side.combs.iter_mut().chain(&mut side.custom).for_each(Comb::clear);
            side.diffusers.iter_mut().for_each(Diffuser::clear);
            side.low = 0.0;
            side.high = 0.0;
        }
    }
}

struct Noise(i32);

impl Noise {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x.wrapping_shl(13);
        x ^= ((x as u32) >> 17) as i32;
        x ^= x.wrapping_shl(5);
        self.0 = x;
        x as u32
    }

    fn unit(&mut self) -> f64 {
        f64::from(self.next()) / 4_294_967_296.0
    }

    fn signed(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }

    fn soft(&mut self) -> f64 {
        (self.signed() + self.signed() + self.signed()) / 3.0
    }
}

struct Line {
    buffer: Vec<f32>,
    write: usize,
}

impl Line {
    fn new(size: usize) -> Self {
        Self { buffer: vec![0.0; size], write: 0 }
    }

    fn clear(&mut self) {
        self.buffer.fill(0.0);
        self.write = 0;
    }

    fn write(&mut self, value: f64) {
        let size = self.buffer.len();
        if let Some(slot) = self.buffer.get_mut(self.write) {
            *slot = value as f32;
        }
        self.write = (self.write + 1) % size;
    }

    fn read(&self, delay: f64) -> f64 {
        let size = self.buffer.len();
        let length = size as f64;
        let position = (self.write as f64 - delay).rem_euclid(length);
        let first = (position as usize).min(size - 1);
        let second = (first + 1) % size;
        let fraction = position - first as f64;
        let at = |index: usize| self.buffer.get(index).copied().map(f64::from).unwrap_or_default();
        at(first) * (1.0 - fraction) + at(second) * fraction
    }
}

#[derive(Clone, Copy)]
struct Biquad {
    c: [f64; 5],
    z: [f64; 2],
}

impl Default for Biquad {
    fn default() -> Self {
        Self { c: [1.0, 0.0, 0.0, 0.0, 0.0], z: [0.0; 2] }
    }
}

enum Shape {
    Low,
    High,
    Peak(f64),
}

impl Biquad {
    fn set(&mut self, shape: Shape, cutoff: f64, quality: f64) {
        let omega = 2.0 * PI * (cutoff / SAMPLE_RATE);
        let cos = libm::cos(omega);
        let alpha = libm::sin(omega) / (2.0 * quality);
        let (b, a) = match shape {
            Shape::Low => ([(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0], [1.0 + alpha, -2.0 * cos, 1.0 - alpha]),
            Shape::High => {
                ([(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
            }
            Shape::Peak(gain) => {
                let amplitude = libm::pow(10.0, gain / 40.0);
                (
                    [1.0 + alpha * amplitude, -2.0 * cos, 1.0 - alpha * amplitude],
                    [1.0 + alpha / amplitude, -2.0 * cos, 1.0 - alpha / amplitude],
                )
            }
        };
        let inverse = 1.0 / a[0];
        self.c = [b[0] * inverse, b[1] * inverse, b[2] * inverse, a[1] * inverse, a[2] * inverse];
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.c[0] * x + self.z[0];
        self.z[0] = self.c[1] * x - self.c[3] * y + self.z[1];
        self.z[1] = self.c[2] * x - self.c[4] * y;
        y
    }
}

fn soft_clip(x: f64) -> f64 {
    let square = x * x;
    (x * (27.0 + square)) / (27.0 + 9.0 * square)
}

const MAX_WOBBLE: usize = 2880;

#[derive(Default, Clone, Copy)]
struct Amounts {
    depth: f64,
    crackle: f64,
    flutter: f64,
    room: f64,
    agc: f64,
    drive: f64,
}

pub struct Phonograph {
    wanted: Amounts,
    now: Amounts,
    wow: Lfo,
    flutter: Lfo,
    drift: f64,
    delay: Line,
    tone: [Biquad; 6],
    hiss: [Biquad; 2],
    rooms: [Line; 3],
    damped: f64,
    tick: [f64; 2],
    scratch: [f64; 2],
    envelope: f64,
    agc_gain: f64,
    noise: Noise,
}

impl Default for Phonograph {
    fn default() -> Self {
        let amounts = Amounts { depth: 0.25, crackle: 0.18, flutter: 0.18, room: 0.22, agc: 0.25, drive: 0.25 };
        let mut wow = Lfo::default();
        wow.update(0.8, 1.0);
        let mut flutter = Lfo::default();
        flutter.update(7.5, 1.0);
        let mut phonograph = Self {
            wanted: amounts,
            now: amounts,
            wow,
            flutter,
            drift: 0.0,
            delay: Line::new(MAX_WOBBLE),
            tone: [Biquad::default(); 6],
            hiss: [Biquad::default(); 2],
            rooms: std::array::from_fn(|_| Line::new(1440)),
            damped: 0.0,
            tick: [0.0; 2],
            scratch: [0.0; 2],
            envelope: 0.0,
            agc_gain: 1.0,
            noise: Noise(0x1a2b_3c4d),
        };
        phonograph.tune(1.0);
        phonograph
    }
}

impl Phonograph {
    fn tune(&mut self, alpha: f64) {
        let q = FRAC_1_SQRT_2;
        let high = 2.0 + (260.0 - 2.0) * alpha;
        let low = 22000.0 - (22000.0 - 3300.0) * alpha;
        let [hp1, hp2, lp1, lp2, peak1, peak2] = &mut self.tone;
        hp1.set(Shape::High, high, q);
        hp2.set(Shape::High, high, q);
        lp1.set(Shape::Low, low, q);
        lp2.set(Shape::Low, low, q);
        peak1.set(Shape::Peak(7.0 * alpha), 950.0, 1.1);
        peak2.set(Shape::Peak(3.5 * alpha), 2400.0, 1.6);
        self.hiss[0].set(Shape::High, 1800.0, q);
        self.hiss[1].set(Shape::Low, 6500.0, q);
    }

    pub fn configure(&mut self, settings: &Value) {
        let unit = |name: &str, fallback: f64| clamped(coalesce(settings, name, fallback), 0.0, 1.0);
        self.wanted = Amounts {
            depth: unit("depth", 0.25),
            crackle: unit("crackle", 0.18),
            flutter: unit("flutter", 0.18),
            room: unit("room", 0.22),
            agc: unit("micAgc", 0.25),
            drive: unit("drive", 0.25),
        };
        self.wow.update(coalesce(settings, "frequency", 0.8), 1.0);
        self.flutter.update(4.5, 0.45);
    }

    pub fn apply(&mut self, alpha: f64) {
        let wanted = self.wanted;
        self.now = Amounts {
            depth: wanted.depth * alpha,
            crackle: wanted.crackle * alpha,
            flutter: wanted.flutter * alpha,
            room: wanted.room * alpha,
            agc: wanted.agc * alpha,
            drive: wanted.drive * alpha,
        };
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        self.tune(alpha);
        let now = self.now;
        let wow_max = now.depth * 0.014 * SAMPLE_RATE;
        let flutter_max = now.flutter * 0.0022 * SAMPLE_RATE;
        let center = 1.0 + wow_max + flutter_max;
        let drift_amount = now.depth * 0.0012 * SAMPLE_RATE;
        let hiss_gain = 0.01 * now.crackle;
        let tick_rate = 0.00002 * now.crackle;
        let scratch_rate = 0.000_002_5 * now.crackle;
        let taps = [(7.5 / 1000.0) * SAMPLE_RATE, (12.0 / 1000.0) * SAMPLE_RATE, (17.5 / 1000.0) * SAMPLE_RATE];
        let room_mix = 0.35 * now.room;
        let attack = 0.006 + 0.01 * now.agc;
        let release = 0.0006 + 0.0012 * now.agc;
        for frame in samples.as_chunks_mut::<2>().0 {
            let mut x = ((f64::from(frame[0]) + f64::from(frame[1])) * 0.5) / 32768.0;
            let noise = self.noise.soft();
            self.drift += (noise * drift_amount - self.drift) * 0.00015;
            let wow = self.wow.value();
            let flutter = self.flutter.value();
            let delay =
                (center + wow * wow_max + flutter * flutter_max + self.drift).max(1.0).min((MAX_WOBBLE - 2) as f64);
            self.delay.write(x);
            x = self.delay.read(delay);
            if now.drive > 0.0 {
                let gain = 1.0 + now.drive * 6.0;
                x = soft_clip(x * gain) / soft_clip(gain);
            }
            for section in &mut self.tone {
                x = section.process(x);
            }
            if now.crackle > 0.0 {
                let mut hiss = self.noise.soft();
                hiss = self.hiss[0].process(hiss);
                hiss = self.hiss[1].process(hiss);
                x += hiss * hiss_gain;
                if self.noise.unit() < tick_rate {
                    self.tick = [1.0, self.noise.signed() * (0.45 + now.crackle)];
                }
                self.tick[0] *= 0.965;
                x += self.tick[1] * self.tick[0] * 0.18;
                if self.noise.unit() < scratch_rate {
                    self.scratch = [1.0, self.noise.signed() * (0.35 + now.crackle)];
                }
                self.scratch[0] *= 0.992;
                x += self.scratch[1] * self.scratch[0] * 0.06;
            }
            if now.room > 0.0 {
                self.damped += 0.08 * (x - self.damped);
                let mut echoes = 0.0;
                for (line, tap) in self.rooms.iter_mut().zip(taps) {
                    line.write(self.damped);
                    echoes += line.read(tap);
                }
                x = x * (1.0 - room_mix) + echoes * (room_mix / 3.0);
            }
            if now.agc > 0.0 {
                let size = x.abs();
                let coefficient = if size > self.envelope { attack } else { release };
                self.envelope += (size - self.envelope) * coefficient;
                let desired = 0.22 / (self.envelope + 1e-6);
                self.agc_gain += (desired - self.agc_gain) * 0.0015;
                x *= self.agc_gain.clamp(0.35, 2.8);
            }
            let value = clamp16(f64::from((x * 32768.0) as i64 as i32));
            frame.fill(value);
        }
    }

    pub fn flush(&mut self) {
        self.delay.clear();
        self.rooms.iter_mut().for_each(Line::clear);
        self.wow.phase = 0.0;
        self.flutter.phase = 0.0;
        self.drift = 0.0;
        self.tone.iter_mut().chain(&mut self.hiss).for_each(|section| section.z = [0.0; 2]);
        self.tick = [0.0; 2];
        self.scratch = [0.0; 2];
        self.damped = 0.0;
        self.envelope = 0.0;
        self.agc_gain = 1.0;
    }
}

pub struct Tesseract {
    lfos: [Lfo; 3],
    buffers: [[i16; 720]; 2],
    index: usize,
}

impl Default for Tesseract {
    fn default() -> Self {
        Self { lfos: Default::default(), buffers: [[0; 720]; 2], index: 0 }
    }
}

impl Tesseract {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let hertz = coalesce(settings, "rotationHz", 0.0);
        if hertz > 0.001 {
            for (lfo, factor) in self.lfos.iter_mut().zip([1.0, 1.33, 0.77]) {
                lfo.update(hertz * factor, 1.0);
            }
        }
        hertz > 0.001
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        for frame in samples.as_chunks_mut::<2>().0 {
            let [theta, phi, gamma] = [0, 1, 2].map(|index: usize| self.lfos[index].value() * PI);
            let (left, right) = (f64::from(frame[0]), f64::from(frame[1]));
            let past_left = f64::from(self.buffers[0][self.index]);
            let past_right = f64::from(self.buffers[1][self.index]);
            self.buffers[0][self.index] = frame[0];
            self.buffers[1][self.index] = frame[1];
            self.index = (self.index + 1) % 720;
            let turned_left = left * libm::cos(theta) - past_left * libm::sin(theta);
            let turned_right = right * libm::cos(phi) - past_right * libm::sin(phi);
            let new_left = turned_left * libm::cos(gamma) - turned_right * libm::sin(gamma);
            let new_right = turned_left * libm::sin(gamma) + turned_right * libm::cos(gamma);
            frame[0] = clamp16(left * (1.0 - alpha) + new_left * alpha);
            frame[1] = clamp16(right * (1.0 - alpha) + new_right * alpha);
        }
    }

    pub fn flush(&mut self) {
        self.lfos.iter_mut().for_each(|lfo| lfo.phase = 0.0);
        self.buffers = [[0; 720]; 2];
        self.index = 0;
    }
}
