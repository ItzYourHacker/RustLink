use serde_json::Value;

pub fn number(value: &Value, name: &str) -> Option<f64> {
    value.get(name).and_then(Value::as_f64)
}

pub fn or(value: &Value, name: &str, fallback: f64) -> f64 {
    number(value, name).filter(|number| *number != 0.0).unwrap_or(fallback)
}

pub fn coalesce(value: &Value, name: &str, fallback: f64) -> f64 {
    number(value, name).unwrap_or(fallback)
}

pub fn clamped(value: f64, low: f64, high: f64) -> f64 {
    low.max(high.min(value))
}
