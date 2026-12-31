use serde_json::{Map, Value, json};
use url::Url;

use crate::js;

mod stream;

pub use stream::{Hls, open};

const USUAL_TARGET_SECONDS: f64 = 5.0;

pub struct Variant {
    pub url: String,
    pub bandwidth: i64,
    codecs: String,
    audio: Option<String>,
}

pub struct Media {
    pub segments: Vec<Value>,
    pub live: bool,
    target: f64,
    sequence: i64,
}

pub enum Playlist {
    Master { variants: Vec<Variant>, audio: Map<String, Value> },
    Media(Media),
}

fn attribute(line: &str, name: &str) -> Option<String> {
    let found = lazy_regex::regex!(r#"([A-Z0-9-]+)=(?:"([^"]*)"|([^,]*))"#).captures_iter(line);
    let matching =
        found.filter(|found| found.get(1).is_some_and(|key| key.as_str().to_lowercase().replace('-', "") == name));
    let found = matching.last()?;
    found.get(2).or_else(|| found.get(3)).map(|value| value.as_str().to_owned())
}

fn attributes(line: &str, base: &Url) -> Result<Map<String, Value>, String> {
    let mut found = Map::new();
    let pattern = lazy_regex::regex!(r#"([A-Z0-9-]+)=(?:"([^"]*)"|([^,]*))"#);
    for captures in pattern.captures_iter(line) {
        let Some(name) = captures.get(1) else { continue };
        let name = name.as_str().to_lowercase().replace('-', "");
        let quoted = captures.get(2).map(|value| value.as_str()).filter(|value| !value.is_empty());
        match quoted.or_else(|| captures.get(3).map(|value| value.as_str())) {
            Some(value) => found.insert(name, value.into()),
            None => found.shift_remove(&name),
        };
    }
    if let Some(uri) = found.get("uri").and_then(Value::as_str) {
        let uri = absolute(base, uri)?;
        found.insert(String::from("uri"), uri.into());
    }
    if let Some(iv) = found.get("iv").and_then(Value::as_str).and_then(|iv| iv.strip_prefix("0x")) {
        let digits: Vec<u8> = iv.chars().map_while(|c| c.to_digit(16)).map(|digit| digit as u8).collect();
        let bytes: Vec<u8> = digits.as_chunks::<2>().0.iter().map(|[high, low]| high * 16 + low).collect();
        found.insert(String::from("iv"), json!({"type": "Buffer", "data": bytes}));
    }
    Ok(found)
}

fn byte_range(line: &str, last: Option<(i64, i64)>) -> Option<(i64, i64)> {
    let (_, length, offset) = lazy_regex::regex_captures!(":?([0-9]+)(?:@([0-9]+))?", line)?;
    let offset = js::parse_int(offset).or_else(|| last.map(|(length, offset)| offset + length));
    Some((js::parse_int(length)?, offset.unwrap_or_default()))
}

fn range_value(range: Option<(i64, i64)>) -> Value {
    range.map_or(Value::Null, |(length, offset)| json!({"length": length, "offset": offset}))
}

fn absolute(base: &Url, target: &str) -> Result<String, String> {
    base.join(target).map(String::from).map_err(|_| String::from("Invalid URL"))
}

pub fn parse(content: &str, base: &str) -> Result<Playlist, String> {
    if !content.contains("#EXT") {
        return Err(String::from("Invalid HLS playlist format"));
    }
    let base = Url::parse(base).map_err(|_| String::from("Invalid URL"))?;
    let lines: Vec<&str> = content.split('\n').map(js::trim).filter(|line| !line.is_empty()).collect();
    let mut rest = lines.iter();
    if lines.iter().any(|line| line.starts_with("#EXT-X-STREAM-INF")) {
        let mut variants = Vec::new();
        let mut audio = Map::new();
        while let Some(line) = rest.next() {
            if line.starts_with("#EXT-X-MEDIA:") {
                let found = attributes(line, &base)?;
                let group = found.get("groupid").and_then(Value::as_str).map(str::to_owned);
                if let Some(group) = group.filter(|_| found.get("type").is_some_and(|kind| kind == "AUDIO"))
                    && let Some(list) = audio.entry(group).or_insert_with(|| json!([])).as_array_mut()
                {
                    list.push(found.into());
                }
                continue;
            }
            if !line.starts_with("#EXT-X-STREAM-INF:") {
                continue;
            }
            let Some(target) = rest.next() else { break };
            let bandwidth = attribute(line, "bandwidth").and_then(|text| js::parse_int(&text));
            variants.push(Variant {
                url: absolute(&base, target)?,
                bandwidth: bandwidth.unwrap_or_default(),
                codecs: attribute(line, "codecs").unwrap_or_default(),
                audio: attribute(line, "audio").filter(|group| !group.is_empty()),
            });
        }
        variants.sort_by_key(|variant| std::cmp::Reverse(variant.bandwidth));
        return Ok(Playlist::Master { variants, audio });
    }
    let mut sequence = 0;
    let mut target = USUAL_TARGET_SECONDS;
    for line in &lines {
        if let Some(text) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target = js::parse_float(text).unwrap_or(target);
        }
        if let Some(text) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = js::parse_int(text).unwrap_or(sequence);
        }
    }
    let mut segments = Vec::new();
    let mut key = Value::Null;
    let mut map = Value::Null;
    let mut range = None;
    let mut discontinuity = false;
    while let Some(line) = rest.next() {
        if line.starts_with("#EXT-X-DISCONTINUITY") {
            discontinuity = true;
        } else if line.starts_with("#EXT-X-KEY:") {
            key = attributes(line, &base)?.into();
        } else if line.starts_with("#EXT-X-MAP:") {
            let found = attributes(line, &base)?;
            let mut entry = Map::new();
            if let Some(uri) = found.get("uri").filter(|uri| uri.is_string()) {
                entry.insert(String::from("uri"), uri.clone());
            }
            let ranged = found.get("byterange").and_then(Value::as_str).and_then(|text| byte_range(text, None));
            entry.insert(String::from("byteRange"), range_value(ranged));
            map = entry.into();
        } else if let Some(extinf) = line.strip_prefix("#EXTINF:").filter(|extinf| !extinf.is_empty()) {
            let mut ahead = rest.clone();
            let mut found = None;
            for next in ahead.by_ref() {
                if !next.starts_with('#') {
                    found = Some(next);
                    break;
                }
                if next.starts_with("#EXT-X-BYTERANGE:") {
                    range = byte_range(next, range);
                }
            }
            let Some(target) = found else { continue };
            let text = extinf.split([',', ':']).next().filter(|text| !text.is_empty()).unwrap_or("0");
            let duration = js::parse_float(text).unwrap_or(f64::NAN);
            segments.push(json!({
                "url": absolute(&base, target)?,
                "duration": crate::track::number(duration),
                "key": key,
                "map": map,
                "byteRange": range_value(range.take()),
                "sequence": sequence + segments.len() as i64,
                "discontinuity": std::mem::take(&mut discontinuity)
            }));
            rest = ahead;
        }
    }
    Ok(Playlist::Media(Media { segments, live: !content.contains("#EXT-X-ENDLIST"), target, sequence }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists_split_into_variants_or_segments() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9\r\nhigh.m3u8\n";
        assert!(matches!(
            parse(master, "https://a.test/x/m.m3u8"),
            Ok(Playlist::Master { variants, .. }) if variants[0].url == "https://a.test/x/high.m3u8"
        ));
        let media = "#EXTM3U\n#EXTINF:1.5,\n#EXT-X-BYTERANGE:1@0\na.ts\n#EXTINF:2,\nb.ts\n#EXTINF:9,\n";
        let Ok(Playlist::Media(Media { segments: found, .. })) = parse(media, "https://a.test/m.m3u8") else { return };
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["byteRange"], serde_json::json!({"length": 1, "offset": 0}));
        assert_eq!(found[1]["url"], "https://a.test/b.ts");
        assert!(parse("nope", "https://a.test/").is_err());
    }
}
