use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use rand::RngCore;
use rquickjs::function::{Async, Opt};
use rquickjs::{Ctx, Function, Object};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::mpsc::{Receiver, Sender, channel};
use url::Url;

use super::modules;
use crate::api::profiler::memory;
use crate::app::NODE_VERSION;
use crate::js;
use crate::net::parse_json;

const PIECE: usize = 16 * 1024;
const WAITING_PIECES: usize = 32;

type Shared<T> = Rc<RefCell<T>>;

#[derive(Default)]
struct Children {
    next: u32,
    running: HashMap<u32, Running>,
}

struct Running {
    pid: Option<u32>,
    input: Option<ChildStdin>,
    events: Option<Receiver<Value>>,
}

fn reason_of(error: &io::Error) -> (&'static str, String) {
    let (code, text) = match error.kind() {
        io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        io::ErrorKind::AlreadyExists => ("EEXIST", "file already exists"),
        io::ErrorKind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        io::ErrorKind::NotADirectory => ("ENOTDIR", "not a directory"),
        io::ErrorKind::DirectoryNotEmpty => ("ENOTEMPTY", "directory not empty"),
        _ => return ("EIO", error.to_string()),
    };
    (code, text.to_owned())
}

fn described(error: &io::Error, step: &str, path: &str) -> String {
    let (code, text) = reason_of(error);
    format!("{code}: {text}, {step} '{path}'")
}

fn entry_of(path: &Path) -> io::Result<Value> {
    let about = std::fs::metadata(path)?;
    let modified = about.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default();
    Ok(json!({
        "name": path.file_name().map(|name| name.to_string_lossy()),
        "kind": if about.is_dir() { "directory" } else { "file" },
        "size": about.len(),
        "modified": modified.as_millis() as u64
    }))
}

fn listed(path: &Path) -> io::Result<Value> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let link = json!({"name": entry.file_name().to_string_lossy(), "kind": "link", "size": 0, "modified": 0});
        entries.push(entry_of(&entry.path()).unwrap_or(link));
    }
    entries.sort_by_key(|entry| js::to_text(&entry["name"]));
    Ok(entries.into())
}

fn removed(path: &Path, detail: &Value) -> io::Result<()> {
    let result = match std::fs::symlink_metadata(path) {
        Ok(about) if about.is_dir() && detail["recursive"] == true => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound && detail["force"] == true => Ok(()),
        result => result,
    }
}

fn disk(action: &str, path: &str, detail: &Value) -> (&'static str, io::Result<Value>) {
    let file = Path::new(path);
    let data = || STANDARD.decode(detail["data"].as_str().unwrap_or_default()).unwrap_or_default();
    let target = detail["target"].as_str().unwrap_or_default();
    let done = |result: io::Result<()>| result.map(|()| Value::Null);
    match action {
        "exists" => ("access", Ok(file.exists().into())),
        "stat" => ("stat", entry_of(file)),
        "read" => ("open", std::fs::read(file).map(|data| STANDARD.encode(data).into())),
        "write" => ("open", done(std::fs::write(file, data()))),
        "append" => {
            let open = std::fs::OpenOptions::new().append(true).create(true).open(file);
            ("open", done(open.and_then(|mut file| io::Write::write_all(&mut file, &data()))))
        }
        "list" => ("scandir", listed(file)),
        "mkdir" if detail["recursive"] == true => ("mkdir", done(std::fs::create_dir_all(file))),
        "mkdir" => ("mkdir", done(std::fs::create_dir(file))),
        "remove" => ("unlink", done(removed(file, detail))),
        "rename" => ("rename", done(std::fs::rename(file, target))),
        "copy" => ("copyfile", std::fs::copy(file, target).map(|_| Value::Null)),
        "chmod" => {
            let mode = detail["mode"].as_u64().and_then(|mode| u32::try_from(mode).ok()).unwrap_or(0o644);
            let permissions = std::os::unix::fs::PermissionsExt::from_mode(mode);
            ("chmod", done(std::fs::set_permissions(file, permissions)))
        }
        _ => ("access", Err(io::Error::from(io::ErrorKind::Unsupported))),
    }
}

fn answered(result: Result<Value, String>) -> String {
    match result {
        Ok(value) => json!({"value": value}).to_string(),
        Err(message) => json!({"error": {"message": message}}).to_string(),
    }
}

fn use_disk(action: String, path: String, detail: String) -> String {
    let detail = parse_json(&detail).unwrap_or_default();
    let (step, result) = disk(&action, &path, &detail);
    answered(result.map_err(|error| described(&error, step, &path)))
}

fn digested<D: Digest>(data: &[u8]) -> Vec<u8> {
    D::digest(data).to_vec()
}

fn signed(kind: &str, key: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    macro_rules! sign {
        ($kind:ty) => {{
            let mut made = Hmac::<$kind>::new_from_slice(key).ok()?;
            made.update(data);
            made.finalize().into_bytes().to_vec()
        }};
    }
    Some(match kind {
        "md5" => sign!(Md5),
        "sha1" => sign!(Sha1),
        "sha256" => sign!(Sha256),
        "sha384" => sign!(Sha384),
        "sha512" => sign!(Sha512),
        _ => return None,
    })
}

fn digest(kind: String, data: String, key: Opt<Option<String>>) -> Option<String> {
    let data = STANDARD.decode(data).ok()?;
    let result = match key.0.flatten() {
        Some(key) => signed(&kind, &STANDARD.decode(key).ok()?, &data)?,
        None => match kind.as_str() {
            "md5" => digested::<Md5>(&data),
            "sha1" => digested::<Sha1>(&data),
            "sha256" => digested::<Sha256>(&data),
            "sha384" => digested::<Sha384>(&data),
            "sha512" => digested::<Sha512>(&data),
            _ => return None,
        },
    };
    Some(STANDARD.encode(result))
}

fn random(size: usize) -> String {
    let mut bytes = vec![0; size];
    rand::rng().fill_bytes(&mut bytes);
    STANDARD.encode(bytes)
}

fn signal_named(name: &str) -> Signal {
    match name {
        "SIGKILL" => Signal::KILL,
        "SIGINT" => Signal::INT,
        "SIGHUP" => Signal::HUP,
        "SIGQUIT" => Signal::QUIT,
        "SIGUSR1" => Signal::USR1,
        "SIGUSR2" => Signal::USR2,
        _ => Signal::TERM,
    }
}

fn name_of(signal: i32) -> String {
    let known = [
        (1, "SIGHUP"),
        (2, "SIGINT"),
        (3, "SIGQUIT"),
        (6, "SIGABRT"),
        (9, "SIGKILL"),
        (11, "SIGSEGV"),
        (13, "SIGPIPE"),
        (15, "SIGTERM"),
    ];
    known
        .iter()
        .find(|(number, _)| *number == signal)
        .map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).into())
}

async fn follow_output(name: &'static str, output: Option<impl AsyncRead + Unpin>, events: Sender<Value>) {
    let Some(mut output) = output else { return };
    let mut piece = vec![0; PIECE];
    while let Ok(length) = output.read(&mut piece).await {
        let event = json!({"from": name, "data": STANDARD.encode(&piece[..length])});
        if length == 0 || events.send(event).await.is_err() {
            return;
        }
    }
}

fn started(children: &mut Children, request: &Value) -> Result<Value, String> {
    let program = js::at(request, "command").as_str().unwrap_or_default();
    let mut command = if request["shell"] == true {
        let mut shell = Command::new("/bin/sh");
        shell.arg("-c").arg(program);
        shell
    } else {
        Command::new(program)
    };
    command.args(js::at(request, "values").as_array().into_iter().flatten().map(js::to_text));
    if let Some(environment) = js::at(request, "environment").as_object() {
        command.env_clear().envs(environment.iter().map(|(name, value)| (name, js::to_text(value))));
    }
    if let Some(directory) = js::at(request, "directory").as_str() {
        command.current_dir(directory);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| format!("spawn {program} {}", reason_of(&error).0))?;
    let (sender, events) = channel(WAITING_PIECES);
    let (pid, input) = (child.id(), child.stdin.take());
    let out = follow_output("stdout", child.stdout.take(), sender.clone());
    let errors = follow_output("stderr", child.stderr.take(), sender.clone());
    tokio::spawn(async move {
        tokio::join!(out, errors);
        let status = child.wait().await.ok();
        let signal = status.and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status)).map(name_of);
        let _ = sender.send(json!({"code": status.and_then(|status| status.code()), "signal": signal})).await;
    });
    children.next += 1;
    let id = children.next;
    children.running.insert(id, Running { pid, input, events: Some(events) });
    Ok(json!({"id": id, "pid": pid}))
}

async fn follow(children: Shared<Children>, id: u32) -> String {
    let events = children.borrow_mut().running.get_mut(&id).and_then(|running| running.events.take());
    let gone = || json!({"code": null, "signal": null});
    let Some(mut events) = events else { return gone().to_string() };
    let event = events.recv().await.unwrap_or_else(gone);
    let mut children = children.borrow_mut();
    if event.get("from").is_none() {
        children.running.remove(&id);
    } else if let Some(running) = children.running.get_mut(&id) {
        running.events = Some(events);
    }
    event.to_string()
}

async fn feed(children: Shared<Children>, id: u32, data: Option<String>) {
    let input = children.borrow_mut().running.get_mut(&id).and_then(|running| running.input.take());
    let (Some(mut input), Some(data)) = (input, data) else { return };
    let written = input.write_all(&STANDARD.decode(data).unwrap_or_default()).await;
    if let (Ok(()), Some(running)) = (written, children.borrow_mut().running.get_mut(&id)) {
        running.input = Some(input);
    }
}

fn stopped(children: &Children, id: u32, signal: &str) -> bool {
    let pid = children.running.get(&id).and_then(|running| running.pid);
    let pid = pid.and_then(|pid| i32::try_from(pid).ok()).and_then(Pid::from_raw);
    pid.is_some_and(|pid| kill_process(pid, signal_named(signal)).is_ok())
}

async fn asked(client: reqwest::Client, plain: reqwest::Client, request: String) -> Result<Value, String> {
    let request = parse_json(&request)?;
    let text = |name: &str| js::at(&request, name).as_str().unwrap_or_default();
    let client = if text("redirect") == "follow" { client } else { plain };
    let method = text("method").parse::<reqwest::Method>().map_err(|error| error.to_string())?;
    let mut call = client.request(method, text("url"));
    for header in js::at(&request, "headers").as_array().into_iter().flatten() {
        call = call.header(js::to_text(&header[0]), js::to_text(&header[1]));
    }
    if let Some(body) = js::at(&request, "body").as_str() {
        call = call.body(STANDARD.decode(body).unwrap_or_default());
    }
    let reply = call.send().await.map_err(|error| error.to_string())?;
    let headers: Vec<(String, String)> = reply
        .headers()
        .iter()
        .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
        .collect();
    let (status, url) = (reply.status().as_u16(), reply.url().to_string());
    let body = reply.bytes().await.map_err(|error| error.to_string())?;
    Ok(json!({"status": status, "url": url, "headers": headers, "body": STANDARD.encode(body)}))
}

pub fn install(ctx: &Ctx<'_>, clients: (reqwest::Client, reqwest::Client)) -> rquickjs::Result<()> {
    let host = Object::new(ctx.clone())?;
    let environment: Map<String, Value> = std::env::vars().map(|(name, value)| (name, value.into())).collect();
    let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let machine = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    host.set("directory", directory.to_string_lossy().as_ref())?;
    host.set("environment", Value::Object(environment).to_string())?;
    host.set("pid", std::process::id())?;
    host.set("platform", std::env::consts::OS)?;
    host.set("arch", machine)?;
    host.set("version", NODE_VERSION)?;
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    host.set("hostname", hostname.trim())?;
    host.set("cores", std::thread::available_parallelism().map_or(1, usize::from))?;

    host.set("memory", Function::new(ctx.clone(), || memory().to_string())?)?;
    host.set("disk", Function::new(ctx.clone(), use_disk)?)?;
    let path_of = |address: String| {
        let path = Url::parse(&address).ok().and_then(|url| url.to_file_path().ok());
        path.map_or(address, |path| path.to_string_lossy().into_owned())
    };
    host.set("pathOf", Function::new(ctx.clone(), path_of)?)?;
    host.set("digest", Function::new(ctx.clone(), digest)?)?;
    host.set("random", Function::new(ctx.clone(), random)?)?;
    host.set("uuid", Function::new(ctx.clone(), || uuid::Uuid::new_v4().to_string())?)?;
    host.set("source", Function::new(ctx.clone(), modules::plain_source)?)?;
    host.set("resolve", Function::new(ctx.clone(), modules::find)?)?;

    let children: Shared<Children> = Shared::default();
    let running = Rc::clone(&children);
    let spawn = move |request: String| {
        let request = parse_json(&request).unwrap_or_default();
        match started(&mut running.borrow_mut(), &request) {
            Ok(child) => child.to_string(),
            Err(message) => json!({"error": {"message": message}}).to_string(),
        }
    };
    host.set("spawn", Function::new(ctx.clone(), spawn)?)?;
    let running = Rc::clone(&children);
    let kill = move |id: u32, signal: String| stopped(&running.borrow(), id, &signal);
    host.set("kill", Function::new(ctx.clone(), kill)?)?;
    let running = Rc::clone(&children);
    host.set("follow", Function::new(ctx.clone(), Async(move |id: u32| follow(Rc::clone(&running), id)))?)?;
    let write = move |id: u32, data: Option<String>| feed(Rc::clone(&children), id, data);
    host.set("feed", Function::new(ctx.clone(), Async(write))?)?;
    let fetch = move |request: String| {
        let (client, plain) = clients.clone();
        async move {
            match asked(client, plain, request).await {
                Ok(reply) => reply.to_string(),
                Err(message) => json!({"error": {"message": message}}).to_string(),
            }
        }
    };
    host.set("fetch", Function::new(ctx.clone(), Async(fetch))?)?;
    ctx.globals().set("__node", host)
}
