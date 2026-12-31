const SMOOTHING: f64 = 0.15;
const STREAK: u32 = 25;

pub struct SilenceDetector {
    threshold: f64,
    level: f64,
    streak: u32,
}

impl SilenceDetector {
    pub fn new(threshold_db: Option<f64>) -> Self {
        Self { threshold: 10_f64.powf(threshold_db.unwrap_or(-40.0) / 20.0), level: 0.0, streak: 0 }
    }

    pub fn level(&self) -> f64 {
        self.level
    }

    pub fn is_silent(&self) -> bool {
        self.streak >= STREAK
    }

    pub fn listen(&mut self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let squares: f64 = samples.iter().map(|sample| (f64::from(*sample) / 32768.0).powi(2)).sum();
        self.level = SMOOTHING * (squares / samples.len() as f64).sqrt() + (1.0 - SMOOTHING) * self.level;
        self.streak = if self.level <= self.threshold { self.streak + 1 } else { 0 };
    }
}
