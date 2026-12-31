use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::app::App;

pub struct Heard {
    pub target: String,
    pub text: String,
}

pub struct Site {
    pub address: String,
    heard: Arc<Mutex<Vec<Heard>>>,
}

type Answers = Arc<Vec<(&'static str, u16, Value)>>;

fn whole(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
    });
    (body.len() >= length.unwrap_or_default()).then_some(text)
}

async fn answer(mut stream: TcpStream, answers: Answers, heard: Arc<Mutex<Vec<Heard>>>) -> std::io::Result<()> {
    let mut data = Vec::new();
    let text = loop {
        if stream.read_buf(&mut data).await? == 0 {
            return Ok(());
        }
        if let Some(text) = whole(&data) {
            break text;
        }
    };
    let target = text.split(' ').nth(1).unwrap_or_default().to_owned();
    let found = answers.iter().find(|(part, ..)| target.contains(part));
    let (status, body) = found.map_or((404, &Value::Null), |(_, status, body)| (*status, body));
    if let Ok(mut heard) = heard.lock() {
        heard.push(Heard { target, text });
    }
    let (kind, body) = match body {
        Value::String(text) => ("text/html", text.clone()),
        body => ("application/json", body.to_string()),
    };
    let head = format!(
        "HTTP/1.1 {status} Mock\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await
}

impl Site {
    pub async fn open(answers: Vec<(&'static str, u16, Value)>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("http://{}", listener.local_addr()?);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let (answers, log) = (Arc::new(answers), Arc::clone(&heard));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(stream, Arc::clone(&answers), Arc::clone(&log)));
            }
        });
        Ok(Self { address, heard })
    }

    pub fn heard(&self) -> Vec<Heard> {
        self.heard.lock().map(|mut heard| std::mem::take(&mut *heard)).unwrap_or_default()
    }
}

pub fn app() -> Arc<App> {
    App::new(json!({"cache": {"diskEnabled": false}, "server": {"password": "secret"}}), false)
}
