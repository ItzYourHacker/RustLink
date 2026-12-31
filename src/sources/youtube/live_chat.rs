use std::time::Duration;

use serde_json::{Map, Value, json};

use super::YouTube;
use super::clients::{self, Client};
use super::proxies::Snapshot;
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::websocket::Socket;

const NEXT: &str = "https://youtubei.googleapis.com/youtubei/v1/next?prettyPrint=false";
const KEY: &str = "AIzaSyAO_FJ2SlqI87oz4cl9Sdr_LRIPvS6S8";
const USUAL_WAIT_MS: u64 = 5000;
const KINDS: [(&str, &str); 4] = [
    ("liveChatTextMessageRenderer", "text"),
    ("liveChatPaidMessageRenderer", "paid"),
    ("liveChatMembershipItemRenderer", "membership"),
    ("liveChatSponsorshipsGiftPurchaseAnnouncementRenderer", "gift"),
];
const FINISHED: u16 = 1000;
const FAILED: u16 = 1011;

struct Chat {
    client: &'static Client,
    continuation: String,
    key: String,
}

struct Poll {
    actions: Vec<Value>,
    wait: Duration,
    next: Option<String>,
}

fn runs(value: &Value) -> Option<String> {
    let runs = js::at(value, "runs").as_array()?;
    Some(runs.iter().map(|run| js::at(run, "text").as_str().unwrap_or_default()).collect())
}

fn first_text(candidates: [Option<String>; 3]) -> Option<String> {
    let last = candidates.last().cloned().flatten();
    candidates.into_iter().flatten().find(|text| !text.is_empty()).or(last)
}

fn put(map: &mut Map<String, Value>, name: &str, value: Option<Value>) {
    if let Some(value) = value.filter(|value| !value.is_null()) {
        map.insert(name.to_owned(), value);
    }
}

fn describe(action: &Value) -> Option<Value> {
    let item = js::at(action, "addChatItemAction.item");
    let (renderer, kind) =
        KINDS.iter().map(|(name, kind)| (js::at(item, name), kind)).find(|(renderer, _)| renderer.is_object())?;
    let copy = |path: &str| Some(js::at(renderer, path).clone());
    let simple = |path: &str| js::at(renderer, path).as_str().map(str::to_owned);
    let photo = js::at(renderer, "authorPhoto.thumbnails").as_array().and_then(|list| list.last());
    let badges = js::at(renderer, "authorBadges").as_array().map(|badges| {
        let tooltip = |badge| js::at(badge, "liveChatAuthorBadgeRenderer.tooltip").clone();
        badges.iter().map(tooltip).collect::<Vec<_>>().into()
    });
    let name = first_text([simple("authorName.simpleText"), runs(js::at(renderer, "headerPrimaryText")), None]);
    let message = first_text([
        runs(js::at(renderer, "message")),
        simple("headerSubtext.simpleText"),
        runs(js::at(renderer, "headerSubtext")),
    ]);
    let mut author = Map::new();
    put(&mut author, "name", name.map(Value::from));
    put(&mut author, "id", copy("authorExternalChannelId"));
    put(&mut author, "photo", photo.map(|photo| js::at(photo, "url").clone()));
    put(&mut author, "badges", badges);
    let mut shown = Map::from_iter([(String::from("type"), (*kind).into())]);
    put(&mut shown, "id", copy("id"));
    put(&mut shown, "timestamp", copy("timestampUsec"));
    shown.insert(String::from("author"), author.into());
    put(&mut shown, "message", message.map(Value::from));
    put(&mut shown, "amount", copy("purchaseAmountText.simpleText"));
    Some(shown.into())
}

fn read(body: &Value) -> Option<Poll> {
    let chat = Some(js::at(body, "continuationContents.liveChatContinuation")).filter(|chat| chat.is_object())?;
    let first = js::at(chat, "continuations.0");
    let next = ["invalidationContinuationData", "timedContinuationData"].iter().map(|name| js::at(first, name));
    let next = next.into_iter().find(|next| next.is_object()).unwrap_or(&Value::Null);
    let wait = js::at(next, "timeoutMs").as_u64().filter(|wait| *wait > 0).unwrap_or(USUAL_WAIT_MS);
    Some(Poll {
        actions: js::at(chat, "actions").as_array().into_iter().flatten().filter_map(describe).collect(),
        wait: Duration::from_millis(wait),
        next: js::at(next, "continuation").as_str().map(str::to_owned),
    })
}

impl YouTube {
    async fn ask(&self, app: &App, client: &Client, url: &str, field: &str, value: &str) -> Result<Value, String> {
        let proxy = self.proxies.pick();
        let body = json!({"context": client.context(&self.viewer(app, false)), field: value});
        let call =
            Call::post(url, body).header("User-Agent", client.agent).plain().via(proxy.as_ref().map(Snapshot::proxy));
        let reply = app.net.request(&call).await?;
        if reply.failed() || !js::truthy(&reply.body) {
            return Err(format!("Status {}", reply.status));
        }
        Ok(reply.body)
    }

    async fn open_chat(&self, app: &App, video: &str) -> Option<Chat> {
        let client = clients::find("Web")?;
        let asked = self.ask(app, client, NEXT, "videoId", video).await;
        let body = asked
            .inspect_err(|reason| {
                log!("error", "YouTube-LiveChat", "Failed to get next data for {video}: {reason}");
            })
            .ok()?;
        let chat = js::at(&body, "contents.twoColumnWatchNextResults.conversationBar.liveChatRenderer");
        let continuation = js::at(chat, "continuations.0.reloadContinuationData.continuation").as_str();
        let Some(continuation) = continuation.filter(|continuation| !continuation.is_empty()) else {
            log!("warn", "YouTube-LiveChat", "No live chat continuation found for {video}");
            return None;
        };
        let key = js::at(&body, "responseContext.serviceTrackingParams.0.serviceInfo.0.value").as_str();
        let key = key.filter(|key| !key.is_empty()).unwrap_or(KEY).to_owned();
        Some(Chat { client, continuation: continuation.to_owned(), key })
    }

    pub async fn live_chat(&self, app: &App, video: &str, socket: &Socket) {
        log!("info", "YouTube-LiveChat", "Streaming live chat for video: {video}");
        let Some(mut chat) = self.open_chat(app, video).await else {
            socket.close(FAILED, "Worker stream failed");
            return;
        };
        loop {
            let url = format!("https://www.youtube.com/youtubei/v1/live_chat/get_live_chat?key={}", chat.key);
            let poll = match self.ask(app, chat.client, &url, "continuation", &chat.continuation).await {
                Ok(body) => read(&body),
                Err(reason) => {
                    log!("warn", "YouTube-LiveChat", "Polling failed for {video}: {reason}");
                    None
                }
            };
            let Some(poll) = poll else { break };
            if !poll.actions.is_empty() {
                let message = js::stringify(&json!({"op": "actions", "actions": poll.actions}));
                if !socket.send_bytes(message.into()) {
                    return;
                }
            }
            tokio::time::sleep(poll.wait).await;
            match poll.next {
                Some(next) => chat.continuation = next,
                None => break,
            }
        }
        socket.close(FINISHED, "Stream finished");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_messages_are_described_like_the_original() -> Result<(), String> {
        let text = json!({"addChatItemAction": {"item": {"liveChatTextMessageRenderer": {
            "id": "1", "timestampUsec": "99", "authorName": {"simpleText": "Ann"}, "authorExternalChannelId": "UC",
            "authorPhoto": {"thumbnails": [{"url": "small"}, {"url": "large"}]},
            "authorBadges": [{"liveChatAuthorBadgeRenderer": {"tooltip": "Moderator"}}],
            "message": {"runs": [{"text": "hi "}, {"emoji": {}}, {"text": "all"}]}
        }}}});
        let gift = json!({"addChatItemAction": {"item": {"liveChatMembershipItemRenderer": {
            "id": "2", "headerPrimaryText": {"runs": [{"text": "Bob"}]}, "headerSubtext": {"simpleText": "Welcome"}
        }}}});
        let body = json!({"continuationContents": {"liveChatContinuation": {
            "continuations": [{"timedContinuationData": {"timeoutMs": 7000, "continuation": "next"}}],
            "actions": [text, {"other": {}}, gift]
        }}});
        let poll = read(&body).ok_or("no poll")?;
        assert_eq!((poll.wait.as_millis(), poll.next.as_deref()), (7000, Some("next")));
        let expected = json!([
            {"type": "text", "id": "1", "timestamp": "99",
             "author": {"name": "Ann", "id": "UC", "photo": "large", "badges": ["Moderator"]}, "message": "hi all"},
            {"type": "membership", "id": "2", "author": {"name": "Bob"}, "message": "Welcome"}
        ]);
        assert_eq!(Value::from(poll.actions), expected);
        Ok(())
    }
}
