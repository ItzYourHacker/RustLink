use serde_json::{Map, Value, json};

use super::State;
use crate::js;
use crate::log;

const DEFAULT_TRANSITION_MS: f64 = 4000.0;
const CLEANUP_MARGIN_MS: f64 = 500.0;
const DISABLED: &str = "_disabled";

fn merged(existing: Option<&Value>, value: &Value) -> Value {
    let mut merged = match (existing, value) {
        (Some(Value::Object(existing)), Value::Object(_)) => existing.clone(),
        _ => Map::new(),
    };
    match value {
        Value::Object(value) => merged.extend(value.clone()),
        Value::Array(items) => {
            merged.extend(items.iter().enumerate().map(|(index, item)| (index.to_string(), item.clone())));
        }
        _ => {}
    }
    if merged.get(DISABLED).is_some_and(js::truthy) {
        merged.shift_remove(DISABLED);
    }
    Value::Object(merged)
}

fn is_disabled(filter: &Value) -> bool {
    js::at(filter, DISABLED) == &Value::Bool(true)
}

fn next_filters(current: &Map<String, Value>, payload: &Map<String, Value>, transition: Option<&Value>) -> Value {
    let mut next = Map::new();
    for (name, value) in payload.iter().filter(|(_, value)| !value.is_null()) {
        let mut filter = match value {
            Value::Array(_) if name == "equalizer" => json!({"bands": value}),
            Value::Object(_) if name == "equalizer" => value.clone(),
            _ if name == "equalizer" => json!({"value": value}),
            _ => merged(current.get(name), value),
        };
        if let Some(transition) = transition.filter(|_| !js::truthy(js::at(&filter, "transition"))) {
            filter["transition"] = transition.clone();
        }
        next.insert(name.clone(), filter);
    }
    for (name, filter) in current {
        if next.contains_key(name) || is_disabled(filter) {
            continue;
        }
        let mut disabled = json!({DISABLED: true});
        if let Some(transition) = transition {
            disabled["transition"] = transition.clone();
        }
        next.insert(name.clone(), disabled);
    }
    Value::Object(next)
}

impl State {
    fn filter_transition(&self) -> Option<Value> {
        let transition = self.setting("playback.audio.filterTransitions");
        js::truthy(js::at(transition, "enabled")).then(|| {
            let or = |name: &str, otherwise: Value| {
                Some(js::at(transition, name)).filter(|value| !value.is_null()).cloned().unwrap_or(otherwise)
            };
            json!({
                "durationMs": or("durationMs", (DEFAULT_TRANSITION_MS as i64).into()),
                "curve": or("curve", "sinusoidal".into())
            })
        })
    }

    pub fn set_filters(&mut self, filters: &Value) -> bool {
        let guild = self.guild.clone();
        log!("debug", "Player", "[Action: setFilters] Method invoked for guild {guild}");
        if self.destroying || self.track.is_none() {
            log!(
                "debug",
                "Player",
                "[Action: setFilters] Aborted for guild {guild}: destroying={}, hasTrack={}",
                self.destroying,
                self.track.is_some()
            );
            return false;
        }
        log!("debug", "Player", "Applying filters for guild {guild}:");
        let inner = js::at(filters, "filters");
        let payload = if inner.is_null() { filters } else { inner };
        let empty = Map::new();
        let current = js::at(&self.filters, "filters").as_object().unwrap_or(&empty);
        let transition = self.filter_transition();
        let next = next_filters(current, payload.as_object().unwrap_or(&empty), transition.as_ref());
        let longest = next.as_object().into_iter().flatten().filter(|(_, filter)| is_disabled(filter));
        let longest = longest
            .map(|(_, filter)| js::at(filter, "transition.durationMs").as_f64().unwrap_or_default())
            .reduce(f64::max);
        self.filters["filters"] = next;
        if let Some(audio) = self.current_audio() {
            self.snapshot_position();
            audio.set_filters(&self.filters);
            self.schedule_end(self.position());
        }
        if let Some(next) = &self.next_resource {
            next.set_filters(&self.filters);
        }
        self.reschedule_crossfade(None);
        match longest {
            Some(longest) if longest > 0.0 => {
                self.after(longest + CLEANUP_MARGIN_MS, Self::forget_disabled_filters).detach();
            }
            Some(_) => self.forget_disabled_filters(),
            None => {}
        }
        self.emit("FiltersChangedEvent", json!({"filters": self.filters}));
        true
    }

    fn forget_disabled_filters(&mut self) {
        if let Some(filters) = self.filters.get_mut("filters").and_then(Value::as_object_mut) {
            filters.retain(|_, filter| !is_disabled(filter));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(current: Value, payload: Value, transition: Option<Value>) -> Value {
        let empty = Map::new();
        let object = |value: &Value| value.as_object().unwrap_or(&empty).clone();
        next_filters(&object(&current), &object(&payload), transition.as_ref())
    }

    #[test]
    fn filters_are_merged_and_missing_ones_turned_off() {
        let current =
            json!({"timescale": {"speed": 1.2, "rate": 1}, "karaoke": {"level": 1}, "rotation": {"_disabled": true}});
        let payload = json!({"timescale": {"rate": 2}, "equalizer": [{"band": 0, "gain": 0.2}], "tremolo": null});
        let expected = json!({
            "timescale": {"speed": 1.2, "rate": 2},
            "equalizer": {"bands": [{"band": 0, "gain": 0.2}]},
            "karaoke": {"_disabled": true}
        });
        assert_eq!(next(current, payload, None), expected);
    }

    #[test]
    fn transitions_are_added_where_missing() {
        let transition = json!({"durationMs": 4000, "curve": "sinusoidal"});
        let payload = json!({"tremolo": {"depth": 1, "transition": {"durationMs": 5}}, "vibrato": {"_disabled": true}});
        let expected = json!({
            "tremolo": {"depth": 1, "transition": {"durationMs": 5}},
            "vibrato": {"transition": transition}
        });
        assert_eq!(next(json!({}), payload, Some(transition)), expected);
    }
}
