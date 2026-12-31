use base64::Engine;
use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose::STANDARD};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::Value;

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
const LEGACY_TRAILER_LIMIT: usize = 512;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackInfo {
    pub identifier: String,
    pub is_seekable: bool,
    pub author: String,
    pub length: f64,
    pub is_stream: bool,
    pub position: f64,
    pub title: String,
    pub uri: Option<String>,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
    pub source_name: String,
    pub audio_track: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedTrack {
    pub encoded: String,
    pub info: TrackInfo,
    pub details: Vec<Option<String>>,
    pub message_flags: u32,
}

pub fn number(value: f64) -> Value {
    const SAFE: f64 = 9_007_199_254_740_992.0;
    if value.fract() == 0.0 && value.abs() <= SAFE {
        return Value::from(value as i64);
    }
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

impl Serialize for DecodedTrack {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("encoded", &self.encoded)?;
        map.serialize_entry("info", &DecodedInfo(&self.info))?;
        map.serialize_entry("details", &self.details)?;
        map.serialize_entry("pluginInfo", &Value::Object(Default::default()))?;
        map.serialize_entry("userData", &Value::Object(Default::default()))?;
        map.serialize_entry("messageFlags", &self.message_flags)?;
        map.end()
    }
}

pub struct DecodedInfo<'a>(pub &'a TrackInfo);

impl Serialize for DecodedInfo<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let info = self.0;
        let mut map = serializer.serialize_map(Some(11))?;
        map.serialize_entry("title", &info.title)?;
        map.serialize_entry("author", &info.author)?;
        map.serialize_entry("length", &number(info.length))?;
        map.serialize_entry("identifier", &info.identifier)?;
        map.serialize_entry("isSeekable", &info.is_seekable)?;
        map.serialize_entry("isStream", &info.is_stream)?;
        map.serialize_entry("uri", &info.uri)?;
        map.serialize_entry("artworkUrl", &info.artwork_url)?;
        map.serialize_entry("isrc", &info.isrc)?;
        map.serialize_entry("sourceName", &info.source_name)?;
        map.serialize_entry("position", &number(info.position))?;
        map.end()
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, count: usize, missing: impl FnOnce() -> String) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(count).filter(|end| *end <= self.bytes.len());
        let Some(end) = end else {
            return Err(missing());
        };
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn message_byte(&mut self) -> Result<u8, String> {
        self.take(1, || String::from("Unexpected end of message (need 1 byte)")).map(|bytes| bytes[0])
    }

    fn text(&mut self) -> Result<String, String> {
        let length = self.take(2, || String::from("Unexpected end of buffer (need 2 bytes)"))?;
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        let bytes = self.take(length, || format!("Unexpected end of buffer (need {length} bytes)"))?;
        decode_modified_utf8(bytes)
    }

    fn nullable_text(&mut self) -> Result<Option<String>, String> {
        let present = self.take(1, || String::from("Unexpected end of buffer (need 1 byte)"))?;
        if present[0] == 0 { Ok(None) } else { self.text().map(Some) }
    }
}

fn decode_modified_utf8(bytes: &[u8]) -> Result<String, String> {
    let malformed = || String::from("Malformed utf");
    let continuation = |index: usize| match bytes.get(index) {
        Some(byte) if byte & 0xc0 == 0x80 => Ok(u16::from(byte & 0x3f)),
        _ => Err(malformed()),
    };
    let mut units = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let lead = u16::from(byte);
        if byte < 0x80 {
            units.push(lead);
            at += 1;
        } else if byte & 0xe0 == 0xc0 {
            units.push((lead & 0x1f) << 6 | continuation(at + 1)?);
            at += 2;
        } else if byte & 0xf0 == 0xe0 {
            if at + 2 >= bytes.len() {
                return Err(malformed());
            }
            units.push((lead & 0x0f) << 12 | continuation(at + 1)? << 6 | continuation(at + 2)?);
            at += 3;
        } else {
            return Err(malformed());
        }
    }
    Ok(String::from_utf16_lossy(&units))
}

fn encode_modified_utf8(out: &mut Vec<u8>, text: &str) -> Result<(), String> {
    let start = out.len();
    out.extend_from_slice(&[0, 0]);
    for unit in text.encode_utf16() {
        let low = |shift: u32| 0x80 | (unit >> shift & 0x3f) as u8;
        match unit {
            0x0001..=0x007f => out.push(unit as u8),
            0x0000 | 0x0080..=0x07ff => out.extend_from_slice(&[0xc0 | (unit >> 6) as u8, low(0)]),
            _ => out.extend_from_slice(&[0xe0 | (unit >> 12) as u8, low(6), low(0)]),
        }
    }
    let length = u16::try_from(out.len() - start - 2).map_err(|_| String::from("Encode Error: UTF string too long"))?;
    out[start..start + 2].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

pub fn base64_bytes(encoded: &str) -> Vec<u8> {
    let mut text = Vec::with_capacity(encoded.len());
    for byte in encoded.bytes() {
        match byte {
            b'-' => text.push(b'+'),
            b'_' => text.push(b'/'),
            b'=' => break,
            b'+' | b'/' => text.push(byte),
            _ if byte.is_ascii_alphanumeric() => text.push(byte),
            _ => {}
        }
    }
    if text.len() % 4 == 1 {
        text.pop();
    }
    LENIENT.decode(&text).unwrap_or_default()
}

fn is_legacy_trailer(bytes: &[u8]) -> bool {
    let mut reader = Reader::new(bytes);
    matches!(reader.nullable_text(), Ok(Some(text)) if reader.at == bytes.len()
        && (text == "NLK:seekableY" || text == "NLK:seekableN"))
}

fn decode_details(bytes: &[u8]) -> Result<Vec<Option<String>>, String> {
    let mut reader = Reader::new(bytes);
    let mut details = Vec::new();
    while reader.at < bytes.len() {
        details.push(reader.nullable_text()?);
    }
    while matches!(details.last(), Some(None)) {
        details.pop();
    }
    Ok(details)
}

fn long(bytes: &[u8]) -> f64 {
    let mut raw = [0; 8];
    raw.copy_from_slice(&bytes[..8]);
    i64::from_be_bytes(raw) as f64
}

pub fn decode(encoded: &str) -> Result<DecodedTrack, String> {
    if encoded.is_empty() {
        return Err(String::from("Decode Error: Input string is null or empty"));
    }
    let buffer = base64_bytes(encoded);
    let failure = |step: &str, position: usize, reason: String| {
        format!("Decode Error at [{step}]: {reason} (Buffer pos: {position}/{})", buffer.len())
    };

    if buffer.len() < 4 {
        let reason = String::from("Unexpected end of buffer (need 4 bytes)");
        return Err(failure("messageHeader", 0, reason));
    }
    let header = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    let message_flags = header >> 30;
    let size = (header & 0x3fff_ffff) as usize;
    if size == 0 {
        return Err(failure("messageHeader", 4, String::from("message size: 0")));
    }
    let Some(mut message) = buffer.get(4..4 + size) else {
        let reason = format!("Unexpected end of buffer (need {size} bytes)");
        return Err(failure("messageBody", 4, reason));
    };
    let position = 4 + size;

    let trailer =
        (1..=message.len().min(LEGACY_TRAILER_LIMIT)).find(|cut| is_legacy_trailer(&message[message.len() - cut..]));
    if let Some(cut) = trailer {
        message = &message[..message.len() - cut];
    }

    let (info, details) = decode_message(message).map_err(|reason| failure("payload", position, reason))?;
    Ok(DecodedTrack { encoded: encoded.to_owned(), info, details, message_flags })
}

fn decode_message(message: &[u8]) -> Result<(TrackInfo, Vec<Option<String>>), String> {
    let mut reader = Reader::new(message);
    let version = reader.message_byte()?;
    let title = reader.text()?;
    let author = reader.text()?;
    let length = reader.take(8, || String::from("Unexpected end of message (need 8 bytes)")).map(long)?;
    let identifier = reader.text()?;
    let is_stream = reader.message_byte()? != 0;
    let uri = if version >= 2 { reader.nullable_text()? } else { None };
    let artwork_url = if version >= 3 { reader.nullable_text()? } else { None };
    let isrc = if version >= 3 { reader.nullable_text()? } else { None };
    let source_name = reader.text()?;

    let Some(tail) = message.len().checked_sub(8) else {
        return Err(out_of_range(message.len() as i64 - 8, message.len()));
    };
    let position = long(&message[tail..]);
    let details =
        message.get(reader.at..tail).map(|bytes| decode_details(bytes).unwrap_or_default()).unwrap_or_default();

    let info = TrackInfo {
        identifier,
        is_seekable: !is_stream,
        author,
        length,
        is_stream,
        position,
        title,
        uri,
        artwork_url,
        isrc,
        source_name,
        audio_track: None,
    };
    Ok((info, details))
}

fn out_of_range(offset: i64, length: usize) -> String {
    if length < 8 {
        return String::from("Attempt to access memory outside buffer bounds");
    }
    format!("The value of \"offset\" is out of range. It must be >= 0 and <= {}. Received {offset}", length - 8)
}

pub fn encode(info: &TrackInfo, details: &[Option<String>]) -> Result<String, String> {
    let filled = |value: &Option<String>| value.as_ref().is_some_and(|text| !text.is_empty());
    let version = if filled(&info.artwork_url) || filled(&info.isrc) {
        3
    } else if filled(&info.uri) {
        2
    } else {
        1
    };

    let mut out = vec![0, 0, 0, 0, version];
    encode_modified_utf8(&mut out, &info.title)?;
    encode_modified_utf8(&mut out, &info.author)?;
    write_long(&mut out, info.length)?;
    encode_modified_utf8(&mut out, &info.identifier)?;
    out.push(u8::from(info.is_stream));
    if version >= 2 {
        write_nullable(&mut out, info.uri.as_deref())?;
    }
    if version >= 3 {
        write_nullable(&mut out, info.artwork_url.as_deref())?;
        write_nullable(&mut out, info.isrc.as_deref())?;
    }
    encode_modified_utf8(&mut out, &info.source_name)?;
    for detail in details {
        write_nullable(&mut out, detail.as_deref())?;
    }
    write_long(&mut out, info.position)?;

    let header = (out.len() - 4) as u32 & 0x3fff_ffff | 1 << 30;
    out[..4].copy_from_slice(&header.to_be_bytes());
    Ok(STANDARD.encode(out))
}

fn write_nullable(out: &mut Vec<u8>, text: Option<&str>) -> Result<(), String> {
    match text {
        None => {
            out.push(0);
            Ok(())
        }
        Some(text) => {
            out.push(1);
            encode_modified_utf8(out, text)
        }
    }
}

fn write_long(out: &mut Vec<u8>, value: f64) -> Result<(), String> {
    if value.fract() != 0.0 || !value.is_finite() {
        return Err(format!(
            "The number {} cannot be converted to a BigInt because it is not an integer",
            crate::js::number_to_string(value)
        ));
    }
    if value >= 9_223_372_036_854_775_808.0 || value < -9_223_372_036_854_775_808.0 {
        return Err(format!(
            "The value of \"value\" is out of range. It must be >= -(2n ** 63n) and < 2n ** 63n. Received {}n",
            group_digits(value)
        ));
    }
    out.extend_from_slice(&(value as i64).to_be_bytes());
    Ok(())
}

fn group_digits(value: f64) -> String {
    let digits = format!("{:.0}", value.abs());
    let mut out = String::with_capacity(digits.len() * 2);
    if value < 0.0 {
        out.push('-');
    }
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('_');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TrackInfo {
        TrackInfo {
            identifier: String::from("dQw4w9WgXcQ"),
            is_seekable: true,
            author: String::from("Rick Astley"),
            length: 213_000.0,
            is_stream: false,
            position: 0.0,
            title: String::from("Beyoncé 夜 🎵\0"),
            uri: Some(String::from("https://www.youtube.com/watch?v=dQw4w9WgXcQ")),
            artwork_url: None,
            isrc: None,
            source_name: String::from("youtube"),
            audio_track: None,
        }
    }

    #[test]
    fn round_trips_every_version() -> Result<(), String> {
        for version in 1..=3 {
            let mut info = sample();
            if version == 1 {
                info.uri = None;
            }
            if version == 3 {
                info.isrc = Some(String::from("GBARL9300135"));
            }
            let details = [Some(String::from("one")), None, Some(String::from("three"))];
            let decoded = decode(&encode(&info, &details)?)?;
            assert_eq!(decoded.info, info);
            assert_eq!(decoded.details, details);
            assert_eq!(decoded.message_flags, 1);
        }
        Ok(())
    }

    #[test]
    fn rejects_fractional_lengths() {
        let info = TrackInfo { length: 1.5, ..sample() };
        assert_eq!(
            encode(&info, &[]),
            Err(String::from("The number 1.5 cannot be converted to a BigInt because it is not an integer"))
        );
    }

    #[test]
    fn matches_results_recorded_from_the_original() {
        let text = |value: &Value, name: &str| value[name].as_str().map(str::to_owned);
        let mut mismatches = Vec::new();
        let mut checked = 0;
        for line in include_str!("../tests/codec.jsonl").lines() {
            let Ok(case) = serde_json::from_str::<Value>(line) else {
                mismatches.push(format!("unreadable case {line}"));
                continue;
            };
            let input = &case["input"];
            let actual = if case["op"] == "encode" {
                let info = TrackInfo {
                    title: text(input, "title").unwrap_or_default(),
                    author: text(input, "author").unwrap_or_default(),
                    length: input["length"].as_f64().unwrap_or_default(),
                    identifier: text(input, "identifier").unwrap_or_default(),
                    is_seekable: true,
                    is_stream: input["isStream"] == true,
                    uri: text(input, "uri"),
                    artwork_url: text(input, "artworkUrl"),
                    isrc: text(input, "isrc"),
                    source_name: text(input, "sourceName").unwrap_or_default(),
                    position: input["position"].as_f64().unwrap_or_default(),
                    audio_track: None,
                };
                let details: Vec<_> =
                    input["details"].as_array().into_iter().flatten().map(|d| d.as_str().map(str::to_owned)).collect();
                encode(&info, &details).map(Value::from)
            } else {
                let decoded = decode(input.as_str().unwrap_or_default());
                decoded.map(|track| serde_json::from_str(&crate::js::stringify(&track)).unwrap_or_default())
            };
            let expected = match case.get("error") {
                Some(error) => Err(error.as_str().unwrap_or_default().to_owned()),
                None => Ok(case["ok"].clone()),
            };
            checked += 1;
            if crate::js::stringify(&actual.clone().unwrap_or_default())
                != crate::js::stringify(&expected.clone().unwrap_or_default())
                || actual.as_ref().err() != expected.as_ref().err()
            {
                mismatches.push(format!("{line}\n  port {actual:?}"));
            }
        }
        assert!(checked > 700, "only {checked} cases");
        let shown: Vec<_> = mismatches.iter().take(12).cloned().collect();
        assert!(mismatches.is_empty(), "{} of {checked} mismatches:\n{}", mismatches.len(), shown.join("\n"));
    }
}
