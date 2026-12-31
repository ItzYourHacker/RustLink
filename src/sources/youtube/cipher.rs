use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use lazy_regex::{regex_captures, regex_replace};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::parse::filled;
use super::proxies::{Proxies, Snapshot};
use crate::app::{App, VERSION};
use crate::js;
use crate::log;
use crate::net::{Call, Reply};

const LIFETIME_MS: i64 = 12 * 60 * 60 * 1000;
const OWN_TIMEOUT_MS: u64 = 4000;
const SCRIPT_KEY: &str = "yt_player_script_url";
const WATCH_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";
const FALLBACK_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36";
const FALLBACK_PAGES: &[&str] =
    &["https://music.youtube.com", "https://www.youtube.com/tv_config?action_get_config=true&client=lb4&theme=cl"];

#[derive(Clone)]
struct Script {
    url: String,
    until: i64,
}

pub struct Cipher {
    own: Option<String>,
    proxies: Arc<Proxies>,
    remote: Option<String>,
    token: Option<String>,
    script: Mutex<Option<Script>>,
    explicit: RwLock<Option<Script>>,
    timestamps: RwLock<HashMap<String, String>>,
}

pub struct Scrambled<'a> {
    pub url: &'a str,
    pub signature: Option<&'a str>,
    pub signature_key: Option<&'a str>,
    pub n: Option<&'a str>,
}

impl Script {
    fn new(url: &str) -> Self {
        let url = if url.starts_with("http") { url.to_owned() } else { format!("https://www.youtube.com{url}") };
        Self { url, until: js::now_ms() + LIFETIME_MS }
    }

    fn fresh(&self) -> bool {
        js::now_ms() < self.until
    }
}

pub fn english_script(path: &str) -> String {
    regex_replace!(r"/[a-z]{2}_[A-Z]{2}/", path, "/en_US/").into_owned()
}

fn script_in(page: &str) -> Option<&str> {
    regex_captures!(r#""jsUrl":"([^"]+)""#, page).map(|(_, url)| url)
}

fn detail(reply: &Reply) -> String {
    if let Some(error) = &reply.error {
        return error.clone();
    }
    if let Some(message) = filled(js::at(&reply.body, "message")) {
        return message.to_owned();
    }
    match &reply.body {
        Value::Null => String::from("Invalid response"),
        Value::String(text) if text.is_empty() => String::from("Invalid response"),
        Value::String(text) => text.clone(),
        other => js::stringify(other),
    }
}

impl Cipher {
    pub fn new(youtube: &Value, proxies: Arc<Proxies>) -> Self {
        let text = |name: &str| filled(js::at(youtube, name)).map(str::to_owned);
        Self {
            own: std::env::var("RUSTLINK_CIPHER_URL").ok().filter(|url| !url.is_empty()),
            proxies,
            remote: text("cipher.url").map(|url| url.trim_end_matches('/').to_owned()),
            token: text("cipher.token"),
            script: Mutex::new(None),
            explicit: RwLock::new(None),
            timestamps: RwLock::new(HashMap::new()),
        }
    }

    pub fn use_script(&self, url: &str) {
        let script = Script::new(url);
        log!("debug", "YouTube-Cipher", "Explicit player script URL set: {}", script.url);
        if let Ok(mut explicit) = self.explicit.write() {
            *explicit = Some(script);
        }
    }

    async fn ask(&self, app: &App, call: Call, with_proxy: bool) -> Result<Reply, String> {
        let proxy = if with_proxy { self.proxies.pick() } else { None };
        let started = Instant::now();
        let reply = app.net.request(&call.via(proxy.as_ref().map(Snapshot::proxy))).await;
        if let Some(proxy) = proxy {
            let (success, status) = reply.as_ref().map_or((false, 500), |reply| (!reply.failed(), reply.status));
            self.proxies.report(&proxy.url, success, status, started.elapsed());
        }
        reply
    }

    pub fn forget_timestamps(&self) {
        if let Ok(mut timestamps) = self.timestamps.write() {
            timestamps.clear();
        }
        log!("debug", "YouTube-Cipher", "Cleared STS cache (12h interval)");
    }

    pub async fn script(&self, app: &App) -> Result<Option<String>, String> {
        let explicit = self.explicit.read().ok().and_then(|script| script.clone());
        if let Some(script) = explicit.as_ref().filter(|script| script.fresh()) {
            return Ok(Some(script.url.clone()));
        }
        let mut current = self.script.lock().await;
        if let Some(script) = current.as_ref().filter(|script| script.fresh()) {
            return Ok(Some(script.url.clone()));
        }
        if explicit.is_none()
            && let Some(url) = app.credentials.get(SCRIPT_KEY).as_ref().and_then(filled)
        {
            let script = Script::new(url);
            *current = Some(script.clone());
            return Ok(Some(script.url));
        }
        let Some(url) = self.script_from_watch_page(app).await? else {
            log!(
                "warn",
                "YouTube-Cipher",
                "Failed to obtain player script URL. Cipher manager might not function correctly."
            );
            return Ok(None);
        };
        let script = Script::new(&url);
        log!("debug", "YouTube-Cipher", "Obtained player script from watch page: {}", script.url);
        *current = Some(script.clone());
        Ok(Some(script.url))
    }

    async fn script_from_watch_page(&self, app: &App) -> Result<Option<String>, String> {
        let call = Call::get("https://www.youtube.com/watch?v=dQw4w9WgXcQ").header("User-Agent", WATCH_AGENT);
        let reply = self.ask(app, call, true).await?;
        if reply.status == 429 {
            log!(
                "warn",
                "YouTube-Cipher",
                "Watch page returned 429, attempting fallback endpoints for player script..."
            );
            if let Some(url) = self.script_from_fallbacks(app).await {
                return Ok(Some(url));
            }
        }
        if reply.failed() || reply.text().is_empty() {
            let reason = reply.error.unwrap_or_else(|| format!("Status {}", reply.status));
            return Err(format!("Failed to fetch watch page for player script: {reason}"));
        }
        let Some(path) = script_in(reply.text()) else {
            log!("warn", "YouTube-Cipher", "Could not find jsUrl in watch page. Player script fetching failed.");
            return Ok(None);
        };
        Ok(Some(format!("https://www.youtube.com{}", english_script(path))))
    }

    async fn script_from_fallbacks(&self, app: &App) -> Option<String> {
        for page in FALLBACK_PAGES {
            for with_proxy in [true, false] {
                let call = Call::get(*page).header("User-Agent", FALLBACK_AGENT);
                let Ok(reply) = self.ask(app, call, with_proxy).await else { continue };
                if reply.failed() || !js::truthy(&reply.body) {
                    continue;
                }
                let content = if reply.body.is_string() { reply.text().to_owned() } else { js::stringify(&reply.body) };
                let path = script_in(&content)
                    .or_else(|| regex_captures!(r#"(/s/player/[^"]+\.js)"#, &content).map(|(_, path)| path));
                let Some(path) = path else { continue };
                let url = if path.starts_with("http") {
                    path.to_owned()
                } else {
                    format!("https://www.youtube.com{}", english_script(path))
                };
                log!(
                    "info",
                    "YouTube-Cipher",
                    "Obtained player script via fallback {page} (proxy={with_proxy}): {url}"
                );
                app.credentials.set(SCRIPT_KEY, url.clone().into(), LIFETIME_MS);
                return Some(url);
            }
        }
        log!("warn", "YouTube-Cipher", "All fallback endpoints failed to provide player script URL");
        None
    }

    async fn ask_own(&self, app: &App, path: &str, body: &Value) -> Option<Value> {
        let url = self.own.as_ref()?;
        let call = Call { max_retries: 1, ..Call::post(format!("{url}/{path}"), body.clone()) };
        let reason = match app.net.request(&call.plain().timeout(OWN_TIMEOUT_MS)).await {
            Ok(reply) if !reply.failed() => return Some(reply.body),
            Ok(reply) => reply.error.unwrap_or_else(|| reply.status.to_string()),
            Err(reason) => reason,
        };
        log!("warn", "YouTube-Cipher", "Own cipher service failed on /{path} ({reason}), asking the remote one");
        None
    }

    async fn ask_remote(&self, app: &App, remote: &str, path: &str, body: Value) -> Result<Reply, String> {
        let agent = format!("rustlink/{VERSION}");
        let mut call = Call::post(format!("{remote}/{path}"), body).header("User-Agent", agent).plain();
        if let Some(token) = &self.token {
            call = call.header("Authorization", token.as_str());
        }
        self.ask(app, call, true).await
    }

    fn remember(&self, script: &str, timestamp: &str) {
        if let Ok(mut timestamps) = self.timestamps.write() {
            timestamps.insert(script.to_owned(), timestamp.to_owned());
        }
    }

    pub async fn timestamp(&self, app: &App, script: &str) -> Result<String, String> {
        let known = self.timestamps.read().ok().and_then(|known| known.get(script).cloned());
        if let Some(timestamp) = known {
            return Ok(timestamp);
        }
        let key = format!("yt_sts_{script}");
        if let Some(stored) = app.credentials.get(&key).as_ref().and_then(filled) {
            self.remember(script, stored);
            return Ok(stored.to_owned());
        }
        let Some(remote) = &self.remote else {
            let timestamp = self.timestamp_from_script(app, script).await?;
            self.remember(script, &timestamp);
            app.credentials.set(&key, timestamp.clone().into(), LIFETIME_MS);
            return Ok(timestamp);
        };
        let body = serde_json::json!({"player_url": script});
        if let Some(own) = self.ask_own(app, "get_sts", &body).await
            && js::truthy(js::at(&own, "sts"))
        {
            let timestamp = js::to_text(js::at(&own, "sts"));
            self.remember(script, &timestamp);
            return Ok(timestamp);
        }
        log!("debug", "YouTube-Cipher", "Fetching STS via /get_sts: {script}");
        let reply = self.ask_remote(app, remote, "get_sts", body).await?;
        let timestamp = js::at(&reply.body, "sts");
        if reply.failed() || !js::truthy(timestamp) {
            let detail = detail(&reply);
            log!(
                "error",
                "YouTube-Cipher",
                "Failed to get STS from cipher service (Status: {}): {detail}",
                reply.status
            );
            return Err(format!("Failed to get STS: {detail}"));
        }
        let timestamp = js::to_text(timestamp);
        log!("debug", "YouTube-Cipher", "Received STS: {timestamp}");
        self.remember(script, &timestamp);
        Ok(timestamp)
    }

    async fn timestamp_from_script(&self, app: &App, script: &str) -> Result<String, String> {
        let reply = self.ask(app, Call::get(script), true).await?;
        if reply.failed() || reply.text().is_empty() {
            let reason = reply.error.unwrap_or_else(|| format!("Status {}", reply.status));
            let message = format!("Failed to fetch player script for timestamp: {reason}");
            log!("error", "YouTube-Cipher", "{message}");
            return Err(message);
        }
        match regex_captures!("(?:signatureTimestamp|sts):([0-9]+)", reply.text()) {
            Some((_, timestamp)) => {
                log!("debug", "YouTube-Cipher", "Extracted timestamp from player script: {timestamp}");
                Ok(timestamp.to_owned())
            }
            None => {
                let message = format!("Timestamp not found in player script: {script}");
                log!("error", "YouTube-Cipher", "{message}");
                Err(message)
            }
        }
    }

    pub async fn unscramble(&self, app: &App, scrambled: Scrambled<'_>, script: &str) -> Result<String, String> {
        let Some(remote) = &self.remote else {
            return Err(String::from("Remote cipher URL is not configured."));
        };
        let mut body = Map::new();
        let mut put = |name: &str, value: &str| body.insert(name.to_owned(), value.into());
        put("stream_url", scrambled.url);
        put("player_url", script);
        if let Some(signature) = scrambled.signature.filter(|text| !text.is_empty()) {
            put("encrypted_signature", signature);
            put("signature_key", scrambled.signature_key.filter(|key| !key.is_empty()).unwrap_or("sig"));
        }
        if let Some(n) = scrambled.n.filter(|n| !n.is_empty()) {
            put("n_param", n);
        }
        let body = Value::Object(body);
        if let Some(own) = self.ask_own(app, "resolve_url", &body).await
            && let Some(url) = filled(js::at(&own, "resolved_url"))
        {
            return Ok(url.to_owned());
        }
        log!("debug", "YouTube-Cipher", "Resolving URL via /resolve_url: {}", scrambled.url);
        log!("debug", "YouTube-Cipher", "Sending to cipher service for player {script}");
        let reply = self.ask_remote(app, remote, "resolve_url", body).await?;
        let resolved = filled(js::at(&reply.body, "resolved_url")).filter(|_| !reply.failed());
        let Some(resolved) = resolved else {
            let detail = detail(&reply);
            log!(
                "error",
                "YouTube-Cipher",
                "Failed to resolve URL via cipher service (Status: {}): {detail}",
                reply.status
            );
            return Err(format!("Failed to resolve URL: {detail}"));
        };
        log!("debug", "YouTube-Cipher", "Received from cipher service (Status: {}): {resolved}", reply.status);
        log!("debug", "YouTube-Cipher", "Resolved URL: {resolved}");
        Ok(resolved.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::{Site, app};

    const SCRIPT: &str = "https://www.youtube.com/s/player/abc/base.js";

    fn cipher(remote: Option<&Site>, own: Option<&Site>, proxies: Value) -> Cipher {
        let url = remote.map(|site| format!("{}/api/", site.address));
        let config = json!({"cipher": {"url": url, "token": "key"}});
        let own = own.map(|site| site.address.clone());
        Cipher { own, ..Cipher::new(&config, Arc::new(Proxies::new(&proxies))) }
    }

    fn scrambled(url: &str) -> Scrambled<'_> {
        Scrambled { url, signature: Some("abc"), signature_key: None, n: Some("n1") }
    }

    fn failed(error: std::io::Error) -> String {
        error.to_string()
    }

    #[tokio::test]
    async fn the_own_service_answers_before_the_remote_one() -> Result<(), String> {
        let own = [("/get_sts", 200, json!({"sts": "1"})), ("/resolve_url", 200, json!({"resolved_url": "own"}))];
        let (own, remote) = (Site::open(own.into()).await.map_err(failed)?, Site::open(vec![]).await.map_err(failed)?);
        let (app, cipher) = (app(), cipher(Some(&remote), Some(&own), Value::Null));
        assert_eq!(cipher.timestamp(&app, SCRIPT).await?, "1");
        assert_eq!(cipher.unscramble(&app, scrambled("u"), SCRIPT).await?, "own");
        assert!(remote.heard().is_empty());
        let asked = own.heard().pop().map(|heard| heard.text).unwrap_or_default();
        for part in [r#""encrypted_signature":"abc""#, r#""signature_key":"sig""#, r#""n_param":"n1""#] {
            assert!(asked.contains(part), "{asked}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_remote_service_answers_when_the_own_one_fails() -> Result<(), String> {
        let own = Site::open(vec![("/", 500, json!({}))]).await.map_err(failed)?;
        let remote =
            [("/api/get_sts", 200, json!({"sts": "2"})), ("/api/resolve_url", 200, json!({"resolved_url": "remote"}))];
        let remote = Site::open(remote.into()).await.map_err(failed)?;
        let (app, cipher) = (app(), cipher(Some(&remote), Some(&own), Value::Null));
        assert_eq!(cipher.timestamp(&app, SCRIPT).await?, "2");
        assert_eq!(cipher.unscramble(&app, scrambled("u"), SCRIPT).await?, "remote");
        assert_eq!((own.heard().len(), remote.heard().len()), (2, 2));
        Ok(())
    }

    #[tokio::test]
    async fn a_refusal_names_its_reason() -> Result<(), String> {
        let remote = Site::open(vec![("/api/", 400, json!({"message": "bad player"}))]).await.map_err(failed)?;
        let (app, asked) = (app(), cipher(Some(&remote), None, Value::Null));
        let refused = asked.timestamp(&app, SCRIPT).await;
        assert!(refused.is_err_and(|reason| reason.starts_with("Failed to get STS: ")));
        let refused = asked.unscramble(&app, scrambled("u"), SCRIPT).await;
        assert!(refused.is_err_and(|reason| reason.starts_with("Failed to resolve URL: ")));
        let refused = cipher(None, None, Value::Null).unscramble(&app, scrambled("u"), SCRIPT).await;
        assert_eq!(refused, Err(String::from("Remote cipher URL is not configured.")));
        Ok(())
    }

    #[tokio::test]
    async fn timestamps_are_kept_until_they_are_cleared() -> Result<(), String> {
        let remote = Site::open(vec![("/api/get_sts", 200, json!({"sts": "3"}))]).await.map_err(failed)?;
        let (app, cipher) = (app(), cipher(Some(&remote), None, Value::Null));
        cipher.timestamp(&app, SCRIPT).await?;
        cipher.timestamp(&app, SCRIPT).await?;
        assert_eq!(remote.heard().len(), 1);
        cipher.forget_timestamps();
        cipher.timestamp(&app, SCRIPT).await?;
        assert_eq!(remote.heard().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn without_a_service_the_script_gives_the_timestamp() -> Result<(), String> {
        let site =
            Site::open(vec![("/good.js", 200, "a,signatureTimestamp:20450,b".into()), ("/bad.js", 200, "a".into())]);
        let site = site.await.map_err(failed)?;
        let (app, cipher) = (app(), cipher(None, None, Value::Null));
        assert_eq!(cipher.timestamp(&app, &format!("{}/good.js", site.address)).await?, "20450");
        let bad = format!("{}/bad.js", site.address);
        assert_eq!(cipher.timestamp(&app, &bad).await, Err(format!("Timestamp not found in player script: {bad}")));
        Ok(())
    }

    #[tokio::test]
    async fn requests_go_through_the_proxy_and_count_for_its_health() -> Result<(), String> {
        let proxy = Site::open(vec![("/get_sts", 200, json!({"sts": "4"}))]).await.map_err(failed)?;
        let remote = Site::open(vec![]).await.map_err(failed)?;
        let (app, cipher) = (app(), cipher(Some(&remote), None, json!([proxy.address])));
        assert_eq!(cipher.timestamp(&app, SCRIPT).await?, "4");
        assert!(proxy.heard().iter().all(|heard| heard.target.starts_with(&remote.address)));
        assert!(remote.heard().is_empty());
        assert!(cipher.unscramble(&app, scrambled("u"), SCRIPT).await.is_err());
        let health = cipher.proxies.pick().map(|proxy| proxy.to_json()).unwrap_or_default();
        assert_eq!(js::at(&health, "failures"), &json!(1));
        assert_eq!(js::at(&health, "score"), &json!(90));
        Ok(())
    }

    #[tokio::test]
    async fn an_explicit_script_wins_and_becomes_a_full_address() -> Result<(), String> {
        let (app, cipher) = (app(), cipher(None, None, Value::Null));
        cipher.use_script("/s/player/xyz/base.js");
        assert_eq!(cipher.script(&app).await?.as_deref(), Some("https://www.youtube.com/s/player/xyz/base.js"));
        Ok(())
    }
}
