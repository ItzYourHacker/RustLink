use lazy_regex::{regex_is_match, regex_replace_all};
use serde_json::Value;

use crate::js;
use crate::track::number;

const MAX_JUMP_MS: f64 = 2500.0;
const LOOKAHEAD_MS: f64 = 25_000.0;
const ALIKE: f64 = 0.75;

struct Word {
    text: String,
    time: f64,
}

fn distance(left: &[u8], right: &[u8]) -> usize {
    let mut costs: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut last = i + 1;
        for (j, b) in right.iter().enumerate() {
            let next = if a == b { costs[j] } else { costs[j].min(last).min(costs[j + 1]) + 1 };
            costs[j] = last;
            last = next;
        }
        costs[right.len()] = last;
    }
    costs[right.len()]
}

fn alike(a: &str, b: &str) -> bool {
    let longest = a.len().max(b.len());
    longest == 0 || (longest - distance(a.as_bytes(), b.as_bytes())) as f64 / longest as f64 > ALIKE
}

fn clean(word: &str) -> Option<String> {
    let word = regex_replace_all!(r"\[.*?\]", word, "");
    let word = regex_replace_all!(r"\(.*?\)", &word, "").to_lowercase();
    let word: String = word.chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect();
    Some(word).filter(|word| !word.is_empty())
}

fn caption_words(lines: &Value) -> Vec<Word> {
    let lines = lines.as_array().into_iter().flatten();
    let sung =
        lines.filter(|line| !regex_is_match!(r"^\[.*\]$", js::trim(js::at(line, "text").as_str().unwrap_or_default())));
    sung.flat_map(|line| js::at(line, "words").as_array().into_iter().flatten())
        .filter_map(|word| {
            let text = clean(js::at(word, "text").as_str().unwrap_or_default())?;
            Some(Word { text, time: js::at(word, "timestamp").as_f64().unwrap_or_default().trunc() })
        })
        .collect()
}

fn find(words: &[String], captions: &[Word], start: usize, until: f64) -> Option<(usize, f64)> {
    let keys = &words[..words.len().min(5)];
    let first = keys.first()?;
    let mut best: Option<(usize, f64, f64)> = None;
    for (index, caption) in captions.iter().enumerate().skip(start) {
        if caption.time > until {
            break;
        }
        if !alike(first, &caption.text) {
            continue;
        }
        let matches = |at: usize, key: &str| captions.get(at).is_some_and(|caption| alike(key, &caption.text));
        let mut count = 1;
        let mut skipped = 0;
        for (offset, key) in keys.iter().enumerate().take(captions.len() - index).skip(1) {
            if matches(index + offset + skipped, key) {
                count += 1;
            } else if matches(index + offset + skipped + 1, key) {
                count += 1;
                skipped += 1;
            }
        }
        let score = f64::from(count) / keys.len() as f64;
        if score >= 0.7 && best.is_none_or(|(_, _, highest)| score > highest) {
            best = Some((index, caption.time, score));
            if score == 1.0 {
                break;
            }
        }
    }
    best.map(|(index, time, _)| (index, time))
}

pub fn align(lines: &mut Value, captions: &Value) {
    let captions = caption_words(captions);
    if captions.is_empty() {
        return;
    }
    let mut position = 0;
    let mut offset: Option<f64> = None;
    let mut deviation: Option<f64> = None;
    for line in lines.as_array_mut().into_iter().flatten() {
        let time = js::at(line, "time").as_f64().unwrap_or(f64::NAN);
        let text = js::at(line, "text").as_str().unwrap_or_default();
        let words: Vec<String> = text.split(js::is_space).filter_map(clean).collect();
        let current = offset.unwrap_or_default();
        if let Some((index, found)) = find(&words, &captions, position, time + current + LOOKAHEAD_MS) {
            let instant = found - time;
            if offset.is_none() {
                offset = Some(instant);
            } else if (instant - current).abs() <= MAX_JUMP_MS {
                deviation = None;
                offset = Some(current * 0.8 + instant * 0.2);
            } else if deviation.is_some_and(|expected| (instant - expected).abs() < 1000.0) {
                deviation = None;
                offset = Some(instant);
            } else {
                deviation = Some(instant);
            }
            position = position.max(index);
        }
        line["time"] = number(js::round(time + offset.unwrap_or_default() - 50.0).max(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_follow_the_captions_like_the_original() -> Result<(), String> {
        for case in include_str!("../../tests/align.jsonl").lines() {
            let mut case: Value = crate::net::parse_json(case)?;
            let mut lines = case["lines"].take();
            align(&mut lines, &case["captions"]);
            assert_eq!(js::stringify(&lines), js::stringify(&case["aligned"]));
        }
        Ok(())
    }
}
