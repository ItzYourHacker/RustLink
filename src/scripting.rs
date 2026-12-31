use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rquickjs::function::Async;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Function, Object, Promise, TypedArray};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::net::parse_json;
use crate::plugins::modules::Files;
use crate::{log, logger};

const RUNTIME: &str = include_str!("../assets/scripts/runtime.js");
const THREAD_STACK: usize = 16 * 1024 * 1024;
const SCRIPT_STACK: usize = 8 * 1024 * 1024;
const GONE: &str = "The script engine did not answer";

pub type Answer = Result<Value, Failure>;
pub type Setup = Box<dyn FnOnce(&Ctx<'_>) -> rquickjs::Result<()> + Send>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Failure {
    pub message: String,
    pub stack: Option<String>,
}

struct Request {
    path: String,
    values: String,
    answer: Box<dyn FnOnce(Answer) + Send>,
}

pub struct Engine {
    requests: mpsc::UnboundedSender<Request>,
    stopped: Arc<AtomicBool>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, stack: None }
    }
}

impl From<CaughtError<'_>> for Failure {
    fn from(error: CaughtError<'_>) -> Self {
        match error {
            CaughtError::Exception(exception) => {
                Self { message: exception.message().unwrap_or_default(), stack: exception.stack() }
            }
            CaughtError::Value(value) => {
                let text = value.get::<rquickjs::Coerced<String>>().map(|text| text.0);
                Self::from(text.unwrap_or_else(|_| String::from("Unknown error")))
            }
            CaughtError::Error(error) => Self::from(error.to_string()),
        }
    }
}

fn parts_of(address: &str, base: Option<&str>) -> Option<String> {
    let url = match base {
        Some(base) => url::Url::parse(base).ok()?.join(address).ok()?,
        None => url::Url::parse(address).ok()?,
    };
    let marked = |mark: &str, text: Option<&str>| {
        text.filter(|text| !text.is_empty()).map(|text| format!("{mark}{text}")).unwrap_or_default()
    };
    let port = url.port().map(|port| port.to_string()).unwrap_or_default();
    let hostname = url.host_str().unwrap_or_default();
    let host = if port.is_empty() { hostname.to_owned() } else { format!("{hostname}:{port}") };
    let parts = json!({
        "href": url.as_str(),
        "origin": url.origin().ascii_serialization(),
        "protocol": format!("{}:", url.scheme()),
        "username": url.username(),
        "password": url.password().unwrap_or_default(),
        "host": host,
        "hostname": hostname,
        "port": port,
        "pathname": url.path(),
        "search": marked("?", url.query()),
        "hash": marked("#", url.fragment())
    });
    Some(parts.to_string())
}

fn encode<'js>(ctx: Ctx<'js>, text: String) -> rquickjs::Result<TypedArray<'js, u8>> {
    TypedArray::new(ctx, text.into_bytes())
}

fn decode(bytes: TypedArray<'_, u8>) -> rquickjs::Result<String> {
    let bytes: Vec<u8> = (0..bytes.len()).map(|at| bytes.get(at as u32)).collect::<Result<_, _>>()?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn install(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    let host = Object::new(ctx.clone())?;
    let sleep = |milliseconds: f64| async move {
        let pause = Duration::try_from_secs_f64(milliseconds / 1000.0).unwrap_or_default();
        tokio::time::sleep(pause).await;
    };
    host.set("sleep", Function::new(ctx.clone(), Async(sleep))?)?;
    let log = |level: String, category: String, message: String| {
        if logger::enabled(&level, &category) {
            logger::write(&level, &category, &message);
        }
    };
    host.set("log", Function::new(ctx.clone(), log)?)?;
    host.set("encode", Function::new(ctx.clone(), encode)?)?;
    host.set("decode", Function::new(ctx.clone(), decode)?)?;
    let url = |address: String, base: Option<String>| parts_of(&address, base.as_deref());
    host.set("url", Function::new(ctx.clone(), url)?)?;
    let query = |text: String| {
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(text.as_bytes()).into_owned().collect();
        json!(pairs).to_string()
    };
    host.set("query", Function::new(ctx.clone(), query)?)?;
    ctx.globals().set("__host", host)?;
    ctx.eval::<(), _>(RUNTIME)
}

fn begin(ctx: &Ctx<'_>, request: Request) {
    let Request { path, values, answer } = request;
    let call =
        ctx.globals().get::<_, Function<'_>>("__call").and_then(|call| call.call::<_, Promise<'_>>((path, values)));
    let (caller, call) = (ctx.clone(), call.catch(ctx).map_err(Failure::from));
    ctx.spawn(async move {
        let text = match call {
            Ok(promise) => promise.into_future::<String>().await.catch(&caller).map_err(Failure::from),
            Err(failure) => Err(failure),
        };
        answer(text.and_then(|text| parse_json(&text).map_err(Failure::from)));
    });
}

async fn serve(
    scripts: &[&'static str],
    setup: Option<Setup>,
    stopped: Arc<AtomicBool>,
    mut requests: mpsc::UnboundedReceiver<Request>,
) -> Result<(), Failure> {
    let broken = |error: rquickjs::Error| Failure::from(error.to_string());
    let runtime = AsyncRuntime::new().map_err(broken)?;
    runtime.set_max_stack_size(SCRIPT_STACK).await;
    runtime.set_interrupt_handler(Some(Box::new(move || stopped.load(Ordering::Relaxed)))).await;
    if setup.is_some() {
        runtime.set_loader(Files, Files).await;
    }
    let context = AsyncContext::full(&runtime).await.map_err(broken)?;
    context
        .with(|ctx| {
            let run = install(&ctx)
                .and_then(|()| setup.map_or(Ok(()), |setup| setup(&ctx)))
                .and_then(|()| scripts.iter().try_for_each(|script| ctx.eval::<(), _>(*script)));
            run.catch(&ctx).map_err(Failure::from)
        })
        .await?;
    let background = runtime.drive();
    tokio::pin!(background);
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some(request) => context.with(|ctx| begin(&ctx, request)).await,
                None => return Ok(()),
            },
            _ = &mut background => return Ok(()),
        }
    }
}

impl Engine {
    pub fn start(name: &str, scripts: &'static [&'static str], setup: Option<Setup>) -> Result<Self, String> {
        let (sender, requests) = mpsc::unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?;
        let work = move || {
            if let Err(failure) = runtime.block_on(serve(scripts, setup, stop, requests)) {
                log!("error", "Script", "{}", failure.message);
            }
        };
        std::thread::Builder::new()
            .name(name.to_owned())
            .stack_size(THREAD_STACK)
            .spawn(work)
            .map_err(|error| error.to_string())?;
        Ok(Self { requests: sender, stopped })
    }

    fn ask(&self, path: &str, values: &Value, answer: impl FnOnce(Answer) + Send + 'static) {
        let request = Request { path: path.to_owned(), values: values.to_string(), answer: Box::new(answer) };
        let _ = self.requests.send(request);
    }

    pub async fn call(&self, path: &str, values: Value) -> Answer {
        let (answer, result) = oneshot::channel();
        self.ask(path, &values, |given| drop(answer.send(given)));
        result.await.unwrap_or_else(|_| Err(Failure::from(String::from(GONE))))
    }

    pub fn post(&self, path: &str, values: &Value) {
        self.ask(path, values, |given| {
            if let Err(failure) = given {
                log!("error", "Script", "{}", failure.message);
            }
        });
    }

    pub fn wait(&self, path: &str, values: &Value, limit: Duration) -> Answer {
        let (answer, result) = std::sync::mpsc::sync_channel(1);
        self.ask(path, values, move |given| drop(answer.send(given)));
        result.recv_timeout(limit).unwrap_or_else(|_| Err(Failure::from(String::from(GONE))))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELPERS: &[&str] = &["
        globalThis.helpers = {
            later: (value) => new Promise((resolve) => setTimeout(resolve, 20, value)),
            fail: () => { throw new TypeError('no') },
            forever: () => { for (;;) {} },
            bytes: () => {
                const whole = Buffer.concat([Buffer.from('h\\u00e9'), Buffer.from('/_8=', 'base64'), Buffer.from('0a', 'hex')])
                return [whole.toString('hex'), whole.toString('base64url'), new TextDecoder().decode(whole.slice(0, 3))]
            },
            link: () => {
                const url = new URL('../b?x=1 2#end', 'https://site.test:8080/a/c')
                url.searchParams.set('y', 'z&')
                return [url.host, url.pathname, url.searchParams.get('x'), `${url}`]
            },
            canceled: async () => {
                let count = 0
                const timer = setInterval(() => { count += 1; if (count === 2) clearInterval(timer) }, 5)
                await helpers.later()
                await helpers.later()
                return count
            }
        }
    "];

    #[tokio::test]
    async fn scripts_answer_wait_and_fail() -> Result<(), String> {
        let engine = Engine::start("test", HELPERS, None)?;
        let call = async |name: &str, values: Value| engine.call(&format!("helpers.{name}"), values).await;
        let (first, second) = tokio::join!(call("later", json!([1])), call("later", json!([2])));
        assert_eq!((first, second), (Ok(json!(1)), Ok(json!(2))));
        assert!(call("fail", json!([])).await.is_err_and(|failure| failure.message == "no"));
        assert_eq!(call("bytes", json!([])).await, Ok(json!(["68c3a9ffff0a", "aMOp__8K", "h\u{e9}"])));
        let link = json!(["site.test:8080", "/b", "1 2", "https://site.test:8080/b?x=1+2&y=z%26#end"]);
        assert_eq!(call("link", json!([])).await, Ok(link));
        assert_eq!(call("canceled", json!([])).await, Ok(json!(2)));
        Ok(())
    }

    #[tokio::test]
    async fn dropping_the_engine_ends_a_script_that_never_stops() -> Result<(), String> {
        let engine = Engine::start("endless", HELPERS, None)?;
        let gone = Arc::downgrade(&engine.stopped);
        let endless = tokio::time::timeout(Duration::from_millis(100), engine.call("helpers.forever", json!([]))).await;
        assert!(endless.is_err());
        drop(engine);
        for _ in 0..100 {
            if gone.strong_count() == 0 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(String::from("The engine is still running"))
    }
}
