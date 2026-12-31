use std::sync::Mutex;

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha1::Sha1;

use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;

const SECRET: &str = r#",7/*F("rLJ2oxaKL^f+E1xvP@N"#;
const SECRET_VERSION: &str = "61";
const FALLBACK: &[u32] =
    &[99, 111, 47, 88, 49, 56, 118, 65, 52, 67, 50, 104, 117, 101, 55, 94, 95, 75, 94, 49, 69, 36, 85, 64, 74, 60];
const FALLBACK_VERSION: &str = "19";
const SECRETS_URL: &str =
    "https://raw.githubusercontent.com/xyloflake/spot-secrets-go/refs/heads/main/secrets/secretDict.json";
const HOUR_MS: i64 = 60 * 60 * 1000;
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

#[derive(Clone)]
struct Secret {
    key: String,
    version: String,
}

static PUBLISHED: Mutex<Option<(Secret, i64)>> = Mutex::new(None);

fn unmask(values: impl Iterator<Item = u32>) -> String {
    values.enumerate().map(|(index, value)| (value ^ (index as u32 % 33 + 9)).to_string()).collect()
}

fn code(key: &str, milliseconds: i64, step: i64) -> String {
    let counter = milliseconds.div_euclid(1000).div_euclid(step).to_be_bytes();
    let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(key.as_bytes()) else { return String::new() };
    mac.update(&counter);
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[digest.len() - 1] & 0xf);
    let word = u32::from_be_bytes([digest[offset] & 0x7f, digest[offset + 1], digest[offset + 2], digest[offset + 3]]);
    format!("{:06}", word % 1_000_000)
}

async fn published_secret(app: &App) -> Secret {
    let now = js::now_ms();
    let known = PUBLISHED.lock().ok().and_then(|known| known.clone());
    if let Some((secret, at)) = &known
        && now - at < HOUR_MS
    {
        return secret.clone();
    }
    let attempt = async {
        let reply = app.net.request(&Call::get(SECRETS_URL).header("Accept", "application/json").http1()).await?;
        if reply.status != 200 || !js::truthy(&reply.body) {
            return Err(String::from("Failed to fetch secrets"));
        }
        let body = if reply.body.is_string() { crate::net::parse_json(reply.text())? } else { reply.body };
        let newest = body
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(version, data)| Some((version.parse::<u32>().ok()?, data)));
        let (version, data) = newest.max_by_key(|(version, _)| *version).ok_or("Missing newest secret entry")?;
        let values = data.as_array().into_iter().flatten().filter_map(Value::as_u64).map(|value| value as u32);
        Ok(Secret { key: unmask(values), version: version.to_string() })
    };
    match attempt.await {
        Ok(secret) => {
            if let Ok(mut known) = PUBLISHED.lock() {
                *known = Some((secret.clone(), now));
            }
            secret
        }
        Err(reason) => {
            log!("warn", "SpotifyAuth", "Error fetching TOTP secrets: {reason}. Using fallback.");
            known.map(|(secret, _)| secret).unwrap_or_else(|| Secret {
                key: unmask(FALLBACK.iter().copied()),
                version: FALLBACK_VERSION.to_owned(),
            })
        }
    }
}

async fn server_time(app: &App, sp_dc: Option<&str>) -> i64 {
    let mut call = Call::get("https://open.spotify.com/api/server-time").header("User-Agent", AGENT).http1();
    if let Some(sp_dc) = sp_dc {
        call = call.header("Cookie", format!("sp_dc={sp_dc}"));
    }
    let seconds = match app.net.request(&call).await {
        Ok(reply) if reply.status == 200 => js::at(&reply.body, "serverTime").as_i64(),
        _ => None,
    };
    seconds.map_or_else(js::now_ms, |seconds| seconds * 1000)
}

async fn request(app: &App, secret: &Secret, sp_dc: Option<&str>, product: &str) -> Result<Value, String> {
    let web = product == "web-player";
    let time = server_time(app, sp_dc).await;
    let local = code(&secret.key, time, 30);
    let server = if web { local.clone() } else { code(&secret.key, time, 900) };
    let platform = if web { "" } else { "&platform=web" };
    let url = format!(
        "https://open.spotify.com/api/token?reason=init&productType={product}{platform}&totp={local}&totpServer={server}&totpVer={}",
        secret.version
    );
    let mut call = Call::get(url)
        .header("User-Agent", AGENT)
        .header("Origin", "https://open.spotify.com/")
        .header("Referer", "https://open.spotify.com/")
        .header("Accept", "application/json")
        .http1();
    if let Some(sp_dc) = sp_dc.filter(|_| !web) {
        call = call.header("Cookie", format!("sp_dc={sp_dc}"));
    }
    let reply = app.net.request(&call).await?;
    if reply.status != 200 || !js::truthy(&reply.body) {
        return Err(format!("Spotify Auth Error: {}", reply.status));
    }
    if reply.body.is_string() { crate::net::parse_json(reply.text()) } else { Ok(reply.body) }
}

pub async fn token(app: &App, sp_dc: Option<&str>, product: &str) -> Result<Value, String> {
    let own = Secret { key: unmask(SECRET.chars().map(u32::from)), version: SECRET_VERSION.to_owned() };
    if let Ok(token) = request(app, &own, sp_dc, product).await {
        return Ok(token);
    }
    request(app, &published_secret(app).await, sp_dc, product).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_the_original() {
        let key = unmask(SECRET.chars().map(u32::from));
        assert_eq!(code(&key, 1_798_652_400_000, 30), include_str!("../../tests/totp.txt").trim());
    }
}
