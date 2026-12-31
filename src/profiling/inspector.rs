use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::Message;

use super::{Profiling, text};
use crate::js;
use crate::net::parse_json;

const LARGEST_HEAD: usize = 8192;
const SNAPSHOT_CHUNK: usize = 100_000;

pub struct Inspector {
    pub url: String,
    task: AbortHandle,
}

impl Drop for Inspector {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn listing(path: &str, url: &str, id: &str) -> Option<Value> {
    match path {
        "/json/version" => {
            Some(json!({"Browser": concat!("rustlink/", env!("CARGO_PKG_VERSION")), "Protocol-Version": "1.3"}))
        }
        "/json" | "/json/list" => Some(json!([{
            "description": "rustlink instance",
            "id": id,
            "title": "rustlink",
            "type": "node",
            "url": "file://",
            "webSocketDebuggerUrl": url
        }])),
        _ => None,
    }
}

async fn head(stream: &TcpStream) -> std::io::Result<String> {
    let mut buffer = vec![0; LARGEST_HEAD];
    loop {
        let length = stream.peek(&mut buffer).await?;
        let head = String::from_utf8_lossy(&buffer[..length]);
        if length == 0 || length == LARGEST_HEAD || head.contains("\r\n\r\n") {
            return Ok(head.into_owned());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn serve(profiling: Arc<Profiling>, mut stream: TcpStream, url: String, id: String) -> Result<(), String> {
    let head = head(&stream).await.map_err(text)?;
    let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
    if path.strip_prefix('/') == Some(&id) {
        return talk(profiling, stream).await;
    }
    let (status, body) = match listing(&path, &url, &id) {
        Some(listing) => ("200 OK", listing.to_string()),
        None => ("400 Bad Request", String::from("WebSockets request was expected")),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(reply.as_bytes()).await.map_err(text)?;
    stream.shutdown().await.map_err(text)
}

async fn talk(profiling: Arc<Profiling>, stream: TcpStream) -> Result<(), String> {
    let mut socket = tokio_tungstenite::accept_async(stream).await.map_err(text)?;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(message) = message else { continue };
        let Ok(asked) = parse_json(message.as_str()) else { continue };
        let method = js::at(&asked, "method").as_str().unwrap_or_default();
        if method == "HeapProfiler.takeHeapSnapshot" {
            let snapshot = Profiling::snapshot().await?.to_string();
            let letters: Vec<char> = snapshot.chars().collect();
            for chunk in letters.chunks(SNAPSHOT_CHUNK) {
                let chunk: String = chunk.iter().collect();
                let event = json!({"method": "HeapProfiler.addHeapSnapshotChunk", "params": {"chunk": chunk}});
                socket.send(Message::text(event.to_string())).await.map_err(text)?;
            }
        }
        let reply = match answer(&profiling, method).await {
            Some(Ok(result)) => json!({"id": asked["id"], "result": result}),
            Some(Err(reason)) => json!({"id": asked["id"], "error": {"code": -32000, "message": reason}}),
            None => {
                json!({"id": asked["id"], "error": {"code": -32601, "message": format!("'{method}' wasn't found")}})
            }
        };
        socket.send(Message::text(reply.to_string())).await.map_err(text)?;
    }
    Ok(())
}

async fn answer(profiling: &Profiling, method: &str) -> Option<Result<Value, String>> {
    let started = |result: Result<(i64, bool), String>| result.map(|_| json!({}));
    Some(match method {
        "Profiler.start" => started(profiling.start_cpu(String::new()).await),
        "Profiler.stop" => profiling.stop_cpu().await.map(|(_, profile)| json!({"profile": profile})),
        "HeapProfiler.startSampling" => started(profiling.start_heap(String::new()).await),
        "HeapProfiler.stopSampling" => {
            profiling.stop_heap().await.map(|(_, tree)| json!({"profile": tree.sampling_profile()}))
        }
        "Runtime.getHeapUsage" => {
            let heap = super::heap();
            Ok(json!({
                "usedSize": heap.as_ref().map(|heap| heap.used),
                "totalSize": heap.as_ref().map(|heap| heap.active)
            }))
        }
        "Runtime.enable"
        | "Runtime.disable"
        | "Runtime.runIfWaitingForDebugger"
        | "Profiler.enable"
        | "Profiler.disable"
        | "Profiler.setSamplingInterval"
        | "HeapProfiler.enable"
        | "HeapProfiler.disable"
        | "HeapProfiler.collectGarbage"
        | "HeapProfiler.takeHeapSnapshot" => Ok(json!({})),
        _ => return None,
    })
}

impl Inspector {
    pub async fn open(profiling: Arc<Profiling>, host: &str, port: u16) -> Result<Self, String> {
        let listener = TcpListener::bind((host, port)).await.map_err(text)?;
        let id = uuid::Uuid::new_v4().to_string();
        let url = format!("ws://{}/{id}", listener.local_addr().map_err(text)?);
        let shown = url.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(Arc::clone(&profiling), stream, shown.clone(), id.clone()));
            }
        });
        Ok(Self { url, task: task.abort_handle() })
    }
}
