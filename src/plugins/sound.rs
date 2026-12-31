use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::CustomFilter;
use super::server::{packed, unpacked};
use crate::app::App;
use crate::log;
use crate::scripting::Answer;

const LONGEST_WAIT: Duration = Duration::from_secs(2);

pub struct Sound {
    app: Arc<App>,
    id: u64,
    pub filters: Vec<CustomFilter>,
    is_intercepting: bool,
}

fn packed_samples(samples: &[i16]) -> String {
    packed(&samples.iter().flat_map(|sample| sample.to_le_bytes()).collect::<Vec<_>>())
}

fn samples_in(value: &Value) -> Option<Vec<i16>> {
    let data = unpacked(value.as_str()?);
    Some(data.as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)).collect())
}

impl Sound {
    pub fn open(app: &Arc<App>) -> Option<Self> {
        let (host, known) = app.plugins.host()?;
        if known.filters.is_empty() && known.audio_interceptors == 0 {
            return None;
        }
        let mut filters = known.filters.clone();
        filters.sort_by(|a, b| a.priority.total_cmp(&b.priority));
        Some(Self { app: Arc::clone(app), id: host.id(), filters, is_intercepting: false })
    }

    fn wait(&self, path: &str, values: Value) -> Answer {
        match self.app.plugins.host() {
            Some((host, _)) => host.engine.wait(path, &values, LONGEST_WAIT),
            None => Ok(Value::Null),
        }
    }

    pub fn tune(&self, settings: &Value) {
        if let Some((host, _)) = self.app.plugins.host()
            && !self.filters.is_empty()
        {
            host.engine.post("__plugins.tune", &json!([self.id, settings]));
        }
    }

    pub fn process(&self, name: &str, samples: &mut Vec<i16>) {
        let given = json!([self.id, name, packed_samples(samples)]);
        match self.wait("__plugins.process", given) {
            Ok(changed) => {
                if let Some(changed) = samples_in(&changed) {
                    *samples = changed;
                }
            }
            Err(failure) => log!("error", "StreamProcessor", "Filter {name} failed: {}", failure.message),
        }
    }

    pub fn rest(&self, name: &str) -> Vec<i16> {
        let rest = self.wait("__plugins.rest", json!([self.id, name]));
        rest.ok().as_ref().and_then(samples_in).unwrap_or_default()
    }

    pub fn attach(&mut self) {
        let wanted = self.app.plugins.host().is_some_and(|(_, known)| known.audio_interceptors > 0);
        self.is_intercepting = wanted && self.wait("__plugins.attach", json!([self.id])).is_ok_and(|any| any == true);
    }

    fn passed(&self, step: &str, values: Value) -> Result<Vec<i16>, String> {
        let passed = self.wait(step, values).map_err(|failure| failure.message)?;
        Ok(samples_in(&passed).unwrap_or_default())
    }

    pub fn pass(&self, samples: Vec<i16>) -> Result<Vec<i16>, String> {
        if !self.is_intercepting || samples.is_empty() {
            return Ok(samples);
        }
        self.passed("__plugins.pass", json!([self.id, packed_samples(&samples)]))
    }

    pub fn finish(&self) -> Result<Vec<i16>, String> {
        if self.is_intercepting { self.passed("__plugins.finish", json!([self.id])) } else { Ok(Vec::new()) }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        if let Some((host, _)) = self.app.plugins.host() {
            host.engine.post("__plugins.detach", &json!([self.id]));
        }
    }
}
