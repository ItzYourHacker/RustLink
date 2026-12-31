mod align;
mod bilibili;
mod deezer;
mod genius;
mod letrasmus;
mod lrclib;
mod lrcred;
mod monochrome;
mod musixmatch;
mod ttml;
mod unison;
mod yandexmusic;
mod youtube;

use std::collections::HashMap;
use std::sync::Mutex;

use futures_util::FutureExt;
use futures_util::future::join_all;
use lazy_regex::{regex, regex_replace_all};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::app::App;
use crate::js;
use crate::log;
use crate::sources::{Loaded, Task, empty, info_of};
use crate::track::{TrackInfo, number};

const REST_MS: i64 = 15 * 60 * 1000;

pub struct Wanted<'a> {
    pub info: &'a TrackInfo,
    pub plugin: &'a Value,
    pub language: Option<&'a str>,
}

pub trait Provider: Send + Sync {
    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded>;
}

type Providers = Vec<(&'static str, Box<dyn Provider>)>;

#[derive(Default)]
pub struct Lyrics {
    providers: OnceCell<Providers>,
    resting: Mutex<HashMap<&'static str, i64>>,
}

pub fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "data": {"message": message, "severity": severity}})
}

pub fn line(text: &str, time: f64, duration: f64) -> Value {
    json!({"text": text, "time": number(time), "duration": number(duration)})
}

pub fn found(name: &str, synced: bool, lines: Vec<Value>) -> Value {
    if lines.is_empty() {
        return empty();
    }
    json!({"loadType": "lyrics", "data": {"name": name, "synced": synced, "lines": lines}})
}

pub fn plain_lines(text: &str) -> Vec<Value> {
    text.split('\n').map(js::trim).filter(|text| !text.is_empty()).map(|text| line(text, 0.0, 0.0)).collect()
}

pub fn time_first(lines: Vec<Value>) -> Vec<Value> {
    let reordered = |line: Value| json!({"time": line["time"], "duration": line["duration"], "text": line["text"]});
    lines.into_iter().map(reordered).collect()
}

pub fn timed_lines(lrc: &str) -> Vec<Value> {
    let tag = regex!(r"\[([0-9]+):([0-9]{2})(?:\.([0-9]{2,3}))?\]");
    let mut lines: Vec<(f64, String)> = Vec::new();
    for raw in lrc.split('\n') {
        let text = tag.replace_all(raw, "");
        let text = js::trim(&text);
        if text.is_empty() {
            continue;
        }
        lines.extend(tag.captures_iter(raw).map(|found| {
            let count = |index: usize| found.get(index).map_or(0.0, |text| js::parse_number(text.as_str()));
            let fraction = format!("{:0<3}", found.get(3).map_or("0", |text| text.as_str()));
            (count(1) * 60_000.0 + count(2) * 1000.0 + js::parse_number(&fraction), text.to_owned())
        }));
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    let next_times = lines.iter().skip(1).map(|(time, _)| *time).chain([f64::NAN]).collect::<Vec<_>>();
    lines.iter().zip(next_times).map(|((time, text), next)| line(text, *time, (next - time).max(0.0))).collect()
}

pub fn clean(text: &str, remove_featuring: bool) -> String {
    let text = regex_replace_all!(
        r"\s*\([^)]*(?:official|lyrics?|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^)]*\)"i,
        text,
        ""
    );
    let text = regex_replace_all!(
        r"\s*\[[^\]]*(?:official|lyrics?|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^\]]*\]"i,
        &text,
        ""
    );
    let text = regex_replace_all!(r"\s*-\s*Topic$"i, &text, "");
    let mut text = regex_replace_all!("VEVO$"i, &text, "").into_owned();
    if remove_featuring {
        text = regex_replace_all!(r"\s*[(\[]\s*(?:ft\.?|feat\.?|featuring)\s+[^)\]]+[)\]]"i, &text, "").into_owned();
    }
    js::trim(&text).to_owned()
}

fn build(name: &str, app: &App) -> Option<(&'static str, Box<dyn Provider>)> {
    Some(match name {
        "bilibili" => ("bilibili", Box::new(bilibili::Bilibili::default())),
        "deezer" => ("deezer", Box::new(deezer::Deezer::default())),
        "genius" => ("genius", Box::new(genius::Genius)),
        "letrasmus" => ("letrasmus", Box::new(letrasmus::LetrasMus)),
        "lrclib" => ("lrclib", Box::new(lrclib::Lrclib)),
        "lrcRed" => ("lrcRed", Box::new(lrcred::LrcRed)),
        "monochrome" => ("monochrome", Box::new(monochrome::Monochrome::new(app.setting("sources.monochrome")))),
        "musixmatch" => ("musixmatch", Box::new(musixmatch::Musixmatch::new(app.setting("lyrics.musixmatch")))),
        "unison" => ("unison", Box::new(unison::Unison)),
        "yandexmusic" => ("yandexmusic", Box::new(yandexmusic::YandexMusic::default())),
        "youtube" => ("youtube", Box::new(youtube::YouTube)),
        _ => return None,
    })
}

async fn load(app: &App) -> Providers {
    let mut names: Vec<&String> = app
        .setting("lyrics")
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, provider)| js::at(provider, "enabled") == true)
        .map(|(name, _)| name)
        .collect();
    names.sort();
    let setups = names.into_iter().filter_map(|name| build(name, app)).map(|(name, provider)| async move {
        if provider.setup(app).await {
            log!("info", "Lyrics", "Loaded lyrics source: {name}");
            return Some((name, provider));
        }
        log!("error", "Lyrics", "Failed setup for lyrics source: {name}; source not available.");
        None
    });
    join_all(setups).await.into_iter().flatten().collect()
}

fn provided(mut result: Value, by: &str) -> Value {
    if js::at(&result, "loadType") == "lyrics" {
        result["data"]["provider"] = by.into();
    }
    result
}

impl Lyrics {
    pub async fn load(&self, app: &App, track: &TrackInfo, language: Option<&str>, skip_own: bool) -> Loaded {
        let Some(uri) = track.uri.as_deref().filter(|uri| !uri.is_empty() && !track.source_name.is_empty()) else {
            log!("warn", "Lyrics", "Invalid track object provided to loadLyrics");
            return Ok(failed("Invalid track object provided.", "common"));
        };
        log!("debug", "Lyrics", "Loading lyrics for track: {}", track.title);
        let resolved = app.sources.resolve(app, uri).await?;
        if js::at(&resolved, "loadType") != "track" {
            log!("warn", "Lyrics", "Could not re-fetch track information for {}", track.title);
            return Ok(failed("Could not re-fetch track information before loading lyrics.", "fault"));
        }
        let info = info_of(js::at(&resolved, "data.info"));
        let wanted = Wanted { info: &info, plugin: js::at(&resolved, "data.pluginInfo"), language };
        let source = info.source_name.as_str();
        let providers = self.providers.get_or_init(|| load(app)).await;
        let own = providers.iter().find(|(name, _)| *name == source && !skip_own);

        if !matches!(source, "youtube" | "ytmusic") {
            if let Some((_, provider)) = own {
                let result = provider.lyrics(app, &wanted).await?;
                if js::at(&result, "loadType") != "empty" {
                    return Ok(provided(result, source));
                }
            }
            return Ok(self
                .search(app, providers, &wanted)
                .await?
                .unwrap_or_else(|failure| failure.unwrap_or_else(empty)));
        }

        let captions = async {
            let (_, provider) = own?;
            let result = provider.lyrics(app, &wanted).await.unwrap_or_else(|reason| {
                log!("warn", "Lyrics", "Failed to fetch YouTube captions for alignment: {reason}");
                empty()
            });
            Some(result).filter(|result| js::at(result, "loadType") == "lyrics")
        };
        let (captions, result) = tokio::join!(captions, self.search(app, providers, &wanted));
        Ok(match (result?, captions) {
            (Ok(mut result), Some(captions)) if js::at(&result, "data.synced") == true => {
                log!(
                    "debug",
                    "Lyrics",
                    "Aligning {} lyrics with YouTube timing...",
                    js::to_text(js::at(&result, "data.provider"))
                );
                align::align(&mut result["data"]["lines"], js::at(&captions, "data.lines"));
                result
            }
            (Ok(result), _) => result,
            (Err(_), Some(captions)) => provided(captions, source),
            (Err(failure), None) => failure.unwrap_or_else(empty),
        })
    }

    async fn search(
        &self,
        app: &App,
        providers: &Providers,
        wanted: &Wanted<'_>,
    ) -> Result<Result<Value, Option<Value>>, String> {
        let preferred =
            app.setting("lyrics.preferredSources").as_array().into_iter().flatten().filter_map(Value::as_str);
        let mut names: Vec<&str> = Vec::new();
        for name in preferred.chain(providers.iter().map(|(name, _)| *name)) {
            if !names.contains(&name) && name != wanted.info.source_name {
                names.push(name);
            }
        }
        let mut first_failure = None;
        for (name, provider) in names.iter().filter_map(|name| providers.iter().find(|(known, _)| known == name)) {
            let resting = self.resting.lock().ok().and_then(|resting| resting.get(name).copied());
            if resting.is_some_and(|until| until > js::now_ms()) {
                continue;
            }
            let title = if wanted.info.title.is_empty() { "Unknown Title" } else { &wanted.info.title };
            log!("debug", "Lyrics", "Trying lyrics source {name} for {title}.");
            let result = provider.lyrics(app, wanted).await?;
            match js::at(&result, "loadType").as_str() {
                Some("error") => {
                    if let Ok(mut resting) = self.resting.lock() {
                        resting.insert(name, js::now_ms() + REST_MS);
                    }
                    log!("warn", "Lyrics", "Source {name} failed; resting it and trying the next one.");
                    first_failure.get_or_insert(result);
                }
                Some("empty") | None => {}
                Some(_) => return Ok(Ok(provided(result, name))),
            }
        }
        let title = if wanted.info.title.is_empty() { "Unknown Track" } else { &wanted.info.title };
        log!("debug", "Lyrics", "No lyrics found for {title}");
        Ok(Err(first_failure))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrc_lines_are_sorted_and_last_until_the_next_one() {
        let lines = timed_lines("[00:02.5]no\n[00:10.50][00:01.123] a \r\n[00:04]b\n[00:05.00]\nplain");
        let expected = [line("a", 1123.0, 2877.0), line("b", 4000.0, 6500.0), line("a", 10_500.0, 0.0)];
        assert_eq!(lines, expected);
    }

    #[test]
    fn titles_lose_their_upload_notes() {
        assert_eq!(clean("Song (Official Video) [4K] (feat. X)", true), "Song");
        assert_eq!(clean("Song (Live) (feat. X)", false), "Song (Live) (feat. X)");
        assert_eq!(clean("Artist - Topic", false), "Artist");
        assert_eq!(clean("ArtistVEVO", false), "Artist");
    }
}
