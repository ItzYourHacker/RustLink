use futures_util::future::try_join_all;
use url::Url;

use crate::app::App;
use crate::js;
use crate::net::Call;

const KEY: &str = "AIzaSyDLEeFI5OtFBwYBIoK_jj5m32rZK5CkCXA";
const ENDPOINT: &str = "https://translate-pa.googleapis.com/v1/translate";

pub async fn text(app: &App, text: &str, from: &str, to: &str) -> Result<String, String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let key = std::env::var("GOOGLE_TRANSLATE_KEY").ok().filter(|key| !key.is_empty());
    let mut url = Url::parse(ENDPOINT).map_err(|reason| reason.to_string())?;
    url.query_pairs_mut()
        .append_pair("params.client", "gtx")
        .append_pair("dataTypes", "TRANSLATION")
        .append_pair("key", key.as_deref().unwrap_or(KEY))
        .append_pair("query.sourceLanguage", from)
        .append_pair("query.targetLanguage", to)
        .append_pair("query.text", text);
    let reply = app.net.request(&Call::get(url).http1()).await?;
    let translation =
        js::at(&reply.body, "translation").as_str().filter(|text| reply.status == 200 && !text.is_empty());
    translation.map(str::to_owned).ok_or_else(|| format!("Translate failed: {}", reply.status))
}

pub async fn many(app: &App, texts: &[String], from: &str, to: &str) -> Result<Vec<String>, String> {
    try_join_all(texts.iter().map(|value| text(app, value, from, to))).await
}
