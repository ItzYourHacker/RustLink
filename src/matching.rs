use std::collections::HashSet;

use lazy_regex::regex_replace_all;
use serde_json::Value;

use crate::js;
use crate::track::TrackInfo;

const SPECIAL: &[&str] = &[
    "remix",
    "orchestral",
    "live",
    "cover",
    "acoustic",
    "instrumental",
    "karaoke",
    "radio",
    "edit",
    "extended",
    "slowed",
    "reverb",
];

pub struct Options {
    pub duration_tolerance: f64,
    pub allow_explicit: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { duration_tolerance: 0.15, allow_explicit: true }
    }
}

fn normalize(text: &str) -> String {
    let text = text.to_lowercase();
    let text = regex_replace_all!(r"feat\.?", &text, "");
    let text = regex_replace_all!(r"ft\.?", &text, "");
    let text = regex_replace_all!(
        r"\s*\([^)]*(official|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^)]*\)"i,
        &text,
        ""
    );
    let text = regex_replace_all!(
        r"\s*\[[^\]]*(official|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^\]]*\]"i,
        &text,
        ""
    );
    let kept: String = text.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || js::is_space(*c)).collect();
    js::trim(&kept).to_owned()
}

fn special_words(title: &str) -> HashSet<&'static str> {
    SPECIAL.iter().copied().filter(|word| title.contains(word)).collect()
}

fn words(text: &str) -> HashSet<&str> {
    text.split(' ').filter(|word| word.len() > 1).collect()
}

pub fn best<'a>(list: &'a [Value], original: &TrackInfo, options: &Options) -> Option<&'a Value> {
    let title = original.title.to_lowercase();
    let special = special_words(&title);
    let explicit = original.uri.as_ref().is_some_and(|uri| uri.contains("explicit=true")) || title.contains("explicit");
    let allowed = original.length * options.duration_tolerance;
    let author = normalize(&original.author);
    let normalized_title = normalize(&original.title);
    let wanted = words(&normalized_title);

    let score = |item: &Value| {
        let text = |name: &str| js::at(item, "info").get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
        let item_title = text("title").to_lowercase();
        let item_author = normalize(&text("author"));
        let item_special = special_words(&item_title);
        let normalized = normalize(&item_title);
        let overlap = wanted.intersection(&words(&normalized)).count() as f64;
        let mut score = overlap / wanted.len().max(1) as f64 * 300.0;

        for word in SPECIAL {
            match (special.contains(word), item_special.contains(word)) {
                (true, true) => score += 200.0,
                (false, false) => {}
                _ => score -= 300.0,
            }
        }
        if explicit && !options.allow_explicit && (item_title.contains("clean") || item_title.contains("radio edit")) {
            score += 500.0;
        }
        if item_author.contains(&author) || author.contains(&item_author) {
            score += 150.0;
        }
        if original.length > 0.0 {
            let length = js::at(item, "info.length").as_f64().unwrap_or(f64::NAN);
            let difference = (length - original.length).abs();
            score += if difference <= allowed { (1.0 - difference / allowed) * 100.0 } else { -100.0 };
        }
        if item_title.contains("official audio") || item_title.contains("topic") {
            score += 50.0;
        }
        score
    };

    let mut best: Option<(f64, &Value)> = None;
    for item in list {
        let value = score(item);
        if best.is_none_or(|(top, _)| value > top) {
            best = Some((value, item));
        }
    }
    best.map(|(_, item)| item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_what_the_original_picks() {
        let mut mismatches = Vec::new();
        for line in include_str!("../tests/best_match.jsonl").lines() {
            let case: Value = serde_json::from_str(line).unwrap_or_default();
            let text = |name: &str| case["original"][name].as_str().unwrap_or_default().to_owned();
            let original = TrackInfo {
                title: text("title"),
                author: text("author"),
                length: case["original"]["length"].as_f64().unwrap_or_default(),
                uri: case["original"]["uri"].as_str().map(str::to_owned),
                ..TrackInfo::default()
            };
            let options = Options {
                duration_tolerance: case["options"]["durationTolerance"].as_f64().unwrap_or(0.15),
                allow_explicit: case["options"]["allowExplicit"].as_bool().unwrap_or(true),
            };
            let list = case["list"].as_array().cloned().unwrap_or_default();
            let index = best(&list, &original, &options)
                .and_then(|found| list.iter().position(|item| std::ptr::eq(item, found)));
            if index.map(|index| index as u64) != case["best"].as_u64() {
                mismatches.push(format!("{index:?} {line}"));
            }
        }
        assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
    }
}
