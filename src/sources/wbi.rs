use std::sync::Mutex;

use md5::{Digest, Md5};
use serde_json::Value;

use crate::app::App;
use crate::js;
use crate::net::Call;

const HOUR_MS: i64 = 60 * 60 * 1000;
const STORED_AS: &str = "bilibili_wbi_keys";
const KEY_ORDER: [usize; 32] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29, 28, 14, 39, 12, 38,
    41, 13,
];

pub const NAV: &str = "https://api.bilibili.com/x/web-interface/nav";

#[derive(Default)]
pub struct Wbi {
    key: Mutex<Option<(String, i64)>>,
}

fn file_stem(url: &str) -> &str {
    let name = url.rsplit('/').next().unwrap_or_default();
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn mixed(image: &str, sub: &str) -> String {
    let raw: Vec<char> = [file_stem(image), file_stem(sub)].concat().chars().collect();
    KEY_ORDER.iter().filter_map(|index| raw.get(*index)).collect()
}

fn signed(params: &[(&str, String)], key: &str, seconds: i64) -> String {
    let mut params = params.to_vec();
    params.push(("wts", seconds.to_string()));
    params.sort_by_key(|(name, _)| *name);
    let pairs = params.iter().map(|(name, value)| {
        let value: String = value.chars().filter(|c| !"!'()*".contains(*c)).collect();
        format!("{}={}", js::encode_uri_component(name), js::encode_uri_component(&value))
    });
    let query = pairs.collect::<Vec<_>>().join("&");
    let digest: String = Md5::digest(format!("{query}{key}")).iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{query}&w_rid={digest}")
}

impl Wbi {
    fn keep(&self, key: &str) {
        if let Ok(mut known) = self.key.lock() {
            *known = Some((key.to_owned(), js::now_ms() + HOUR_MS));
        }
    }

    async fn key(&self, app: &App, nav: &Call) -> Result<String, String> {
        let known = self.key.lock().ok().and_then(|known| known.clone());
        if let Some((key, until)) = known
            && js::now_ms() < until
        {
            return Ok(key);
        }
        if let Some(key) = app.credentials.get(STORED_AS).as_ref().and_then(Value::as_str).filter(|key| !key.is_empty())
        {
            self.keep(key);
            return Ok(key.to_owned());
        }
        let reply = app.net.request(nav).await?;
        let url = |name: &str| js::at(&reply.body, "data.wbi_img").get(name).and_then(Value::as_str);
        let (Some(image), Some(sub), None) = (url("img_url"), url("sub_url"), &reply.error) else {
            return Err(format!("Failed to fetch WBI keys: {}", reply.error.as_deref().unwrap_or("No data")));
        };
        let key = mixed(image, sub);
        self.keep(&key);
        app.credentials.set(STORED_AS, key.as_str().into(), HOUR_MS);
        Ok(key)
    }

    pub async fn sign(&self, app: &App, nav: &Call, params: &[(&str, String)]) -> Result<String, String> {
        let key = self.key(app, nav).await?;
        Ok(signed(params, &key, (js::now_ms() as f64 / 1000.0).round() as i64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_signed_like_the_documented_example() {
        let key = mixed(
            "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
            "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png",
        );
        assert_eq!(key, "ea1db124af3c7062474693fa704f4ff8");
        let params = [("foo", String::from("114")), ("bar", String::from("514")), ("zab", String::from("1919810"))];
        let expected = "bar=514&foo=114&wts=1702204169&zab=1919810&w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4";
        assert_eq!(signed(&params, &key, 1_702_204_169), expected);
    }
}
