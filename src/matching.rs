use std::collections::HashSet;

use lazy_regex::{regex, regex_is_match, regex_replace_all};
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

const USUAL: &[&str] = &[
    "official",
    "video",
    "audio",
    "mv",
    "visualizer",
    "color",
    "coded",
    "hd",
    "4k",
    "prod",
    "lyric",
    "lyrics",
    "topic",
    "explicit",
    "clean",
    "scrapped",
    "unreleased",
    "demo",
    "leak",
    "loop",
    "bonus",
    "remastered",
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
        r"\s*\[[^\]]*(official|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.|scrapped|unreleased|demo|leak|loop|bonus)[^\]]*\]"i,
        &text,
        ""
    );
    let kept = regex_replace_all!(r"[^\p{L}\p{N}\s]", &text, "");
    js::trim(&kept).to_owned()
}

fn special_words(title: &str) -> HashSet<&'static str> {
    title
        .split(|c: char| !regex_is_match!(r"[\p{L}\p{N}]", c.encode_utf8(&mut [0; 4])))
        .filter_map(|word| SPECIAL.iter().copied().find(|special| *special == word))
        .collect()
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn words(text: &str) -> Vec<&str> {
    text.split(js::is_space).filter(|word| !word.is_empty()).collect()
}

fn unique(text: &str) -> HashSet<&str> {
    words(text).into_iter().collect()
}

fn shared(wanted: &HashSet<&str>, title: &str, found: &[&str]) -> f64 {
    let worth = |word: &&str| {
        let begins = |other: &&str| {
            (units(other) >= 4 && word.starts_with(*other)) || (units(word) >= 4 && other.starts_with(*word))
        };
        if found.contains(word) {
            10
        } else if units(word) >= 2 && (title.contains(*word) || word.contains(title)) || found.iter().any(begins) {
            8
        } else {
            0
        }
    };
    f64::from(wanted.iter().map(worth).sum::<i32>()) / 10.0
}

struct Wanted {
    title: String,
    primary: String,
    names: String,
    author: String,
    artists: Vec<String>,
    special: HashSet<&'static str>,
    explicit: bool,
    tagged: bool,
    episode: bool,
    length: f64,
}

impl Wanted {
    fn new(original: &TrackInfo) -> Self {
        let lower = original.title.to_lowercase();
        let title = normalize(&original.title);
        let author = normalize(&original.author);
        let bare = regex_replace_all!(r"\s*[(\[][^)\]]*[)\]]", &original.title, "");
        let primary = normalize(bare.split(['-', '–', '—', '|']).next().unwrap_or_default());
        let without = title.replacen(&author, "", 1);
        let without = js::trim(&without);
        let names = if units(without) >= 2 { without.to_owned() } else { title.clone() };
        let artists = original.author.split([',', '/', '&']).map(normalize).filter(|name| !name.is_empty()).collect();
        let has = |part: &str| original.uri.as_ref().is_some_and(|uri| uri.contains(part));
        let mut wanted = Self {
            primary,
            names,
            author,
            artists,
            special: special_words(&lower),
            explicit: has("explicit=true") || lower.contains("explicit"),
            tagged: false,
            episode: has("/episode/") || has("/chapter/"),
            length: original.length,
            title,
        };
        wanted.tagged = wanted.has_other_tags(&lower);
        wanted
    }

    fn has_other_tags(&self, title: &str) -> bool {
        let title = regex_replace_all!(
            r"\(\s*[^)]*(official|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^)]*\)|\[\s*[^\]]*(official|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.|scrapped|unreleased|demo|leak|loop|bonus)[^\]]*\]"i,
            title,
            ""
        );
        regex!(r"[(\[]([^)\]]+)[)\]]").captures_iter(&title).any(|found| {
            let tag = normalize(&found[1]);
            !tag.is_empty() && !self.artists.iter().any(|artist| tag.contains(artist) || artist.contains(&tag))
        })
    }

    fn author_score(&self, title: &str, normalized: &str, author: &str) -> f64 {
        let contains = |whole: &str, part: &str| !part.is_empty() && whole.contains(part);
        let long = |name: &&String| units(name) >= 2;
        let by_artist = |name: &String| author.contains(name) || name.contains(author);
        if contains(author, &self.author)
            || contains(&self.author, author)
            || self.artists.iter().filter(long).any(by_artist)
        {
            return 150.0;
        }
        let in_title = |name: &String| normalized.contains(name) || title.contains(name);
        let known = !self.author.is_empty() && !author.is_empty();
        let by_word = |word: &&str| units(word) >= 4 && (author.contains(word) || normalized.contains(word));
        if self.artists.iter().filter(long).any(in_title)
            || (known && words(&self.author).iter().any(by_word))
            || (units(author) >= 3 && self.title.contains(author))
        {
            return 100.0;
        }
        0.0
    }

    fn score(&self, item: &Value, options: &Options) -> f64 {
        let text = |name: &str| js::at(item, "info").get(name).and_then(Value::as_str).unwrap_or_default();
        let title = text("title").to_lowercase();
        let normalized = normalize(&title);
        let found = words(&normalized);
        let (names, primary) = (unique(&self.names), unique(&self.primary));

        let mut ratio = shared(&names, &normalized, &found) / names.len().max(1) as f64;
        if primary.len() >= 2 && primary.len() < names.len() {
            ratio = ratio.max(shared(&primary, &normalized, &found) / primary.len() as f64 * 0.95);
        }
        let mut score = ratio * 300.0;

        let expected = |word: &str| {
            names.contains(word)
                || words(&self.author).contains(&word)
                || self.artists.iter().any(|artist| words(artist).contains(&word))
        };
        let is_extra = |word: &&&str| units(word) > 1 && !expected(word) && !USUAL.contains(*word);
        let extra = found.iter().filter(is_extra).count();
        let precision = if found.is_empty() { 1.0 } else { (found.len() - extra) as f64 / found.len() as f64 };
        score += precision * 80.0 - extra as f64 * 45.0;
        if !self.tagged && self.has_other_tags(&title) {
            score -= 120.0;
        }

        let special = special_words(&title);
        for word in SPECIAL {
            match (self.special.contains(word), special.contains(word)) {
                (true, true) => score += 200.0,
                (false, false) => {}
                _ => score -= 300.0,
            }
        }
        if self.explicit && !options.allow_explicit && (title.contains("clean") || title.contains("radio edit")) {
            score += 500.0;
        }
        score += self.author_score(&title, &normalized, &normalize(text("author")));
        if self.length > 0.0 {
            let allowed = self.length * options.duration_tolerance;
            let length = js::at(item, "info.length").as_f64().unwrap_or(f64::NAN);
            let difference = (length - self.length).abs();
            if difference <= allowed {
                score += (1.0 - difference / allowed) * 100.0;
                score += if difference <= 3.0 { 40.0 } else { 0.0 };
            } else if !self.episode {
                score -= 100.0;
            }
        }
        if title.contains("official audio") || title.contains("topic") {
            score += 50.0;
        }
        score
    }
}

pub fn best<'a>(list: &'a [Value], original: &TrackInfo, options: &Options) -> Option<&'a Value> {
    let wanted = Wanted::new(original);
    let mut best: Option<(f64, &Value)> = None;
    for item in list {
        let value = wanted.score(item, options);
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
