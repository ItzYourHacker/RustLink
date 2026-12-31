use indexmap::IndexMap;

const HOLD_MS: i64 = 600;
const THRESHOLD: f64 = 3500.0;
const LOUDEST: f64 = 15000.0;
const QUIETEST: f64 = 0.03;

#[derive(Clone, Default)]
pub struct Config {
    pub enabled: bool,
    pub target_volume: f64,
    pub duration: f64,
    pub curve: String,
}

#[derive(Debug, PartialEq)]
pub struct Order {
    pub volume: f64,
    pub duration: f64,
    pub curve: String,
}

pub struct Ducking {
    config: Config,
    speakers: IndexMap<u32, i64>,
    ducked: bool,
    target: f64,
    faded_at: i64,
}

pub fn rms(samples: &[i16]) -> f64 {
    let squares: f64 = samples.iter().map(|sample| f64::from(*sample).powi(2)).sum();
    (squares / samples.len() as f64).sqrt()
}

fn two_places(value: f64) -> f64 {
    let hundredths = value * 100.0;
    if (value * 8.0).fract() == 0.0 && hundredths.fract() == 0.5 {
        return hundredths.ceil() / 100.0;
    }
    format!("{value:.2}").parse().unwrap_or(value)
}

impl Ducking {
    pub fn new(config: Config) -> Self {
        Self { config, speakers: IndexMap::new(), ducked: false, target: 1.0, faded_at: 0 }
    }

    pub fn update(&mut self, config: Config) -> Option<Order> {
        self.config = config;
        if self.config.enabled { None } else { self.restore(Some(0.0)) }
    }

    pub fn volume(&self, otherwise: f64) -> f64 {
        if self.ducked { self.target } else { otherwise }
    }

    pub fn reapply(&self) -> Option<Order> {
        self.ducked.then(|| self.order(self.config.target_volume, self.config.duration))
    }

    pub fn hear(&mut self, ssrc: u32, samples: &[i16], now: i64) -> Option<Order> {
        if !self.config.enabled {
            return None;
        }
        let level = rms(samples);
        if level >= THRESHOLD { self.speech(ssrc, level, now) } else { None }
    }

    pub fn speech(&mut self, ssrc: u32, level: f64, now: i64) -> Option<Order> {
        self.speakers.insert(ssrc, now + HOLD_MS);
        let intensity = ((level - THRESHOLD) / (LOUDEST - THRESHOLD)).clamp(0.0, 1.0);
        let target = self.config.target_volume;
        let volume = two_places((target - intensity * (target - QUIETEST)).max(QUIETEST));
        let attacking = volume < self.target;
        let enough = if attacking { 0.02 } else { 0.06 };
        let significant = (self.target - volume).abs() >= enough;
        if self.ducked && !(significant && now - self.faded_at > 100) {
            return None;
        }
        let duration = if !attacking && self.ducked { 400.0 } else { 50.0 };
        self.ducked = true;
        self.target = volume;
        self.faded_at = now;
        Some(self.order(volume, duration))
    }

    pub fn deadline(&self) -> Option<i64> {
        self.speakers.values().copied().min()
    }

    pub fn expire(&mut self, now: i64) -> Option<Order> {
        let before = self.speakers.len();
        self.speakers.retain(|_, until| *until > now);
        if self.speakers.len() < before && self.speakers.is_empty() { self.restore(None) } else { None }
    }

    pub fn leave(&mut self, ssrc: u32) -> Option<Order> {
        if self.speakers.shift_remove(&ssrc).is_some() && self.speakers.is_empty() { self.restore(None) } else { None }
    }

    pub fn detach(&mut self) -> Option<Order> {
        self.speakers.clear();
        self.restore(None)
    }

    fn order(&self, volume: f64, duration: f64) -> Order {
        Order { volume, duration, curve: self.config.curve.clone() }
    }

    fn restore(&mut self, duration: Option<f64>) -> Option<Order> {
        if !self.ducked {
            return None;
        }
        self.ducked = false;
        self.target = 1.0;
        Some(self.order(1.0, duration.unwrap_or_else(|| self.config.duration.max(600.0))))
    }
}
