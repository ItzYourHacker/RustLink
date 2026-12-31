use futures_util::FutureExt;
use serde_json::{Value, json};

use super::{Provider, Wanted};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::sources::wbi::{NAV, Wbi};
use crate::sources::{Loaded, Task, empty};
use crate::track::number;

#[derive(Default)]
pub struct Bilibili {
    wbi: Wbi,
}

impl Bilibili {
    async fn subtitles(&self, app: &App, identifier: &str) -> Loaded {
        let id = identifier.split("?p=").next().filter(|id| !id.is_empty()).unwrap_or(identifier);
        let video =
            app.net.request(&Call::get(format!("https://api.bilibili.com/x/web-interface/view?bvid={id}"))).await?.body;
        let cid = js::at(&video, "data.cid");
        if js::at(&video, "code") != 0 || !js::truthy(js::at(&video, "data.aid")) || !js::truthy(cid) {
            return Ok(empty());
        }
        let query = self.wbi.sign(app, &Call::get(NAV), &[("bvid", id.to_owned()), ("cid", js::to_text(cid))]).await?;
        let player =
            app.net.request(&Call::get(format!("https://api.bilibili.com/x/player/wbi/v2?{query}"))).await?.body;
        let url = js::at(&player, "data.subtitle.subtitles.0.subtitle_url").as_str().filter(|url| !url.is_empty());
        let Some(url) = url.filter(|_| js::at(&player, "code") == 0) else { return Ok(empty()) };
        let url = if url.starts_with("//") { format!("https:{url}") } else { url.to_owned() };
        let file = app.net.request(&Call::get(url)).await?.body;
        let Some(lines) = js::at(&file, "body").as_array() else { return Ok(empty()) };
        let lines = lines.iter().map(|line| {
            let time = |name: &str| js::at(line, name).as_f64().unwrap_or(f64::NAN);
            json!({
                "time": number((time("from") * 1000.0).floor()),
                "duration": number(((time("to") - time("from")) * 1000.0).floor()),
                "text": js::at(line, "content")
            })
        });
        let lines: Vec<Value> = lines.collect();
        Ok(json!({"loadType": "lyrics", "data": {"name": "Bilibili CC", "synced": true, "lines": lines}}))
    }
}

impl Provider for Bilibili {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            if wanted.info.source_name != "bilibili" || wanted.info.identifier.is_empty() {
                return Ok(empty());
            }
            Ok(self.subtitles(app, &wanted.info.identifier).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Bilibili lyrics failed: {reason}");
                empty()
            }))
        }
        .boxed()
    }
}
