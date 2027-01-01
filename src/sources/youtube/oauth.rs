use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, Reply};
use crate::sources::youtube::YouTube;

pub const TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token";
const CLIENT_ID: &str = "861556708454-d6dlm3lh05idd8npek18k6be8ba3oc68.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "SboVhoG9s0rNafixCSGGKXAT";
const SCOPES: &str = "http://gdata.youtube.com https://www.googleapis.com/auth/youtube";
const DEVICE_URL: &str = "https://www.youtube.com/o/oauth2/device/code";
const RULE: &str = "\x1b[33m==================================================================\x1b[0m";
const CACHE_KEY: &str = "yt_access_token";
const SAVED_KEY: &str = "yt_refresh_token";
const RETRY_AFTER: Duration = Duration::from_secs(60);
const EARLY_MS: i64 = 30_000;
const REST_MS: i64 = 30 * 60 * 1000;
const ATTEMPTS: usize = 3;

#[derive(Default)]
struct State {
    refresh_tokens: Vec<String>,
    index: usize,
    access: Option<(String, i64)>,
    resting: HashMap<usize, i64>,
}

impl State {
    fn is_resting(&self, index: usize) -> bool {
        self.resting.get(&index).is_some_and(|until| *until > js::now_ms())
    }

    fn is_usable(&self, index: usize) -> bool {
        !self.is_resting(index) && self.refresh_tokens.get(index).is_some_and(|token| !token.is_empty())
    }

    fn pick(&mut self) -> bool {
        let count = self.refresh_tokens.len();
        let usable = (0..count).map(|step| (self.index + step) % count).find(|index| self.is_usable(*index));
        if let Some(index) = usable.filter(|index| *index != self.index) {
            self.index = index;
            self.access = None;
        }
        usable.is_some()
    }
}

pub struct OAuth(Mutex<State>);

fn cache_key(refresh_token: &str) -> String {
    let mark: String = Sha256::digest(refresh_token).iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    format!("{CACHE_KEY}:{mark}")
}

pub async fn refresh(app: &App, token: &str) -> Result<Reply, String> {
    let body = json!({
        "client_id": CLIENT_ID,
        "client_secret": CLIENT_SECRET,
        "refresh_token": token,
        "grant_type": "refresh_token"
    });
    app.net.request(&Call::post(TOKEN_URL, body)).await
}

pub fn configured_tokens(youtube: &Value) -> Vec<String> {
    let settings = js::at(youtube, "clients.settings").as_object();
    let token = settings
        .into_iter()
        .flatten()
        .map(|(_, client)| js::at(client, "refreshToken"))
        .find(|token| js::truthy(token));
    match token {
        Some(Value::Array(list)) => list.iter().filter_map(|token| token.as_str().map(str::to_owned)).collect(),
        Some(token) => vec![js::to_text(token)],
        None => Vec::new(),
    }
}

#[derive(Debug, PartialEq)]
enum Poll {
    Wait { extra: u64 },
    Granted(String),
}

fn say(lines: &[&str]) {
    for line in lines {
        log!("info", "OAuth", "{line}");
    }
}

fn described(reply: &Reply) -> Option<&str> {
    js::at(&reply.body, "error_description").as_str().filter(|text| !text.is_empty())
}

fn read_poll(reply: &Reply) -> Result<Poll, String> {
    let error = js::at(&reply.body, "error");
    if reply.failed() || js::truthy(error) {
        return match error.as_str() {
            Some("authorization_pending") => Ok(Poll::Wait { extra: 0 }),
            Some("slow_down") => Ok(Poll::Wait { extra: 5 }),
            Some("expired_token") => Err(String::from("Authorization code expired.")),
            Some("access_denied") => Err(String::from("Access denied.")),
            _ => {
                let reason = described(reply).or(reply.error.as_deref()).unwrap_or("Unknown error");
                Err(format!("Error during polling: {reason}"))
            }
        };
    }
    let token = js::at(&reply.body, "refresh_token").as_str();
    let token = token.ok_or_else(|| String::from("Refresh token missing from OAuth response."))?;
    Ok(Poll::Granted(token.to_owned()))
}

async fn poll_for_token(app: &App, device_code: &str, interval: f64) -> Result<String, String> {
    let body = json!({
        "client_id": CLIENT_ID,
        "client_secret": CLIENT_SECRET,
        "code": device_code,
        "grant_type": "http://oauth.net/grant_type/device/1.0"
    });
    say(&["Waiting for you to sign in..."]);
    loop {
        let extra = match app.net.request(&Call::post(TOKEN_URL, body.clone())).await {
            Ok(reply) => match read_poll(&reply)? {
                Poll::Granted(token) => return Ok(token),
                Poll::Wait { extra } => extra,
            },
            Err(_) => 0,
        };
        let pause = Duration::try_from_secs_f64(interval).unwrap_or_default();
        tokio::time::sleep(pause + Duration::from_secs(extra)).await;
    }
}

async fn acquire_refresh_token(app: &App) -> Result<String, String> {
    let body = json!({"client_id": CLIENT_ID, "scope": SCOPES});
    let reply = app.net.request(&Call::post(DEVICE_URL, body)).await?;
    let text = |name: &str| js::at(&reply.body, name).as_str();
    let refused = reply.failed() || js::truthy(js::at(&reply.body, "error"));
    let codes = text("device_code").zip(text("user_code")).zip(text("verification_url")).filter(|_| !refused);
    let Some(((device_code, user_code), address)) = codes else {
        let reason = reply.error.as_deref().or(described(&reply)).unwrap_or("Invalid response");
        return Err(format!("Error obtaining device code: {reason}"));
    };
    say(&[
        RULE,
        "\x1b[1m\x1b[31mALERT: DO NOT USE YOUR MAIN GOOGLE ACCOUNT! USE A SECONDARY OR BURNER ACCOUNT ONLY!\x1b[0m",
        "\x1b[36mTo authorize, visit the following URL in your browser:\x1b[0m",
        &format!("\x1b[1m\x1b[32mURL: {address}\x1b[0m"),
        &format!("\x1b[36mAnd enter the code: \x1b[1m\x1b[37m{user_code}\x1b[0m"),
        RULE,
    ]);
    let interval = js::at(&reply.body, "interval").as_f64().unwrap_or(5.0);
    poll_for_token(app, device_code, interval).await
}

async fn keep(app: &App, youtube: &YouTube, token: &str) {
    app.credentials.set(SAVED_KEY, token.into(), 0);
    app.credentials.save();
    youtube.change_settings(Some(token), None).await;
}

pub async fn sign_in(app: &App) {
    let Some(youtube) = app.sources.youtube(app).await else {
        log!("error", "OAuth", "YouTube sign-in needs sources.youtube.enabled.");
        return;
    };
    if youtube.oauth.access_token(app).await.is_some() {
        log!("info", "OAuth", "Already signed in to YouTube.");
        return;
    }
    let token = loop {
        match acquire_refresh_token(app).await {
            Ok(token) => break token,
            Err(reason) => log!("warn", "OAuth", "YouTube sign-in failed: {reason} Trying again in a minute."),
        }
        tokio::time::sleep(RETRY_AFTER).await;
    };
    keep(app, youtube, &token).await;
    if app.enabled("cache.diskEnabled") {
        log!("info", "OAuth", "Signed in to YouTube. The login is saved and used from now on.");
    } else {
        log!("warn", "OAuth", "Signed in to YouTube, but cache.diskEnabled is off, so the login ends with this run.");
    }
}

impl OAuth {
    pub fn new(youtube: &Value) -> Self {
        Self::with_tokens(configured_tokens(youtube))
    }

    pub fn with_tokens(refresh_tokens: Vec<String>) -> Self {
        Self(Mutex::new(State { refresh_tokens, ..State::default() }))
    }

    pub async fn restore(&self, app: &App) {
        let saved = app.credentials.get(SAVED_KEY);
        let Some(saved) = saved.as_ref().and_then(Value::as_str) else { return };
        let mut state = self.0.lock().await;
        if !state.refresh_tokens.iter().any(|token| token == saved) {
            state.refresh_tokens.push(saved.to_owned());
        }
        log!("info", "OAuth", "Loaded the saved YouTube login.");
    }

    pub fn first_token(&self) -> Option<String> {
        self.0.try_lock().ok()?.refresh_tokens.iter().find(|token| !token.is_empty()).cloned()
    }

    pub async fn replace(&self, token: &str) {
        *self.0.lock().await = State { refresh_tokens: vec![token.to_owned()], ..State::default() };
    }

    pub async fn access_token(&self, app: &App) -> Option<String> {
        let mut state = self.0.lock().await;
        if !state.pick() {
            return None;
        }
        if let Some((token, until)) = &state.access
            && js::now_ms() < *until
        {
            return Some(token.clone());
        }
        let current = state.refresh_tokens.get(state.index).map(|token| cache_key(token)).unwrap_or_default();
        if let Some(cached) =
            app.credentials.get(&current).as_ref().and_then(Value::as_str).filter(|token| !token.is_empty())
        {
            return Some(cached.to_owned());
        }
        Self::renew(&mut state, app).await
    }

    pub async fn reject(&self, app: &App, token: &str) {
        let mut state = self.0.lock().await;
        if state.access.as_ref().is_some_and(|(known, _)| known == token) {
            state.access = None;
        }
        for key in state.refresh_tokens.iter().map(|token| cache_key(token)) {
            if app.credentials.get(&key).is_some_and(|cached| cached == token) {
                app.credentials.remove(&key);
            }
        }
    }

    pub async fn rest(&self, app: &App, token: &str) {
        let mut state = self.0.lock().await;
        let index = state.index;
        let Some(key) = state.refresh_tokens.get(index).map(|token| cache_key(token)) else { return };
        let is_current = state.access.as_ref().is_some_and(|(known, _)| known == token)
            || app.credentials.get(&key).is_some_and(|cached| cached == token);
        if is_current && !state.is_resting(index) {
            let (number, count, minutes) = (index + 1, state.refresh_tokens.len(), REST_MS / 60_000);
            log!("warn", "OAuth", "YouTube limits login {number} of {count}. Resting it for {minutes} minutes.");
            state.resting.insert(index, js::now_ms() + REST_MS);
            state.access = None;
        }
    }

    pub async fn is_limited(&self) -> bool {
        let state = self.0.lock().await;
        let mut logins = (0..state.refresh_tokens.len()).filter(|index| !state.refresh_tokens[*index].is_empty());
        logins.clone().next().is_some() && logins.all(|index| state.is_resting(index))
    }

    async fn renew(state: &mut State, app: &App) -> Option<String> {
        for _ in 0..state.refresh_tokens.len() {
            let current = state.refresh_tokens[state.index].clone();
            if state.is_usable(state.index) {
                for _ in 0..ATTEMPTS {
                    if let Ok(reply) = refresh(app, &current).await
                        && !reply.failed()
                        && let Some(token) = js::at(&reply.body, "access_token").as_str()
                        && let Some(seconds) = js::at(&reply.body, "expires_in").as_f64()
                    {
                        let lifetime = (seconds * 1000.0) as i64 - EARLY_MS;
                        state.access = Some((token.to_owned(), js::now_ms() + lifetime));
                        app.credentials.set(&cache_key(&current), token.into(), lifetime);
                        return Some(token.to_owned());
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            state.index = (state.index + 1) % state.refresh_tokens.len();
        }
        state.access = None;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[tokio::test]
    async fn a_saved_login_comes_after_a_configured_one() {
        let app = testing::app();
        app.credentials.set(SAVED_KEY, "saved".into(), 0);
        let empty = OAuth::new(&json!({"clients": {"settings": {"TV": {"refreshToken": [""]}}}}));
        empty.restore(&app).await;
        assert_eq!(empty.first_token().as_deref(), Some("saved"));
        let configured = OAuth::with_tokens(vec![String::from("configured")]);
        configured.restore(&app).await;
        assert_eq!(configured.0.lock().await.refresh_tokens, ["configured", "saved"]);
    }

    #[tokio::test]
    async fn a_rejected_access_token_is_not_used_again() {
        let app = testing::app();
        app.credentials.set(&cache_key("configured"), "old".into(), 60_000);
        let login = OAuth::with_tokens(vec![String::from("configured")]);
        assert_eq!(login.access_token(&app).await.as_deref(), Some("old"));
        login.reject(&app, "another").await;
        login.replace("new").await;
        assert_eq!(app.credentials.get(&cache_key("new")), None);
        login.replace("configured").await;
        assert_eq!(login.access_token(&app).await.as_deref(), Some("old"));
        login.reject(&app, "old").await;
        assert_eq!(app.credentials.get(&cache_key("configured")), None);
    }

    #[tokio::test]
    async fn a_limited_login_rests_and_the_next_one_takes_over() {
        let app = testing::app();
        for login in ["first", "second"] {
            app.credentials.set(&cache_key(login), format!("{login} access").into(), 60_000);
        }
        let logins = OAuth::with_tokens(vec![String::from("first"), String::from("second")]);
        assert_eq!(logins.access_token(&app).await.as_deref(), Some("first access"));
        logins.rest(&app, "first access").await;
        logins.rest(&app, "first access").await;
        assert_eq!(logins.access_token(&app).await.as_deref(), Some("second access"));
        assert!(!logins.is_limited().await);
        logins.rest(&app, "second access").await;
        assert_eq!(logins.access_token(&app).await, None);
        assert!(logins.is_limited().await);
    }

    fn reply(status: u16, body: Value) -> Reply {
        Reply { status, body, ..Reply::default() }
    }

    #[test]
    fn an_answer_to_a_device_code_means_wait_a_token_or_a_refusal() {
        let refused = |error: &str| read_poll(&reply(428, json!({"error": error})));
        assert_eq!(refused("authorization_pending"), Ok(Poll::Wait { extra: 0 }));
        assert_eq!(refused("slow_down"), Ok(Poll::Wait { extra: 5 }));
        assert_eq!(refused("access_denied"), Err(String::from("Access denied.")));
        assert_eq!(refused("expired_token"), Err(String::from("Authorization code expired.")));
        assert_eq!(refused("other"), Err(String::from("Error during polling: Unknown error")));
        let granted = reply(200, json!({"refresh_token": "token", "access_token": "short"}));
        assert_eq!(read_poll(&granted), Ok(Poll::Granted(String::from("token"))));
        let missing = Err(String::from("Refresh token missing from OAuth response."));
        assert_eq!(read_poll(&reply(200, json!({}))), missing);
    }
}
