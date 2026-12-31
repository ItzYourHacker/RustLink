use std::sync::Mutex;
use std::time::Duration;

use rand::Rng;
use serde_json::{Value, json};

use crate::js;
use crate::net::Proxy;

#[derive(Clone)]
pub struct Snapshot {
    pub url: String,
    kind: String,
    failures: u32,
    last_failure: i64,
    active: u32,
    score: f64,
    latency: f64,
}

pub struct Proxies(Mutex<Vec<Snapshot>>);

impl Snapshot {
    pub fn proxy(&self) -> Proxy {
        Proxy { url: self.url.clone(), kind: Some(self.kind.clone()), ..Proxy::default() }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "type": self.kind,
            "failures": self.failures,
            "lastFailure": self.last_failure,
            "activeRequests": self.active,
            "score": crate::track::number(self.score),
            "latency": crate::track::number(self.latency)
        })
    }
}

impl Proxies {
    pub fn new(list: &Value) -> Self {
        let entries = list.as_array().into_iter().flatten().map(|entry| Snapshot {
            url: entry.as_str().map_or_else(|| js::to_text(js::at(entry, "url")), str::to_owned),
            kind: js::at(entry, "type").as_str().filter(|kind| !kind.is_empty()).unwrap_or("forward").to_owned(),
            failures: 0,
            last_failure: 0,
            active: 0,
            score: 100.0,
            latency: 0.0,
        });
        Self(Mutex::new(entries.collect()))
    }

    pub fn contains(&self, url: &str) -> bool {
        self.0.lock().is_ok_and(|entries| entries.iter().any(|entry| entry.url == url))
    }

    pub fn pick(&self) -> Option<Snapshot> {
        let mut entries = self.0.lock().ok()?;
        if entries.is_empty() {
            return None;
        }
        let now = js::now_ms();
        let usable = |entry: &Snapshot| {
            let rested = now - entry.last_failure;
            if entry.score <= 0.0 { rested > 600_000 } else { entry.failures <= 5 || rested > 60_000 }
        };
        let mut order: Vec<usize> = (0..entries.len()).filter(|index| usable(&entries[*index])).collect();
        if order.is_empty() {
            order = (0..entries.len()).collect();
        }
        order.sort_by(|a, b| {
            let (a, b) = (&entries[*a], &entries[*b]);
            b.score.total_cmp(&a.score).then(a.active.cmp(&b.active)).then(a.latency.total_cmp(&b.latency))
        });
        let chosen = order[rand::rng().random_range(0..order.len().min(3))];
        entries[chosen].active += 1;
        Some(entries[chosen].clone())
    }

    pub fn report(&self, url: &str, success: bool, status: u16, took: Duration) {
        let Ok(mut entries) = self.0.lock() else { return };
        let Some(entry) = entries.iter_mut().find(|entry| entry.url == url) else { return };
        entry.active = entry.active.saturating_sub(1);
        let latency = took.as_millis() as f64;
        if latency > 0.0 {
            entry.latency = if entry.latency == 0.0 { latency } else { entry.latency * 0.8 + latency * 0.2 };
        }
        if success {
            entry.score = (entry.score + 5.0).min(100.0);
            entry.failures = 0;
            return;
        }
        entry.failures += 1;
        entry.last_failure = js::now_ms();
        let penalty = match status {
            403 => 50.0,
            429 => 30.0,
            503 => 20.0,
            _ => 10.0,
        };
        entry.score = (entry.score - penalty).max(0.0);
    }
}
