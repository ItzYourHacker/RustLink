use std::sync::Mutex as Plain;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::Method;
use lazy_regex::{regex_captures, regex_replace_all};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio::time::timeout;

use super::parse::{filled, first};
use super::sabr::decoded;
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, Payload, parse_json};
use crate::scripting::{Engine, Failure};

const NO_MINTER: &str = "PMD:Undefined";
const KEY: &str = "AIzaSyDyT5W0Jh49F30Pqqtyfdf7pDLFKLJoAnw";
const REQUEST_KEY: &str = "O43z0dpjhgX20SCx4KAo";
const SITE: &str = "https://www.youtube.com";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
const VERSION: &str = "2.20260706.00.00";
const IDLE: Duration = Duration::from_secs(10 * 60);
const LONGEST: Duration = Duration::from_secs(60);
const RECORD: &str = "po_tokens.jsonl";
const SCRIPTS: &[&str] =
    &[include_str!("../../../assets/scripts/browser.js"), include_str!("../../../assets/scripts/prover.js")];

pub struct Proof {
    pub token: String,
    pub visitor: String,
}

struct Challenge {
    program: String,
    name: String,
    interpreter: String,
}

#[derive(Default)]
struct Session {
    engine: Option<Engine>,
    visitor: Option<String>,
    trust: String,
}

#[derive(Default)]
pub struct Prover {
    session: Mutex<Session>,
    idle: Plain<Option<AbortHandle>>,
}

fn shown(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}

fn loose_json(text: &str) -> Option<Value> {
    let text = regex_replace_all!(r"\\x([0-9A-Fa-f]{2})", text, |_, code: &str| {
        u8::from_str_radix(code, 16).map(|code| char::from(code).to_string()).unwrap_or_default()
    });
    let text = regex_replace_all!(r",\s*([\]}])", &text, "$1");
    let text = regex_replace_all!(r"'((?:[^'\\]|\\[\s\S])*)'", &text, |_, inner: &str| {
        js::stringify(&Value::String(inner.replace("\\'", "'")))
    });
    let text = regex_replace_all!(r"([{,]\s*)([a-zA-Z0-9_$]+)\s*:", &text, "$1\"$2\":");
    let mut parsed: Value = serde_json::from_str(&text).ok()?;
    for value in parsed.as_object_mut()?.values_mut() {
        let nested = value.as_str().filter(|text| js::trim(text).starts_with(['{', '[']));
        if let Some(nested) = nested.and_then(|text| serde_json::from_str(text).ok()) {
            *value = nested;
        }
    }
    Some(parsed)
}

fn read_challenge(value: &Value) -> Option<Challenge> {
    let text = |name: &str| js::at(value, name).as_str().unwrap_or_default().to_owned();
    let interpreter = js::at(value, "interpreterUrl.privateDoNotAccessOrElseTrustedResourceUrlWrappedValue");
    Some(Challenge {
        program: Some(text("program")).filter(|program| !program.is_empty())?,
        name: text("globalName"),
        interpreter: interpreter.as_str()?.to_owned(),
    })
}

fn legacy_token(trust: &str, visitor: &str, seconds: u32) -> String {
    let (trust, visitor) = (decoded(&trust.into()), visitor.as_bytes());
    let length = 10 + trust.len() + visitor.len();
    let mut token = vec![0x22, (length - 2) as u8, 0x5a, 0xb3, 0, 1];
    token.extend(seconds.to_be_bytes());
    token.extend(trust);
    token.extend(visitor);
    for (index, byte) in token.iter_mut().enumerate().skip(4) {
        *byte ^= if index % 2 == 1 { 0xb3 } else { 0x5a };
    }
    URL_SAFE_NO_PAD.encode(token)
}

async fn keep(mut entry: Value) {
    let moment = crate::logger::iso_time(js::now_ms());
    if let Some(entry) = entry.as_object_mut() {
        entry.shift_insert(0, String::from("ts"), moment.into());
    }
    let options = tokio::fs::OpenOptions::new().create(true).append(true).open(RECORD).await;
    if let Ok(mut file) = options {
        let _ = file.write_all(format!("{}\n", js::stringify(&entry)).as_bytes()).await;
    }
}

fn page(url: &str) -> Call {
    let call = Call::get(url).header("accept", "*/*").header("accept-language", "en-US,en;q=0.7");
    call.header("user-agent", AGENT)
}

impl Session {
    async fn visitor_from_page(&self, app: &App) -> Option<String> {
        let found = match app.net.request(&Call::get(SITE).header("user-agent", AGENT)).await {
            Ok(reply) => regex_captures!(r#""VISITOR_DATA":"([^"]*)""#, reply.text())
                .map(|(_, visitor)| visitor.to_owned())
                .ok_or_else(|| String::from("Could not find visitorData in HTML")),
            Err(reason) => Err(reason),
        };
        found.inspect_err(|reason| log!("error", "PoToken", "Failed to fetch visitorData: {reason}")).ok()
    }

    async fn homepage_challenge(&mut self, app: &App) -> (Option<Value>, Option<Challenge>) {
        let reply = match app.net.request(&page(SITE)).await {
            Ok(reply) if !reply.failed() => reply,
            Ok(_) => return (None, None),
            Err(reason) => {
                log!("warn", "PoToken", "homepage-challenge: failed ({reason}), falling back");
                return (None, None);
            }
        };
        let html = reply.text();
        let mut settings = None;
        match regex_captures!(r"(?s)ytcfg\.set\((\{.+?\})\);", html) {
            Some((_, text)) => {
                settings = parse_json(text).ok();
                let visitor = settings.as_ref().and_then(|settings| {
                    let nested = js::at(settings, "INNERTUBE_CONTEXT.client.visitorData");
                    filled(js::at(settings, "VISITOR_DATA")).or_else(|| filled(nested))
                });
                if self.visitor.is_none() {
                    self.visitor = visitor.map(str::to_owned);
                }
            }
            None => log!("warn", "PoToken", "homepage-challenge: no ytcfg found"),
        }
        let Some((_, text)) = regex_captures!(r"window\.ytAtN\(\s*(\{[\s\S]*?\})\s*\)", html) else {
            log!("warn", "PoToken", "homepage-challenge: no ytAtN in page");
            return (settings, None);
        };
        let Some(data) = loose_json(text) else {
            log!("warn", "PoToken", "homepage-challenge: failed (invalid ytAtN payload), falling back");
            return (settings, None);
        };
        let challenge = read_challenge(js::at(first(&data, &["R", "r"]), "bgChallenge"));
        match challenge {
            Some(_) => log!("debug", "PoToken", "Using challenge from homepage (patched)"),
            None => log!("warn", "PoToken", "homepage-challenge: ytAtN payload missing bgChallenge"),
        }
        (settings, challenge)
    }

    async fn service_challenge(&mut self, app: &App) -> Result<Challenge, String> {
        if self.visitor.is_none() {
            self.visitor = self.visitor_from_page(app).await;
        }
        log!("debug", "PoToken", "Using challenge from /att/get (legacy fallback)");
        let visitor = self.visitor.clone().unwrap_or_default();
        let client = json!({"clientName": "WEB", "clientVersion": VERSION, "visitorData": visitor});
        let body = json!({"context": {"client": client}, "engagementType": "ENGAGEMENT_TYPE_UNBOUND"});
        let call = Call::post(format!("{SITE}/youtubei/v1/att/get?key={KEY}"), body)
            .header("user-agent", AGENT)
            .header("x-goog-api-key", KEY)
            .header("x-youtube-client-name", "1")
            .header("x-youtube-client-version", VERSION)
            .plain();
        let (reply, bytes) = app.net.bytes(&call).await?;
        let text = String::from_utf8_lossy(&bytes);
        let body: Value = serde_json::from_str(&text).map_err(|_| {
            format!("Failed to parse attestation response (Status {}): {}", reply.status, shown(&text, 500))
        })?;
        read_challenge(js::at(&body, "bgChallenge"))
            .ok_or_else(|| format!("No bgChallenge in response: {}", shown(&text, 500)))
    }

    async fn start(&mut self, app: &App) -> Result<(), Failure> {
        log!("debug", "PoToken", "Fetching attestation challenge...");
        let (settings, challenge) = self.homepage_challenge(app).await;
        let challenge = match challenge {
            Some(challenge) => challenge,
            None => self.service_challenge(app).await?,
        };
        log!("debug", "PoToken", "Fetching interpreter from: {}", challenge.interpreter);
        let (_, interpreter) = app.net.bytes(&Call::get(format!("https:{}", challenge.interpreter))).await?;
        if interpreter.is_empty() {
            return Err(Failure::from(String::from("Could not load BotGuard VM")));
        }
        log!("debug", "PoToken", "Creating BotGuard client...");
        let engine = Engine::start("proof", SCRIPTS, None)?;
        let site = format!("{SITE}/");
        let request = json!([{
            "page": {"url": site, "referrer": site, "userAgent": AGENT},
            "settings": settings,
            "interpreter": String::from_utf8_lossy(&interpreter),
            "program": challenge.program,
            "name": challenge.name
        }]);
        let answer = engine.call("prover.open", request).await?;
        log!("debug", "PoToken", "Generating snapshot and creating minter...");
        let proof = Payload::Text(js::stringify(&json!([REQUEST_KEY, answer])));
        let call = Call { payload: proof, ..Call::new(Method::POST, format!("{SITE}/api/jnn/v1/GenerateIT")) }
            .header("content-type", "application/json+protobuf")
            .header("x-goog-api-key", KEY)
            .header("x-user-agent", "grpc-web-javascript/0.1")
            .header("user-agent", AGENT)
            .plain();
        let (answered, bytes) = app.net.bytes(&call).await?;
        let text = String::from_utf8_lossy(&bytes);
        let reply = parse_json(&text)?;
        let at = |index: usize| reply.get(index).and_then(Value::as_str);
        let trust = at(0).or_else(|| at(3)).filter(|token| !token.is_empty());
        let Some(trust) = trust else {
            let length = answer.as_str().unwrap_or_default().len();
            log!(
                "debug",
                "PoToken",
                "No integrity token for a snapshot of {length} characters (Status {}): {}",
                answered.status,
                shown(&js::stringify(&reply), 300)
            );
            return Err(Failure::from(String::from("Could not get integrity token")));
        };
        log!("debug", "PoToken", "IntegrityToken retrieved. Length: {}", trust.len());
        engine.call("prover.trust", json!([trust])).await?;
        trust.clone_into(&mut self.trust);
        self.engine = Some(engine);
        log!("debug", "PoToken", "Initialization complete");
        Ok(())
    }

    fn reset(&mut self) {
        log!("debug", "PoToken", "Resetting PoTokenManager state");
        *self = Self::default();
    }

    async fn prepare(&mut self, app: &App, visitor: Option<&str>) -> Result<(), Failure> {
        if let (Some(old), Some(new)) = (self.visitor.as_deref(), visitor)
            && old != new
        {
            let (old, new) = (shown(old, 10), shown(new, 10));
            log!("debug", "PoToken", "VisitorData changed (old: {old}..., new: {new}...). Resetting.");
            self.reset();
        }
        if self.engine.is_some() {
            return Ok(());
        }
        log!("debug", "PoToken", "Initializing BotGuard...");
        self.visitor = visitor.map(str::to_owned).or(self.visitor.take());
        let known = self.visitor.as_deref().map(|visitor| shown(visitor, 20));
        let known = known.unwrap_or_else(|| String::from("(none, will extract from homepage)"));
        log!("debug", "PoToken", "VisitorData: {known}...");
        if let Err(failure) = self.start(app).await {
            if !failure.message.contains(NO_MINTER) {
                return Err(failure);
            }
            log!("debug", "PoToken", "The guard script gave no minter. Trying once more...");
            self.reset();
            self.visitor = visitor.map(str::to_owned);
            self.start(app).await?;
        }
        log!("debug", "PoToken", "BotGuard initialization with NativeDOM complete");
        Ok(())
    }

    async fn mint(&mut self, app: &App, id: &str, visitor: Option<&str>) -> Result<Proof, Failure> {
        let known = visitor.is_some();
        log!("debug", "PoToken", "Generating token for videoId: {id} with existingVisitorData: {known}");
        self.prepare(app, visitor).await?;
        let (Some(engine), Some(visitor)) = (&self.engine, self.visitor.clone()) else {
            return Err(Failure::from(String::from("Minter not initialized properly.")));
        };
        let token = engine.call("prover.mint", json!([id])).await?;
        let token = token.as_str().unwrap_or_default().to_owned();
        log!("debug", "PoToken", "ContentPoToken generated. Length: {}", token.len());
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as u32;
        let legacy = legacy_token(&self.trust, &visitor, seconds);
        log!("debug", "PoToken", "LegacyPoToken generated. Length: {}", legacy.len());
        keep(json!({
            "videoId": id,
            "visitorData": visitor,
            "poToken": token,
            "legacyPoToken": legacy,
            "integrityToken": format!("{}...", shown(&self.trust, 20))
        }))
        .await;
        Ok(Proof { token, visitor })
    }
}

impl Prover {
    pub async fn generate(&self, app: &App, id: &str, visitor: Option<&str>) -> Option<Proof> {
        let mut session = self.session.lock().await;
        let minted = timeout(LONGEST, session.mint(app, id, visitor.filter(|visitor| !visitor.is_empty()))).await;
        match minted.unwrap_or_else(|_| Err(Failure::from(String::from("The guard script did not finish")))) {
            Ok(proof) => {
                self.rest_later(app);
                Some(proof)
            }
            Err(Failure { message, stack }) => {
                log!("error", "PoToken", "Failed to generate token for {id}: {message}");
                let stack = stack.map(|stack| format!("Error: {message}\n{stack}"));
                keep(json!({"videoId": id, "error": message, "stack": stack})).await;
                session.reset();
                None
            }
        }
    }

    pub async fn reset(&self) {
        self.session.lock().await.reset();
        self.set_timer(None);
    }

    fn set_timer(&self, timer: Option<AbortHandle>) {
        if let Ok(mut idle) = self.idle.lock()
            && let Some(old) = std::mem::replace(&mut *idle, timer)
        {
            old.abort();
        }
    }

    fn rest_later(&self, app: &App) {
        let app = app.handle();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(IDLE).await;
            if let Some(app) = app.upgrade() {
                log!("debug", "PoToken", "Idle timeout reached. Cleaning up NativeDOM resources.");
                app.prover.session.lock().await.reset();
            }
        });
        self.set_timer(Some(timer.abort_handle()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERPRETER: &str = "
        this.guard = {
            a: async (program, ready) => {
                const frame = document.createElement('iframe')
                const canvas = document.createElement('canvas')
                const seen = [
                    program,
                    navigator.platform,
                    window.innerWidth,
                    frame.contentWindow.navigator.userAgent.includes('Chrome/150'),
                    canvas.width,
                    `${document}`,
                    'onclick' in window,
                    yt.config_.FLAG
                ]
                ready((done, [, , output]) => {
                    output.push(async (trust) => async (identifier) => Uint8Array.from([...identifier, trust.length]))
                    setTimeout(done, 5, seen.join('|'))
                }, () => {}, () => {}, () => {})
                return [undefined]
            }
        }
    ";

    #[tokio::test]
    async fn a_guard_script_sees_a_browser_and_makes_tokens() -> Result<(), Failure> {
        let engine = Engine::start("proof", SCRIPTS, None)?;
        let page =
            json!({"url": "https://www.youtube.com/", "referrer": "https://www.youtube.com/", "userAgent": AGENT});
        let request = |interpreter: &str| {
            json!([{
                "page": page,
                "settings": {"FLAG": "on"},
                "interpreter": interpreter,
                "program": "p",
                "name": "guard"
            }])
        };
        let missing = engine.call("prover.open", request("1")).await;
        assert!(missing.is_err_and(|failure| failure.message == "VM not found"));
        let seen = engine.call("prover.open", request(INTERPRETER)).await?;
        assert_eq!(seen, json!("p|Win32|1920|true|300|[object HTMLDocument]|true|on"));
        engine.call("prover.trust", json!(["AAEC_-8="])).await?;
        let token = engine.call("prover.mint", json!(["id"])).await?;
        assert_eq!(token, json!(URL_SAFE_NO_PAD.encode([b'i', b'd', 5])));
        Ok(())
    }

    #[test]
    fn a_challenge_is_read_from_loosely_written_text() {
        let text = r#"{R: '{\x22bgChallenge\x22: {\x22program\x22: \x22it\'s\x22}}', "n": [1, 2,],}"#;
        let parsed = loose_json(text).unwrap_or_default();
        assert_eq!(js::at(&parsed, "R.bgChallenge.program"), "it's");
        assert_eq!(js::at(&parsed, "n"), &json!([1, 2]));
    }

    #[test]
    fn the_older_token_hides_its_parts() {
        let token = decoded(&legacy_token("AQID", "ab", 0x0102_0304).into());
        let shown: Vec<u8> = token.iter().enumerate().map(|(at, byte)| byte ^ [0x5a, 0xb3][at % 2]).skip(4).collect();
        assert_eq!(token[..4], [0x22, 13, 0x5a, 0xb3]);
        assert_eq!(shown, [0, 1, 1, 2, 3, 4, 1, 2, 3, b'a', b'b']);
    }
}
