use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, Reply};

pub const TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token";
const CLIENT_ID: &str = "861556708454-d6dlm3lh05idd8npek18k6be8ba3oc68.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "SboVhoG9s0rNafixCSGGKXAT";
const SCOPES: &str = "http://gdata.youtube.com https://www.googleapis.com/auth/youtube";
const DEVICE_URL: &str = "https://www.youtube.com/o/oauth2/device/code";
const RULE: &str = "\x1b[33m==================================================================\x1b[0m";
const CACHE_KEY: &str = "yt_access_token";
const CACHED_TOKEN_MS: i64 = 3_500_000;
const EARLY_MS: i64 = 30_000;
const ATTEMPTS: usize = 3;

#[derive(Default)]
struct State {
    refresh_tokens: Vec<String>,
    index: usize,
    access: Option<(String, i64)>,
}

pub struct OAuth(Mutex<State>);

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
    loop {
        say(&["\x1b[35m>>> AWAITING...\x1b[0m waiting for token :P"]);
        let extra = match app.net.request(&Call::post(TOKEN_URL, body.clone())).await {
            Ok(reply) => match read_poll(&reply)? {
                Poll::Granted(token) => {
                    say(&[">>> TOKEN RECEIVED :)"]);
                    return Ok(token);
                }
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
    let token = poll_for_token(app, device_code, interval).await?;
    let example = json!({"sources": {"youtube": {
        "getOAuthToken": false,
        "clients": {"settings": {"TV": {"refreshToken": [token]}}}
    }}});
    let example = serde_json::to_string_pretty(&example).map_err(|error| error.to_string())?;
    say(&[
        RULE,
        "\x1b[1m\x1b[32mAuthorization granted successfully! :)\x1b[0m",
        RULE,
        "\x1b[36mCopy your Refresh Token and paste it in your \x1b[1mconfig.js\x1b[36m:\x1b[0m",
        &format!("\x1b[1m\x1b[37m{token}\x1b[0m"),
        RULE,
        "\x1b[1m\x1b[31mIMPORTANT:\x1b[0m",
        "\x1b[37mAfter pasting the token, you \x1b[1mMUST\x1b[37m set \x1b[33mgetOAuthToken\x1b[37m to \x1b[31mfalse\x1b[0m",
        "\x1b[37motherwise the server will keep trying to obtain a new token on every restart.\x1b[0m",
        "\x1b[33mExample JSON structure for your config.js:\x1b[0m",
        &format!("\x1b[32m{example}\x1b[0m"),
        &format!("{RULE}\n"),
    ]);
    Ok(token)
}

pub async fn sign_in(app: &App) -> bool {
    OAuth::new(app.setting("sources.youtube")).validate(app).await;
    match acquire_refresh_token(app).await {
        Ok(_) => true,
        Err(reason) => {
            log!("error", "OAuth", "YouTube OAuth token acquisition failed: {reason}");
            false
        }
    }
}

impl OAuth {
    pub fn new(youtube: &Value) -> Self {
        Self::with_tokens(configured_tokens(youtube))
    }

    pub fn with_tokens(refresh_tokens: Vec<String>) -> Self {
        Self(Mutex::new(State { refresh_tokens, ..State::default() }))
    }

    async fn validate(&self, app: &App) {
        if Self::renew(&mut *self.0.lock().await, app).await.is_none() {
            return;
        }
        say(&[
            RULE,
            "\x1b[1m\x1b[32mYOUR refreshtoken IS VALID :)\x1b[0m",
            "\x1b[37mPlease disable the \x1b[33mgetOAuthToken\x1b[37m option if you restarted by accident\x1b[0m",
            "\x1b[37mand didn't change it to \x1b[31mfalse\x1b[37m. If you want to get a second token\x1b[0m",
            "\x1b[37mfor fallback, follow the same steps and add \x1b[32m, \"\"\x1b[37m for this new token below.\x1b[0m",
            RULE,
        ]);
    }

    pub fn first_token(&self) -> Option<String> {
        self.0.try_lock().ok()?.refresh_tokens.iter().find(|token| !token.is_empty()).cloned()
    }

    pub async fn replace(&self, token: &str) {
        *self.0.lock().await = State { refresh_tokens: vec![token.to_owned()], ..State::default() };
    }

    pub async fn access_token(&self, app: &App) -> Option<String> {
        let mut state = self.0.lock().await;
        if state.refresh_tokens.iter().all(String::is_empty) && state.refresh_tokens.len() <= 1 {
            return None;
        }
        if let Some((token, until)) = &state.access
            && js::now_ms() < *until
        {
            return Some(token.clone());
        }
        if let Some(cached) =
            app.credentials.get(CACHE_KEY).as_ref().and_then(Value::as_str).filter(|token| !token.is_empty())
        {
            state.access = Some((cached.to_owned(), js::now_ms() + CACHED_TOKEN_MS));
            return Some(cached.to_owned());
        }
        Self::renew(&mut state, app).await
    }

    async fn renew(state: &mut State, app: &App) -> Option<String> {
        for _ in 0..state.refresh_tokens.len() {
            let current = state.refresh_tokens[state.index].clone();
            if !current.is_empty() {
                for _ in 0..ATTEMPTS {
                    if let Ok(reply) = refresh(app, &current).await
                        && !reply.failed()
                        && let Some(token) = js::at(&reply.body, "access_token").as_str()
                        && let Some(seconds) = js::at(&reply.body, "expires_in").as_f64()
                    {
                        let lifetime = (seconds * 1000.0) as i64 - EARLY_MS;
                        state.access = Some((token.to_owned(), js::now_ms() + lifetime));
                        app.credentials.set(CACHE_KEY, token.into(), lifetime);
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
