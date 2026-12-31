use serde_json::{Value, json};

use crate::app::App;
use crate::js;
use crate::log;
use crate::sources::youtube::oauth::{self, OAuth};
use crate::web::{self, Request, Response};

fn masked(value: Option<&str>, shown: usize) -> Option<String> {
    let value = value.filter(|value| !value.is_empty())?;
    if value.chars().count() <= shown {
        return Some(String::from("***"));
    }
    Some(format!("{}...[hidden]", value.chars().take(shown).collect::<String>()))
}

fn field<'a>(body: &'a Value, name: &str) -> Result<Option<&'a str>, ()> {
    match body.get(name) {
        None => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text)),
        Some(_) => Err(()),
    }
}

async fn is_accepted(app: &App, token: &str) -> bool {
    OAuth::with_tokens(vec![token.to_owned()]).access_token(app).await.is_some()
}

async fn show(app: &App, request: &Request) -> Response {
    let youtube = app.sources.youtube(app).await;
    let live = youtube.map(|youtube| youtube.live_settings(app.cluster_enabled)).unwrap_or_default();
    let mut token = live.refresh_token;
    if app.cluster_enabled && token.is_none() {
        let configured = app.setting("sources.youtube.clients.settings.TV.refreshToken");
        let list = configured.as_array().map_or(std::slice::from_ref(configured), Vec::as_slice);
        token = list.iter().filter_map(Value::as_str).find(|token| !token.is_empty()).map(str::to_owned);
    }
    let valid = match &token {
        Some(token) if request.query("validate").as_deref() == Some("true") => Some(is_accepted(app, token).await),
        _ => None,
    };
    let report = json!({
        "refreshToken": masked(token.as_deref(), 7),
        "visitorData": masked(live.visitor.as_deref(), 10),
        "isConfigured": token.is_some(),
        "isValid": valid
    });
    web::json(request, 200, &report).await
}

async fn change(app: &App, request: &Request) -> Response {
    let body = &request.body;
    let fields = body.is_object().then(|| Ok::<_, ()>((field(body, "refreshToken")?, field(body, "visitorData")?)));
    let Some(Ok((token, visitor))) = fields else {
        return web::error(request, 400, "Bad Request", "Invalid parameters", false).await;
    };
    if token.is_none() && visitor.is_none() {
        let message = "At least one field (refreshToken or visitorData) must be provided.";
        return web::error(request, 400, "Bad Request", message, false).await;
    }
    if let Some(token) = token {
        log!("info", "API", "Sandboxing new YouTube refresh token for validation.");
        if !is_accepted(app, token).await {
            let reason = "Google rejected the refresh token (Invalid Grant or similar).";
            log!("warn", "API", "YouTube token validation failed: {reason}");
            let message = format!("Token validation failed: {reason}. No changes were applied.");
            return web::error(request, 403, "Forbidden", &message, false).await;
        }
        log!("info", "API", "YouTube refresh token validated successfully.");
    }
    log!("info", "API", "Updating local YouTube source.");
    let youtube = app.sources.youtube(app).await;
    if let Some(youtube) = youtube {
        youtube.change_settings(token, visitor).await;
    }
    let names = [token.map(|_| "refreshToken"), visitor.map(|_| "visitorData")];
    let report = json!({
        "message": "YouTube configuration updated successfully.",
        "workersUpdated": u8::from(youtube.is_some()),
        "fieldsUpdated": names.into_iter().flatten().collect::<Vec<_>>()
    });
    web::json(request, 200, &report).await
}

pub async fn config(app: &App, request: &Request) -> Response {
    if request.method == "PATCH" { change(app, request).await } else { show(app, request).await }
}

pub async fn token(app: &App, request: &Request) -> Response {
    let token = if request.method == "GET" {
        request.query("refreshToken")
    } else {
        js::at(&request.body, "refreshToken").as_str().map(str::to_owned)
    };
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return web::error(request, 400, "Bad Request", "Missing refreshToken parameter.", false).await;
    };
    let failure = match oauth::refresh(app, &token).await {
        Err(reason) => {
            log!("error", "API", "OAuth refresh failed: {reason}");
            reason
        }
        Ok(reply) => {
            let known =
                ["error_description", "error"].iter().map(|name| js::at(&reply.body, name)).any(Value::is_string);
            if reply.status == 200 && reply.error.is_none() && !(reply.body.is_object() && known) {
                let body = if reply.body.is_object() { reply.body } else { json!({"access_token": reply.body}) };
                return web::json(request, 200, &body).await;
            }
            let named = ["error_description", "error"].iter().filter_map(|name| js::at(&reply.body, name).as_str());
            let named = named.map(str::to_owned).find(|reason| !reason.is_empty());
            reply
                .error
                .filter(|reason| !reason.is_empty())
                .or(named)
                .unwrap_or_else(|| String::from("Failed to refresh token"))
        }
    };
    web::error(request, 500, "Internal Server Error", &failure, false).await
}
