mod letrasmus;
mod wikipedia;

use serde_json::{Value, json};

use crate::app::App;
use crate::js;
use crate::log;
use crate::sources::empty;
use crate::track::TrackInfo;

const BY_PRIORITY: &[&str] = &["wikipedia", "letrasmus"];

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "data": {"message": message, "severity": severity}})
}

pub async fn load(app: &App, track: &TrackInfo, language: &str) -> Value {
    let own = track.source_name.as_str();
    if own.is_empty() {
        log!("warn", "Meaning", "Invalid track object provided to loadMeaning");
        return failed("Invalid track object provided.", "common");
    }
    let enabled = |name: &&str| js::at(app.setting("meanings"), name).get("enabled") == Some(&Value::Bool(true));
    let first = BY_PRIORITY.iter().filter(|name| **name == own);
    let others = BY_PRIORITY.iter().filter(|name| **name != own);
    for name in first.chain(others).copied().filter(enabled) {
        let mut meaning = match name {
            "wikipedia" => wikipedia::meaning(app, track, language).await,
            _ => letrasmus::meaning(app, track, language).await.unwrap_or_else(|reason| {
                log!("error", "Meaning", "Letras meaning error: {reason}");
                failed(&reason, "fault")
            }),
        };
        match js::at(&meaning, "loadType").as_str() {
            Some("empty") => {}
            Some("meaning") => {
                meaning["data"]["provider"] = name.into();
                return meaning;
            }
            _ => return meaning,
        }
    }
    empty()
}
