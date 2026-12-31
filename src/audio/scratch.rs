use std::f64::consts::PI;

use super::history::{History, whole};
use super::{CHANNELS, RATE};

const FRAME_MS: f64 = 1000.0 / RATE as f64;
const LATENCY: usize = 1024 * CHANNELS;
const LIMIT: usize = RATE as usize * CHANNELS * 5;
const KEPT: f64 = (RATE as usize * CHANNELS) as f64;

#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    Wash,
    Backspin,
    Baby,
    Start,
    Stop,
    Random,
    Unknown,
}

impl Style {
    pub fn named(name: &str) -> Self {
        match name {
            "wash" => Self::Wash,
            "backspin" => Self::Backspin,
            "baby" => Self::Baby,
            "start" => Self::Start,
            "stop" => Self::Stop,
            "random" => Self::Random,
            _ => Self::Unknown,
        }
    }
}

struct Move {
    style: Style,
    duration: f64,
    elapsed: f64,
    from: f64,
    to: f64,
    seed: f64,
}

impl Move {
    fn rate(&self, t: f64) -> f64 {
        let style = match self.style {
            Style::Random if self.to > 0.0 => Style::Start,
            Style::Random if self.seed > 0.5 => Style::Backspin,
            Style::Random => Style::Wash,
            style => style,
        };
        match style {
            Style::Wash if t < 0.6 => self.from * (1.0 - t / 0.6).powf(2.5),
            Style::Wash => ((t - 0.6) * 25.0).sin() * (0.4 + self.seed * 0.2) * (1.0 - t),
            Style::Backspin if t < 0.15 => self.from * (1.0 - t * 6.6),
            Style::Backspin if t < 0.8 => -3.0 - self.seed * 5.0 * (1.0 - t),
            Style::Backspin => -0.8 * (1.0 - t),
            Style::Baby => (t * PI * (5.0 + self.seed * 3.0)).cos() * (1.0 - t),
            Style::Start if t < 0.5 => (t / 0.5).powi(2) * 1.5,
            Style::Start => 1.5 - (t - 0.5) / 0.5 * 0.5,
            Style::Stop => self.from * (1.0 - t.powf(2.2)),
            Style::Random | Style::Unknown => 1.0 - t,
        }
    }
}

pub struct Scratch {
    rate: f64,
    current: Option<Move>,
    completed: bool,
    history: History,
}

impl Default for Scratch {
    fn default() -> Self {
        Self { rate: 1.0, current: None, completed: false, history: History::new(LIMIT) }
    }
}

impl Scratch {
    pub fn start(&mut self, duration: f64, style: Style) {
        self.start_with(duration, style, rand::random());
    }

    pub fn start_with(&mut self, duration: f64, style: Style, seed: f64) {
        self.completed = false;
        if style == Style::Start && self.history.len() > 0 {
            self.history.position = (self.history.len() as f64 - LATENCY as f64).max(CHANNELS as f64);
        }
        let to = if style == Style::Start { 1.0 } else { 0.0 };
        let duration = if duration.is_finite() { duration.max(0.0) } else { 500.0 };
        if duration == 0.0 {
            self.rate = to;
            self.current = None;
            self.completed = true;
            return;
        }
        self.current = Some(Move { style, duration, elapsed: 0.0, from: self.rate, to, seed });
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    pub fn is_active(&self) -> bool {
        self.current.is_some() || (self.rate - 1.0).abs() > 0.001 || !self.history.drained()
    }

    pub fn take_completed(&mut self) -> bool {
        std::mem::take(&mut self.completed)
    }

    fn compact(&mut self) {
        let keep_from = whole(self.history.position) - KEPT;
        if keep_from > 0.0 {
            self.history.forget(keep_from as usize);
        }
    }

    fn advance(&mut self) {
        let Some(current) = &mut self.current else { return };
        current.elapsed += FRAME_MS;
        let progress = (current.elapsed / current.duration).min(1.0);
        self.rate = current.rate(progress);
        if progress >= 1.0 {
            self.rate = current.to;
            self.current = None;
            self.completed = true;
        }
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if samples.is_empty() || !self.is_active() {
            return;
        }
        if self.history.len() + samples.len() > LIMIT {
            self.compact();
            if self.history.len() + samples.len() > LIMIT {
                self.history.position += samples.len().next_multiple_of(CHANNELS) as f64;
                self.compact();
            }
        }
        self.history.push(samples);
        if self.current.is_none() && self.rate == 1.0 && self.history.len() < LATENCY * 2 {
            self.history.position = 0.0;
            return;
        }
        let written = self.history.len() as f64;
        let channels = CHANNELS as f64;
        for frame in samples.chunks_mut(CHANNELS) {
            self.advance();
            let start = whole(self.history.position);
            let safe = start.min(written - channels * 3.0).max(channels) as usize;
            let fraction = (self.history.position - start) / channels;
            for (channel, sample) in frame.iter_mut().enumerate() {
                *sample = self.history.between(safe, channel, fraction);
            }
            self.history.position = (self.history.position + self.rate * channels).max(channels);
            if self.history.position >= written {
                self.history.position = written - 1.0;
            }
        }
    }
}
