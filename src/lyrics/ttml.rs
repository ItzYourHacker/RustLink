use std::collections::HashMap;

use lazy_regex::{regex, regex_captures, regex_is_match, regex_replace_all};
use serde_json::{Map, Value, json};

use crate::js;
use crate::track::number;

const LONGEST: usize = 1024 * 1024;
const MOST_TOKENS: usize = 50_000;
const DEEPEST: usize = 64;

#[derive(Default)]
struct Element {
    name: String,
    attributes: HashMap<String, String>,
    children: Vec<Node>,
}

enum Node {
    Text(String),
    Element(Element),
}

impl Element {
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }

    fn label(&self, name: &str) -> Option<String> {
        self.attribute(name).map(js::trim).filter(|text| !text.is_empty()).map(str::to_owned)
    }

    fn is(&self, name: &str) -> bool {
        self.name.rsplit(':').next() == Some(name)
    }

    fn has_role(&self, role: &str) -> bool {
        self.attribute("ttm:role").is_some_and(|roles| roles.split(js::is_space).any(|known| known == role))
    }

    fn plain(&self) -> String {
        let text = |node: &Node| match node {
            Node::Text(text) => text.clone(),
            Node::Element(child) if child.is("br") => String::from(" "),
            Node::Element(child) => child.plain(),
        };
        self.children.iter().map(text).collect()
    }
}

fn decoded(text: &str) -> String {
    regex_replace_all!("&(#x[0-9a-f]+|#[0-9]+|amp|lt|gt|quot|apos);"i, text, |entity: &str, name: &str| {
        let name = name.to_lowercase();
        let code = match name.as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            name => match name.strip_prefix("#x") {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => name.trim_start_matches('#').parse().ok(),
            }
            .and_then(char::from_u32),
        };
        code.map_or_else(|| entity.to_owned(), String::from)
    })
    .into_owned()
}

fn tidy(text: &str) -> String {
    text.split(js::is_space).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

fn parse(xml: &str) -> Option<Element> {
    if xml.len() > LONGEST || regex_is_match!("<!DOCTYPE|<!ENTITY"i, xml) {
        return None;
    }
    let tokens =
        regex!(r#"<!--[\s\S]*?-->|<\?[\s\S]*?\?>|<!\[CDATA\[[\s\S]*?\]\]>|<(?:[^"'<>]|"[^"]*"|'[^']*')+>|[^<]+"#);
    let mut stack = vec![Element::default()];
    let mut read = 0;
    for (index, token) in tokens.find_iter(xml).enumerate() {
        if token.start() != read || index >= MOST_TOKENS {
            return None;
        }
        read = token.end();
        let token = token.as_str();
        let parent = stack.last_mut()?;
        if token.starts_with("<!--") || token.starts_with("<?") {
            continue;
        }
        if let Some(text) = token.strip_prefix("<![CDATA[") {
            parent.children.push(Node::Text(text.trim_end_matches("]]>").to_owned()));
        } else if !token.starts_with('<') {
            parent.children.push(Node::Text(decoded(token)));
        } else if let Some((_, name)) = regex_captures!(r"^</([\w:.-]+)\s*>$", token) {
            let closed = stack.pop().filter(|element| element.name == name)?;
            stack.last_mut()?.children.push(Node::Element(closed));
        } else {
            let (_, name, attributes) = regex_captures!(r"^<([\w:.-]+)([\s\S]*?)/?>$", token)?;
            let pairs = regex!(r#"([\w:.-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).captures_iter(attributes);
            let value = |found: &lazy_regex::Captures<'_>| {
                found.get(2).or_else(|| found.get(3)).map(|text| decoded(text.as_str())).unwrap_or_default()
            };
            let attributes = pairs.map(|found| (found[1].to_owned(), value(&found))).collect();
            let element = Element { name: name.to_owned(), attributes, children: Vec::new() };
            if token.ends_with("/>") {
                parent.children.push(Node::Element(element));
            } else if stack.len() >= DEEPEST {
                return None;
            } else {
                stack.push(element);
            }
        }
    }
    let root = stack.pop()?;
    (read == xml.len() && stack.is_empty()).then_some(root)
}

fn time(text: &str) -> Option<f64> {
    let text = js::trim(text);
    if let Some((_, count, unit)) = regex_captures!(r"^([0-9]+(?:\.[0-9]+)?)(ms|s|m|h)?$"i, text) {
        let factor = match unit.to_lowercase().as_str() {
            "ms" => 1.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            _ => 1000.0,
        };
        return Some(js::round(js::parse_number(count) * factor));
    }
    if !regex_is_match!(r"^[0-9]+:[0-9]{2}(?::[0-9]{2})?(?:\.[0-9]+)?$", text) {
        return None;
    }
    let parts: Vec<f64> = text.split(':').map(js::parse_number).collect();
    let is_clock = parts.iter().skip(1).all(|part| *part < 60.0);
    is_clock.then(|| js::round(parts.iter().fold(0.0, |total, part| total * 60.0 + part) * 1000.0))
}

#[derive(Clone, Copy, Default)]
struct Timing {
    start: Option<f64>,
    end: Option<f64>,
    absolute: bool,
}

impl Timing {
    fn within(self, element: &Element) -> Option<Self> {
        let read = |name: &str| match element.attribute(name) {
            Some(text) => time(text).map(Some),
            None => Some(None),
        };
        let (begin, end, length) = (read("begin")?, read("end")?, read("dur")?);
        let kind = element.attribute("itunes:timing").or(element.attribute("lrc:timing"));
        let kind = kind.unwrap_or_default().to_lowercase();
        let absolute = self.absolute || matches!(kind.as_str(), "word" | "line");
        let origin = if absolute { 0.0 } else { self.start.unwrap_or_default() };
        let start = match begin {
            Some(begin) if absolute => Some(begin),
            Some(begin) => Some(origin + begin),
            None => self.start,
        };
        let own = [end.map(|end| origin + end), length.map(|length| start.unwrap_or(origin) + length)];
        let own = own.into_iter().flatten().reduce(f64::min);
        let end = match (own, self.end) {
            (Some(own), Some(outer)) if !absolute => Some(own.min(outer)),
            (own, outer) => own.or(outer),
        };
        let is_possible = end.is_none_or(|end| end >= start.unwrap_or_default());
        is_possible.then_some(Self { start, end, absolute })
    }
}

#[derive(Clone, Default)]
struct Voice {
    section: Option<String>,
    agent: Option<String>,
    is_background: bool,
}

impl Voice {
    fn within(&self, element: &Element) -> Self {
        Self {
            section: element.label("itunes:songPart").or_else(|| self.section.clone()),
            agent: element.label("ttm:agent").or_else(|| self.agent.clone()),
            is_background: self.is_background || element.has_role("x-bg"),
        }
    }
}

struct Line {
    start: Option<f64>,
    is_background: bool,
    shown: Value,
}

#[derive(Default)]
struct Parts {
    words: Vec<(f64, Value)>,
    alternatives: Vec<Value>,
}

fn lasting(start: Option<f64>, end: Option<f64>) -> f64 {
    start.zip(end).map_or(0.0, |(start, end)| (end - start).max(0.0))
}

fn read_line(element: &Element, voice: &Voice, timing: Timing, lines: &mut Vec<Line>) {
    let mut parts = Parts::default();
    let text = tidy(&read_text(element, voice, timing, &mut parts, lines));
    if text.is_empty() {
        return;
    }
    let first_word = parts.words.iter().map(|(start, _)| *start).reduce(f64::min);
    let start = timing.start.or(first_word);
    let mut shown = Map::new();
    let mut set = |name: &str, value: Value| shown.insert(name.to_owned(), value);
    set("text", text.into());
    set("time", number(start.unwrap_or_default()));
    set("duration", number(lasting(start, timing.end)));
    if !parts.words.is_empty() {
        set("words", parts.words.into_iter().map(|(_, word)| word).collect());
    }
    if !parts.alternatives.is_empty() {
        set("alternatives", parts.alternatives.into());
    }
    if let Some(section) = &voice.section {
        set("section", section.as_str().into());
    }
    if let Some(agent) = &voice.agent {
        set("agent", agent.as_str().into());
    }
    if voice.is_background {
        set("isBackground", true.into());
    }
    lines.push(Line { start, is_background: voice.is_background, shown: shown.into() });
}

fn read_text(element: &Element, voice: &Voice, timing: Timing, parts: &mut Parts, lines: &mut Vec<Line>) -> String {
    let mut text = String::new();
    for child in &element.children {
        let child = match child {
            Node::Text(part) => {
                text.push_str(part);
                continue;
            }
            Node::Element(child) if child.is("br") => {
                text.push(' ');
                continue;
            }
            Node::Element(child) => child,
        };
        let kinds = [("x-translation", "translation"), ("x-romanization", "romanization")];
        if let Some((_, kind)) = kinds.into_iter().find(|(role, _)| child.has_role(role)) {
            let plain = tidy(&child.plain());
            if !plain.is_empty() {
                let mut other = json!({"kind": kind, "text": plain});
                if let Some(language) = child.label("xml:lang") {
                    other["language"] = language.into();
                }
                parts.alternatives.push(other);
            }
            continue;
        }
        let Some(inner) = timing.within(child) else { continue };
        let singer = voice.within(child);
        if (singer.is_background && !voice.is_background) || singer.agent != voice.agent {
            read_line(child, &singer, inner, lines);
            continue;
        }
        let before = parts.words.len();
        let part = read_text(child, voice, inner, parts, lines);
        let word = tidy(&part);
        if parts.words.len() == before
            && !word.is_empty()
            && let Some(start) = inner.start.filter(|_| child.attribute("begin").is_some())
        {
            let has_end = child.attribute("end").or(child.attribute("dur")).is_some();
            let length = lasting(Some(start), inner.end.filter(|_| has_end));
            parts.words.push((start, json!({"text": word, "time": number(start), "duration": number(length)})));
        }
        text.push_str(&part);
    }
    text
}

fn visit(element: &Element, voice: &Voice, timing: Timing, lines: &mut Vec<Line>) {
    let Some(timing) = timing.within(element) else { return };
    let voice = voice.within(element);
    if element.is("p") {
        read_line(element, &voice, timing, lines);
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            visit(child, &voice, timing, lines);
        }
    }
}

pub fn read(xml: &str) -> (bool, Vec<Value>) {
    let mut lines = Vec::new();
    if let Some(root) = parse(xml) {
        visit(&root, &Voice::default(), Timing::default(), &mut lines);
    }
    let start = |line: &Line| line.start.unwrap_or_default();
    lines.sort_by(|a, b| start(a).total_cmp(&start(b)).then(a.is_background.cmp(&b.is_background)));
    let synced = !lines.is_empty() && lines.iter().all(|line| line.start.is_some());
    (synced, lines.into_iter().map(|line| line.shown).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_original_reads() {
        for (index, line) in include_str!("../../tests/ttml.jsonl").lines().enumerate() {
            let case: Value = serde_json::from_str(line).unwrap_or_default();
            let (synced, lines) = read(case["xml"].as_str().unwrap_or_default());
            assert_eq!(json!({"lines": lines, "synced": synced}), case["found"], "case {index}");
        }
    }

    #[test]
    fn lrc_red_times_count_from_the_start_of_the_song() {
        let xml = r#"<tt lrc:timing="Word"><p begin="9.5" end="12"><span begin="9.5" end="10">a</span></p></tt>"#;
        let word = json!({"text": "a", "time": 9500, "duration": 500});
        let line = json!({"text": "a", "time": 9500, "duration": 2500, "words": [word]});
        assert_eq!(read(xml), (true, vec![line]));
    }
}
