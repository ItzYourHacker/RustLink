use std::sync::Mutex;

use futures_util::FutureExt;
use serde_json::{Value, json};

use super::{Provider, Wanted, found, plain_lines, time_first};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching::{self, Options};
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty, found_tracks};
use crate::track::number;

const TOKEN_LIFETIME_MS: i64 = 300_000;
const QUERY: &str = "query GetLyrics($trackId: String!) {
  track(trackId: $trackId) {
    id
    lyrics {
      id
      text
      ...SynchronizedWordByWordLines
      ...SynchronizedLines
      licence
      copyright
      writers
      __typename
    }
    __typename
  }
}

fragment SynchronizedWordByWordLines on Lyrics {
  id
  synchronizedWordByWordLines {
    start
    end
    words {
      start
      end
      word
      __typename
    }
    __typename
  }
  __typename
}

fragment SynchronizedLines on Lyrics {
  id
  synchronizedLines {
    lrcTimestamp
    line
    lineTranslated
    milliseconds
    duration
    __typename
  }
  __typename
}";

#[derive(Default)]
pub struct Deezer {
    token: Mutex<Option<(String, i64)>>,
}

fn span(item: &Value) -> (f64, f64) {
    let time = |name: &str| js::at(item, name).as_f64().unwrap_or(f64::NAN);
    (time("start"), time("end") - time("start"))
}

fn word_lines(lines: &[Value]) -> Vec<Value> {
    let build = |line: &Value| {
        let words = js::at(line, "words").as_array().map_or(&[][..], Vec::as_slice);
        let (time, duration) = span(line);
        let text =
            words.iter().map(|word| js::at(word, "word").as_str().unwrap_or_default()).collect::<Vec<_>>().join(" ");
        let words = words.iter().map(|word| {
            let (time, duration) = span(word);
            json!({"text": js::at(word, "word"), "timestamp": number(time), "duration": number(duration)})
        });
        json!({"time": number(time), "duration": number(duration), "text": text, "words": words.collect::<Vec<_>>()})
    };
    lines.iter().map(build).collect()
}

fn sung_lines(lines: &[Value]) -> Vec<Value> {
    let build = |line: &Value| json!({"time": js::at(line, "milliseconds"), "duration": js::at(line, "duration"), "text": js::at(line, "line")});
    lines.iter().map(build).collect()
}

fn parsed(body: Value) -> Loaded {
    match body.as_str() {
        Some(text) => parse_json(text),
        None => Ok(body),
    }
}

impl Deezer {
    async fn token(&self, app: &App) -> Option<String> {
        let known = self.token.lock().ok().and_then(|known| known.clone());
        if let Some((token, until)) = known
            && js::now_ms() < until
        {
            return Some(token);
        }
        let attempt = async {
            let reply = app.net.request(&Call::get("https://auth.deezer.com/login/anonymous?jo=p&rto=c")).await?;
            if reply.error.is_some() {
                return Err(String::from("Request failed"));
            }
            let data = parsed(reply.body)?;
            let token = js::at(&data, "jwt").as_str().filter(|token| !token.is_empty());
            token.map(str::to_owned).ok_or_else(|| String::from("No JWT in response"))
        };
        match attempt.await {
            Ok(token) => {
                if let Ok(mut known) = self.token.lock() {
                    *known = Some((token.clone(), js::now_ms() + TOKEN_LIFETIME_MS));
                }
                Some(token)
            }
            Err(reason) => {
                log!("error", "Lyrics", "Deezer JWT fetch failed: {reason}");
                None
            }
        }
    }

    async fn track_id(&self, app: &App, wanted: &Wanted<'_>) -> Result<Option<String>, String> {
        let info = wanted.info;
        if info.source_name == "deezer" {
            return Ok(Some(info.identifier.clone()));
        }
        let result = app.sources.search(app, "deezer", &format!("{} {}", info.title, info.author)).await?;
        let best = matching::best(found_tracks(&result), info, &Options::default());
        Ok(best.map(|track| js::to_text(js::at(track, "info.identifier"))))
    }

    async fn fetch(&self, app: &App, token: &str, id: &str, title: &str) -> Loaded {
        let body = json!({"operationName": "GetLyrics", "variables": {"trackId": id}, "query": QUERY});
        let call =
            Call::post("https://pipe.deezer.com/api", body).header("Authorization", format!("Bearer {token}")).plain();
        let reply = app.net.request(&call).await?;
        if reply.error.is_some() {
            return Ok(empty());
        }
        let data = parsed(reply.body)?;
        let lyrics = js::at(&data, "data.track.lyrics");
        let list = |name: &str| js::at(lyrics, name).as_array().filter(|lines| !lines.is_empty());
        let (synced, lines) = if let Some(lines) = list("synchronizedWordByWordLines") {
            (true, word_lines(lines))
        } else if let Some(lines) = list("synchronizedLines") {
            (true, sung_lines(lines))
        } else {
            (false, js::at(lyrics, "text").as_str().map(plain_lines).map(time_first).unwrap_or_default())
        };
        if lines.is_empty() && js::truthy(lyrics) {
            return Ok(json!({"loadType": "lyrics", "data": {"name": title, "synced": false, "lines": []}}));
        }
        Ok(found(title, synced, lines))
    }
}

impl Provider for Deezer {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            let (token, id) = tokio::join!(self.token(app), self.track_id(app, wanted));
            let Some(token) = token else { return Ok(empty()) };
            let Some(id) = id? else { return Ok(empty()) };
            Ok(self.fetch(app, &token, &id, &wanted.info.title).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Deezer lyrics request failed: {reason}");
                empty()
            }))
        }
        .boxed()
    }
}
