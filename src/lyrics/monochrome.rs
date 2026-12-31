use std::sync::Mutex;

use futures_util::FutureExt;
use serde_json::{Value, json};

use super::{Provider, Wanted, plain_lines, time_first, timed_lines};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::sources::{Loaded, Task, empty};

const INSTANCES: &[&str] = &[
    "https://eu-central.monochrome.tf",
    "https://us-west.monochrome.tf",
    "https://arran.monochrome.tf",
    "https://api.monochrome.tf",
    "http://wolf.qqdl.site",
];
const REST_MS: i64 = 30_000;

struct Instance {
    url: String,
    score: i64,
    failed_at: i64,
}

#[derive(Default)]
struct Pool {
    instances: Vec<Instance>,
    next: usize,
}

pub struct Monochrome {
    pool: Mutex<Pool>,
}

impl Monochrome {
    pub fn new(config: &Value) -> Self {
        let configured = js::at(config, "instances").as_array();
        let urls: Vec<&str> =
            configured.map_or_else(|| INSTANCES.to_vec(), |urls| urls.iter().filter_map(Value::as_str).collect());
        let instance =
            |url: &str| Instance { url: url.strip_suffix('/').unwrap_or(url).to_owned(), score: 100, failed_at: 0 };
        Self { pool: Mutex::new(Pool { instances: urls.into_iter().map(instance).collect(), next: 0 }) }
    }

    fn pick(&self) -> Option<(usize, String)> {
        let mut pool = self.pool.lock().ok()?;
        let now = js::now_ms();
        let healthy = |instance: &Instance| instance.score > 0 || now - instance.failed_at > REST_MS;
        let mut usable: Vec<usize> =
            (0..pool.instances.len()).filter(|index| healthy(&pool.instances[*index])).collect();
        if usable.is_empty() {
            usable = (0..pool.instances.len()).collect();
        }
        let index = *usable.get(pool.next.checked_rem(usable.len())?)?;
        pool.next = pool.next.wrapping_add(1);
        Some((index, pool.instances[index].url.clone()))
    }

    fn score(&self, index: usize, change: i64, failed: bool) {
        if let Ok(mut pool) = self.pool.lock()
            && let Some(instance) = pool.instances.get_mut(index)
        {
            instance.score = (instance.score + change).clamp(0, 100);
            if failed {
                instance.failed_at = js::now_ms();
            }
        }
    }
}

impl Provider for Monochrome {
    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { self.pool.lock().is_ok_and(|pool| !pool.instances.is_empty()) }.boxed()
    }

    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            let info = wanted.info;
            let id = info.uri.as_deref().and_then(|uri| uri.rsplit('/').next()).unwrap_or_default();
            if info.source_name != "monochrome" || id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
                return Ok(empty());
            }
            let (index, base) = self.pick().ok_or("No instances available")?;
            let reply = match app.net.request(&Call::get(format!("{base}/lyrics?id={id}"))).await {
                Ok(reply) => reply,
                Err(reason) => {
                    self.score(index, -30, false);
                    log!("warn", "Lyrics", "Monochrome lyrics request failed: {reason}");
                    return Ok(empty());
                }
            };
            if reply.error.is_some() || reply.status != 200 || !js::truthy(&reply.body) {
                self.score(index, -20, true);
                return Ok(empty());
            }
            self.score(index, 5, false);
            let text = |path: &str| js::at(&reply.body, path).as_str().filter(|text| !text.is_empty());
            let (synced, lines) = match (text("lyrics.subtitles"), text("lyrics.lyrics")) {
                (Some(subtitles), _) => (true, timed_lines(subtitles)),
                (None, Some(lyrics)) => (false, time_first(plain_lines(lyrics))),
                (None, None) => (false, Vec::new()),
            };
            if lines.is_empty() {
                return Ok(empty());
            }
            let name = if info.title.is_empty() { id } else { &info.title };
            Ok(json!({
                "loadType": "lyrics",
                "data": {"name": name, "synced": synced, "lines": lines, "provider": "monochrome"}
            }))
        }
        .boxed()
    }
}
