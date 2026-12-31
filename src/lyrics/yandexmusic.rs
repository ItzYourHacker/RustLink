use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::FutureExt;
use hmac::{Hmac, Mac};
use lazy_regex::regex;
use serde_json::Value;
use sha2::Sha256;
use url::Url;

use super::{Provider, Wanted, failed, found, line};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty};

const SIGN_KEY: &[u8] = b"p93jhgh689SBReK6ghtw62";

#[derive(Default)]
pub struct YandexMusic {
    token: OnceLock<String>,
}

fn sign(message: &str) -> Result<String, String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(SIGN_KEY).map_err(|reason| reason.to_string())?;
    mac.update(message.as_bytes());
    Ok(js::encode_uri_component(&STANDARD.encode(mac.finalize().into_bytes())))
}

fn lines(lrc: &str) -> Vec<Value> {
    regex!(r"\[([0-9]{2}):([0-9]{2})\.([0-9]{2})\]\s*([^\n\[]*)")
        .captures_iter(lrc)
        .filter_map(|found| {
            let count = |index: usize| js::parse_number(&found[index]);
            let text = js::trim(&found[4]);
            let time = (count(1) * 60.0 + count(2)) * 1000.0 + count(3) * 10.0;
            (!text.is_empty()).then(|| line(text, time, 0.0))
        })
        .collect()
}

async fn fetch(app: &App, token: &str, wanted: &Wanted<'_>) -> Loaded {
    let id = &wanted.info.identifier;
    let seconds = js::now_ms().div_euclid(1000);
    let mut url = Url::parse(&format!("https://api.music.yandex.net/tracks/{id}/lyrics"))
        .map_err(|_| String::from("Invalid URL"))?;
    url.query_pairs_mut()
        .append_pair("format", "LRC")
        .append_pair("timeStamp", &seconds.to_string())
        .append_pair("sign", &sign(&format!("{id}{seconds}"))?);
    let call = Call::get(url)
        .header("Accept", "application/json")
        .header("Authorization", format!("OAuth {token}"))
        .header("User-Agent", "Yandex-Music-API")
        .header("X-Yandex-Music-Client", "YandexMusicAndroid/24023621")
        .http1();
    let reply = app.net.request(&call).await?;
    let body = if reply.body.is_string() { parse_json(reply.text())? } else { reply.body };
    let address = js::at(&body, "result.downloadUrl").as_str().filter(|url| !url.is_empty());
    let Some(address) = address.filter(|_| reply.status == 200 && !js::truthy(js::at(&body, "error"))) else {
        return Ok(empty());
    };
    let file = app.net.request(&Call::get(address).header("Authorization", format!("OAuth {token}")).http1()).await?;
    if file.status != 200 {
        return Err(format!("HTTP {} on {address}", file.status));
    }
    let name = if wanted.info.title.is_empty() { "Unknown" } else { &wanted.info.title };
    Ok(found(name, true, lines(file.text())))
}

impl Provider for YandexMusic {
    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async {
            let configured = ["lyrics.yandexmusic.accessToken", "sources.yandexmusic.accessToken"];
            let token = configured.iter().filter_map(|path| app.setting(path).as_str()).find(|token| !token.is_empty());
            let token = token.map(str::to_owned).or_else(|| {
                app.credentials
                    .get("yandexmusic_access_token")?
                    .as_str()
                    .filter(|token| !token.is_empty())
                    .map(str::to_owned)
            });
            match token {
                Some(token) => self.token.set(token).is_ok(),
                None => {
                    log!("warn", "Lyrics", "Yandex Music lyrics disabled (no token).");
                    false
                }
            }
        }
        .boxed()
    }

    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            let Some(token) = self.token.get().filter(|_| !wanted.info.identifier.is_empty()) else {
                return Ok(empty());
            };
            Ok(fetch(app, token, wanted).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Yandex Music lyrics error: {reason}");
                failed(&reason, "fault")
            }))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lyrics_files_keep_their_order() {
        assert_eq!(
            lines("[00:01.50] a\n[00:02.00]\n[01:00.05]b[01:01.00]c"),
            [line("a", 1500.0, 0.0), line("b", 60_050.0, 0.0), line("c", 61_000.0, 0.0)]
        );
    }
}
