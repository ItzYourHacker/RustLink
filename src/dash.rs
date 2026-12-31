use std::sync::Arc;

use futures_util::StreamExt;
use lazy_regex::{Regex, regex};
use url::Url;

use crate::app::App;
use crate::audio::input::{Feed, Output};
use crate::js;
use crate::log;
use crate::net::{Call, Net};
use crate::streams;

const AHEAD: usize = 4;

#[derive(Debug, Default, PartialEq)]
struct Representation {
    codecs: String,
    bandwidth: i64,
    init: String,
    media: String,
    first: i64,
    segments: Vec<(f64, i64)>,
}

fn attribute(tag: &str, name: &str) -> String {
    let found = Regex::new(&format!(r#"{name}\s*=\s*["']([^"']+)["']"#)).ok();
    let found = found.and_then(|pattern| pattern.captures(tag).map(|found| found[1].to_owned())).unwrap_or_default();
    found.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"")
}

fn number(tag: &str, name: &str, usual: i64) -> i64 {
    let text = attribute(tag, name);
    if text.is_empty() { usual } else { js::parse_int(&text).unwrap_or_default() }
}

fn representations(manifest: &str) -> Vec<Representation> {
    let mut found = Vec::new();
    for captures in regex!(r"<Representation\b([^>]*)>([\s\S]*?)</Representation>").captures_iter(manifest) {
        let (own, inner) = (&captures[1], &captures[2]);
        let codecs = attribute(own, "codecs");
        let template = regex!(r"<SegmentTemplate\b([^>]*)/?>").captures(inner);
        let Some(template) = template.filter(|_| !codecs.is_empty()) else { continue };
        let scale = number(&template[1], "timescale", 44_100) as f64;
        let segments = regex!(r"<S\b([^>]*)/?>").captures_iter(inner);
        found.push(Representation {
            codecs,
            bandwidth: number(own, "bandwidth", 0),
            init: attribute(&template[1], "initialization"),
            media: attribute(&template[1], "media"),
            first: number(&template[1], "startNumber", 1),
            segments: segments
                .map(|segment| (number(&segment[1], "d", 0) as f64 / scale, number(&segment[1], "r", 0)))
                .collect(),
        });
    }
    found
}

fn best(found: Vec<Representation>) -> Option<Representation> {
    let playable = found.into_iter().filter(|one| one.codecs != "flac");
    playable.reduce(|best, one| if one.bandwidth > best.bandwidth { one } else { best })
}

impl Representation {
    fn count(&self) -> i64 {
        self.segments.iter().map(|(_, repeat)| repeat + 1).sum()
    }

    fn start_of(&self, index: i64) -> f64 {
        let durations = self.segments.iter().flat_map(|(duration, repeat)| (0..=*repeat).map(move |_| duration));
        durations.take(usize::try_from(index).unwrap_or_default()).sum()
    }

    fn skipped(&self, start: f64) -> i64 {
        let count = self.count();
        let total: f64 = self.segments.iter().map(|(duration, repeat)| duration * (repeat + 1) as f64).sum();
        let duration = if count > 0 { total / count as f64 } else { 0.0 };
        if start <= 0.0 || duration <= 0.0 {
            return 0;
        }
        ((start / (duration * 1000.0)) as i64).min(count - 1).max(0)
    }
}

async fn play(net: Arc<Net>, manifest: Call, start: f64, output: Output) -> Result<(), String> {
    let base = Url::parse(&manifest.url).ok();
    let resolve = |url: &str| base.as_ref().and_then(|base| base.join(url).ok()).map_or(url.to_owned(), String::from);
    let reply = net.request(&manifest).await?;
    if reply.failed() {
        return Err(format!("MPD fetch failed: {}", reply.status));
    }
    let chosen = best(representations(reply.text())).ok_or("No suitable audio representation found in MPD")?;
    log!("debug", "DASHHandler", "Selected: codecs={}, bandwidth={}", chosen.codecs, chosen.bandwidth);
    let (reply, init) = net.bytes(&manifest.clone().to(&resolve(&chosen.init))).await?;
    if reply.failed() {
        return Err(format!("Init segment fetch failed: {}", reply.status));
    }
    if !output.give(init).await {
        return Ok(());
    }
    let skipped = chosen.skipped(start);
    let numbers = skipped..chosen.count();
    output.starts_at(chosen.start_of(skipped) * 1000.0);
    log!("debug", "DASHHandler", "Total segments: {}, prefetch: {AHEAD}, skip: {skipped}", chosen.count());
    let calls = numbers.map(|index| {
        let call =
            manifest.clone().to(&resolve(&chosen.media.replacen("$Number$", &(chosen.first + index).to_string(), 1)));
        let net = &net;
        async move { net.bytes(&call).await }
    });
    let mut fetched = std::pin::pin!(futures_util::stream::iter(calls).buffered(AHEAD));
    while let Some(found) = fetched.next().await {
        match found {
            Ok((reply, _)) if reply.error.is_some() || !(200..300).contains(&reply.status) => {
                log!("error", "DASHHandler", "Segment fetch failed: HTTP {}", reply.status);
            }
            Ok((_, data)) => {
                if !output.give(data).await {
                    return Ok(());
                }
            }
            Err(reason) => log!("error", "DASHHandler", "Segment fetch failed: {reason}"),
        }
    }
    Ok(())
}

pub fn open(app: &App, manifest: Call, start: f64) -> Feed {
    let net = Arc::clone(&app.net);
    streams::produce(|output| async move {
        let played = play(net, manifest, start, output).await;
        played.inspect_err(|reason| log!("error", "DASHHandler", "{reason}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_playable_representation_is_chosen() {
        let manifest = r#"<MPD><Representation id="1" codecs="flac" bandwidth="900"><SegmentTemplate media="x"/></Representation>
            <Representation id="2" codecs="mp4a.40.2" bandwidth="320"><SegmentTemplate timescale="1000" initialization="i.mp4?a=1&amp;b=2"
            media="s$Number$.mp4" startNumber="1"><SegmentTimeline><S d="4000" r="4"/><S d="2000"/></SegmentTimeline></SegmentTemplate></Representation>
            <Representation id="3" codecs="mp4a.40.5" bandwidth="96"><SegmentTemplate media="y"/></Representation></MPD>"#;
        let expected = Representation {
            codecs: String::from("mp4a.40.2"),
            bandwidth: 320,
            init: String::from("i.mp4?a=1&b=2"),
            media: String::from("s$Number$.mp4"),
            first: 1,
            segments: vec![(4.0, 4), (2.0, 0)],
        };
        let chosen = best(representations(manifest));
        assert_eq!(chosen.as_ref(), Some(&expected));
        let skipped = |start| chosen.as_ref().map(|chosen| chosen.skipped(start));
        assert_eq!((skipped(0.0), skipped(8000.0), skipped(1e9)), (Some(0), Some(2), Some(5)));
        assert_eq!(chosen.map(|chosen| (chosen.start_of(2), chosen.start_of(6))), Some((8.0, 22.0)));
    }
}
