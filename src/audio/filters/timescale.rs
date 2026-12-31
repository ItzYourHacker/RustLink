use super::dsp::clamp16;

const CHANNELS: usize = 2;
const FRAME: usize = 1024;
const OVERLAP: usize = 256;
const SEARCH: f64 = 128.0;
const HOP: usize = FRAME - OVERLAP;

pub fn resample(input: &[f32], rate: f64) -> Vec<f32> {
    if rate == 1.0 || input.is_empty() {
        return input.to_vec();
    }
    let frames = input.len() / CHANNELS;
    if frames == 0 {
        return Vec::new();
    }
    let length = (frames as f64 / rate).floor().max(0.0) as usize;
    let at = |frame: i64, channel: usize| {
        let frame = frame.clamp(0, frames as i64 - 1) as usize;
        f64::from(input.get(frame * CHANNELS + channel).copied().unwrap_or_default())
    };
    let mut output = Vec::with_capacity(length * CHANNELS);
    for index in 0..length {
        let source = index as f64 * rate;
        let base = source.floor() as i64;
        let t = source - source.floor();
        let (t2, t3) = (t * t, t * t * t);
        for channel in 0..CHANNELS {
            let [p0, p1, p2, p3] = [-1, 0, 1, 2].map(|offset| at(base + offset, channel));
            let value = 0.5
                * (2.0 * p1
                    + (-p0 + p2) * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            output.push(value as f32);
        }
    }
    output
}

#[derive(Default)]
struct Stretch {
    tempo: f64,
    position: f64,
    overlap: Option<Vec<f32>>,
    buffer: Vec<f32>,
    start: usize,
}

impl Stretch {
    fn frames(&self) -> usize {
        self.buffer.len() / CHANNELS - self.start
    }

    fn reset(&mut self) {
        self.buffer.clear();
        self.start = 0;
        self.position = 0.0;
        self.overlap = None;
    }

    fn push(&mut self, samples: &[f32]) {
        if samples.len() < CHANNELS {
            return;
        }
        self.buffer.drain(..self.start * CHANNELS);
        self.start = 0;
        self.buffer.extend_from_slice(&samples[..samples.len() / CHANNELS * CHANNELS]);
    }

    fn correlation(&self, start: usize) -> f64 {
        let base = (self.start + start) * CHANNELS;
        let window = self.buffer.get(base..).unwrap_or_default();
        self.overlap
            .iter()
            .flat_map(|previous| previous.iter().zip(window))
            .map(|(a, b)| f64::from(*a) * f64::from(*b))
            .fold(0.0, |total, product| total + product)
    }

    fn select(&self, partial: bool) -> Option<usize> {
        let available = self.frames();
        if self.overlap.is_none() {
            return (available > 0 && (partial || available >= FRAME)).then_some(0);
        }
        let lowest = (self.position - SEARCH).floor().max(0.0) as i64;
        let highest = ((self.position + SEARCH).floor() as i64).min(available as i64 - FRAME as i64);
        if highest < lowest {
            return partial.then(|| available.saturating_sub(FRAME));
        }
        let mut best = (lowest as usize, f64::NEG_INFINITY);
        for start in lowest as usize..=highest as usize {
            let score = self.correlation(start);
            if score > best.1 {
                best = (start, score);
            }
        }
        Some(best.0)
    }

    fn segment(&self, start: usize, partial: bool) -> Option<Vec<f32>> {
        let available = self.frames().checked_sub(start).filter(|available| *available > 0)?;
        let copied = available.min(FRAME);
        if copied < FRAME && !partial {
            return None;
        }
        let from = (self.start + start) * CHANNELS;
        let mut segment = vec![0.0; FRAME * CHANNELS];
        for (slot, value) in segment.iter_mut().zip(self.buffer.get(from..from + copied * CHANNELS)?) {
            *slot = *value;
        }
        Some(segment)
    }

    fn mix(&mut self, mut segment: Vec<f32>) -> Vec<f32> {
        if let Some(previous) = &self.overlap {
            for (index, (slot, before)) in segment.iter_mut().zip(previous).enumerate() {
                let fade = (index / CHANNELS) as f64 / (OVERLAP - 1) as f64;
                *slot = (f64::from(*before) * (1.0 - fade) + f64::from(*slot) * fade) as f32;
            }
        }
        self.overlap = Some(segment[HOP * CHANNELS..(HOP + OVERLAP) * CHANNELS].to_vec());
        segment
    }

    fn advance(&mut self, start: usize) {
        self.position = start as f64 + HOP as f64 * self.tempo;
        let discard = ((self.position.floor() - SEARCH).max(0.0) as usize).min(self.frames());
        self.start += discard;
        self.position -= discard as f64;
    }

    fn drain(&mut self) -> Vec<f32> {
        let mut output = Vec::new();
        while let Some(start) = self.select(false) {
            let Some(segment) = self.segment(start, false) else { break };
            let mixed = self.mix(segment);
            output.extend_from_slice(&mixed[..HOP * CHANNELS]);
            self.advance(start);
        }
        output
    }

    fn flush(&mut self) -> Vec<f32> {
        let mut output = self.drain();
        match self.select(true).and_then(|start| self.segment(start, true)) {
            Some(segment) => {
                let mixed = self.mix(segment);
                output.extend(mixed);
            }
            None => output.extend(self.overlap.iter().flatten()),
        }
        self.reset();
        output
    }
}

pub struct Timescale {
    speed: f64,
    rate: f64,
    pub bypass: bool,
    silent: bool,
    tempo: f64,
    scale: f64,
    stretching: bool,
    pending: Vec<i16>,
    stretch: Stretch,
}

impl Default for Timescale {
    fn default() -> Self {
        Self {
            speed: 1.0,
            rate: 1.0,
            bypass: true,
            silent: false,
            tempo: 1.0,
            scale: 1.0,
            stretching: false,
            pending: Vec::new(),
            stretch: Stretch { tempo: 1.0, ..Stretch::default() },
        }
    }
}

fn as_float(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|sample| (f64::from(*sample) / 32768.0) as f32).collect()
}

fn as_int(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|sample| clamp16(f64::from(*sample) * 32767.0)).collect()
}

impl Timescale {
    pub fn set(&mut self, speed: f64, pitch: f64, rate: f64) {
        let bypass = speed == 1.0 && pitch == 1.0 && rate == 1.0;
        let silent = speed <= 0.0 || pitch <= 0.0 || rate <= 0.0;
        let was_off = self.bypass || self.silent;
        self.speed = speed;
        self.rate = rate;
        self.bypass = bypass;
        self.silent = silent;
        if bypass || silent {
            if !bypass {
                self.reset();
            }
            return;
        }
        let tempo = speed / pitch;
        let stretching = tempo != 1.0;
        let restart = was_off || stretching != self.stretching;
        self.tempo = tempo;
        self.scale = rate * pitch;
        self.stretching = stretching;
        if restart {
            self.reset();
        }
        if stretching {
            self.stretch.tempo = tempo;
        }
    }

    pub fn playback_rate(&self) -> f64 {
        self.speed * self.rate
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.stretch.reset();
    }

    fn stretched(&mut self, samples: Vec<f32>) -> Vec<f32> {
        if !self.stretching {
            return samples;
        }
        self.stretch.push(&samples);
        self.stretch.drain()
    }

    fn convert(&mut self, samples: Vec<f32>) -> Vec<f32> {
        if samples.is_empty() {
            return samples;
        }
        if self.scale > 1.0 {
            let stretched = self.stretched(samples);
            return resample(&stretched, self.scale);
        }
        let resampled = if self.scale == 1.0 { samples } else { resample(&samples, self.scale) };
        self.stretched(resampled)
    }

    pub fn process(&mut self, samples: &mut Vec<i16>) {
        if self.bypass {
            return;
        }
        if self.silent || samples.is_empty() {
            samples.clear();
            return;
        }
        let mut input = std::mem::take(&mut self.pending);
        input.append(samples);
        let whole = input.len() / CHANNELS * CHANNELS;
        self.pending = input.split_off(whole);
        if input.is_empty() {
            return;
        }
        *samples = as_int(&self.convert(as_float(&input)));
    }

    pub fn flush(&mut self) -> Vec<i16> {
        if self.bypass || self.silent {
            return Vec::new();
        }
        let mut output = Vec::new();
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            output = self.convert(as_float(&pending));
        }
        if self.stretching {
            let mut tail = self.stretch.flush();
            if self.scale > 1.0 {
                tail = resample(&tail, self.scale);
            }
            output.extend(tail);
        }
        self.reset();
        as_int(&output)
    }
}
