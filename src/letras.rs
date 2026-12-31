use lazy_regex::regex_captures;
use serde_json::Value;

use crate::app::App;
use crate::js;
use crate::net::{Call, parse_json};

pub const SITE: &str = "https://www.letras.mus.br";

pub fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    js::at(value, path).as_str().filter(|text| !text.is_empty())
}

pub async fn fetch(app: &App, url: &str) -> Result<Option<String>, String> {
    let reply = app.net.request(&Call::get(url).http1()).await?;
    let body = js::truthy(&reply.body).then(|| js::to_text(&reply.body));
    Ok(body.filter(|_| reply.status == 200))
}

pub async fn songs(app: &App, query: &str) -> Result<Vec<Value>, String> {
    let query = js::encode_uri_component(query);
    let url = format!("https://solr.sscdn.co/letras/m1/?q={query}&wt=json&callback=LetrasSug");
    let Some(body) = fetch(app, &url).await? else { return Ok(Vec::new()) };
    let body = js::trim(&body);
    let found = match (body.find('('), body.rfind(')')) {
        (Some(start), Some(end)) if end > start => parse_json(&body[start + 1..end])?,
        _ => parse_json(body)?,
    };
    let is_song =
        |song: &&Value| js::at(song, "t") == "2" && text(song, "dns").is_some() && text(song, "url").is_some();
    Ok(js::at(&found, "response.docs").as_array().into_iter().flatten().filter(is_song).cloned().collect())
}

pub fn address(song: &Value) -> Option<String> {
    Some(format!("{SITE}/{}/{}/", text(song, "dns")?, text(song, "url")?))
}

pub fn page_song(html: &str) -> Value {
    let found = regex_captures!(r"_omq\.push\(\['ui/lyric',\s*(\{[\s\S]*?\})\s*,"i, html);
    found.and_then(|(_, song)| parse_json(song).ok()).unwrap_or_default()
}
