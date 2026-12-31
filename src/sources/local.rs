use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use futures_util::FutureExt;
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::audio::input::Output;
use crate::js;
use crate::log;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const PROBE: usize = 4096;
const CHUNK: usize = 64 * 1024;

pub struct Local {
    base: String,
}

fn extension_of(path: &str) -> String {
    Path::new(path).extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn type_of_extension(extension: &str) -> &'static str {
    match extension {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" => "m4a",
        "mp4" => "mp4",
        "mov" => "mov",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "webm" => "webm",
        "weba" => "weba",
        "flv" => "flv",
        _ => "arbitrary",
    }
}

fn type_of_magic(header: &[u8]) -> Option<&'static str> {
    if header.len() < 4 {
        return None;
    }
    let (first, second) = (header[0], header[1]);
    Some(if header.starts_with(b"fLaC") {
        "audio/flac"
    } else if header.starts_with(b"OggS") {
        if header.windows(8).any(|window| window == b"OpusHead") { "audio/opus" } else { "audio/ogg" }
    } else if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WAVE") {
        "audio/wav"
    } else if header.starts_with(b"ID3") || (first == 0xff && second & 0xe0 == 0xe0) {
        "audio/mpeg"
    } else if first == 0xff && second & 0xf6 == 0xf0 {
        "audio/aac"
    } else if header.get(4..8) == Some(b"ftyp") {
        "m4a"
    } else if header.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        "webm"
    } else if header.starts_with(b"FLV") {
        "flv"
    } else {
        return None;
    })
}

fn read_at(path: &str, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = Vec::with_capacity(length);
    file.take(length as u64).read_to_end(&mut buffer)?;
    Ok(buffer)
}

fn detect(path: &str, extension: &str) -> &'static str {
    match read_at(path, 0, PROBE) {
        Ok(header) => type_of_magic(&header).unwrap_or_else(|| type_of_extension(extension)),
        Err(reason) => {
            log!("warn", "Sources", "Could not read magic bytes for \"{path}\": {reason}");
            type_of_extension(extension)
        }
    }
}

fn bitrate_of(header: &[u8]) -> Option<u32> {
    const FIRST: [u32; 14] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const OTHERS: [u32; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let [0xff, second, third, ..] = *header else { return None };
    if second & 0xe0 != 0xe0 {
        return None;
    }
    let table = match (second & 0x18) >> 3 {
        3 => FIRST,
        1 => return None,
        _ => OTHERS,
    };
    table.get(usize::from(third >> 4).checked_sub(1)?).copied()
}

fn id3_size(header: &[u8]) -> u64 {
    if header.len() < 10 || !header.starts_with(b"ID3") {
        return 0;
    }
    header[6..10].iter().fold(0, |size, byte| (size << 7) | u64::from(byte & 0x7f)) + 10
}

fn metadata(path: &str, size: u64) -> Result<(Value, f64), String> {
    let extension = extension_of(path);
    let kind = detect(path, &extension);
    let mut bitrate = None;
    let mut duration = -1.0;
    if extension == "mp3" {
        let header = read_at(path, 0, 10).map_err(|error| error.to_string())?;
        let frame = read_at(path, id3_size(&header), PROBE).map_err(|error| error.to_string())?;
        bitrate = bitrate_of(&frame);
        let bits = f64::from(bitrate.unwrap_or(128)) * 1000.0;
        duration = (size as f64 * 8.0 / bits * 1000.0).floor();
    }
    let described = json!({
        "fileType": extension,
        "streamType": kind,
        "bitrateKbps": bitrate.map_or_else(|| Value::from("unknown"), Value::from),
        "durationMs": track::number(duration)
    });
    Ok((described, duration))
}

fn resolved(base: &Path, target: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(target).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

fn inside(base: &Path, path: &Path) -> bool {
    path != base && path.starts_with(base)
}

impl Local {
    pub fn new(config: &Value) -> Self {
        let base = config["basePath"].as_str().filter(|base| !base.is_empty()).unwrap_or("./");
        Self { base: base.to_owned() }
    }

    fn locate(&self, target: &str) -> (PathBuf, bool) {
        let Ok(here) = std::env::current_dir() else { return (PathBuf::new(), true) };
        let base = resolved(&here, Path::new(&self.base));
        let path = resolved(&base, Path::new(target));
        if !inside(&base, &path) {
            return (path, true);
        }
        let Ok(real_base) = base.canonicalize() else { return (path, false) };
        match path.canonicalize() {
            Ok(real) => {
                let outside = !inside(&real_base, &real);
                (real, outside)
            }
            Err(error) => {
                use std::io::ErrorKind::{NotADirectory, NotFound};
                let missing = matches!(error.kind(), NotFound | NotADirectory);
                (path, !missing)
            }
        }
    }

    fn load(&self, query: &str) -> Loaded {
        let (path, escaped) = self.locate(query);
        let path = path.to_string_lossy().into_owned();
        log!("debug", "Sources", "Searching local file: {path}");
        if escaped {
            log!("warn", "Sources", "Path traversal attempt blocked for local source: \"{query}\"");
            return Ok(json!({
                "loadType": "error",
                "exception": {"message": "Path traversal is not allowed.", "severity": "common"}
            }));
        }
        let read = std::fs::metadata(&path).map_err(|error| error.to_string()).and_then(|stats| {
            if !stats.is_file() {
                log!("warn", "Sources", "Local path is not a regular file: {path}");
                return Ok(None);
            }
            std::fs::File::open(&path).map_err(|error| error.to_string())?;
            let (described, duration) = metadata(&path, stats.len())?;
            let name = Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned());
            let info = json!({
                "identifier": path,
                "isSeekable": duration > 0.0,
                "author": "unknown",
                "length": track::number(duration),
                "isStream": false,
                "position": 0,
                "title": name.unwrap_or_default(),
                "uri": path,
                "artworkUrl": null,
                "isrc": null,
                "sourceName": "local",
                "details": []
            });
            track_of(info, described).map(Some)
        });
        Ok(match read {
            Ok(Some(track)) => json!({"loadType": "track", "data": track}),
            Ok(None) => empty(),
            Err(reason) => {
                log!("warn", "Sources", "Local file not found or unreadable: {path} - {reason}");
                empty()
            }
        })
    }
}

async fn read(mut file: tokio::fs::File, output: Output) -> Result<(), String> {
    loop {
        let mut chunk = bytes::BytesMut::with_capacity(CHUNK);
        if file.read_buf(&mut chunk).await.map_err(|reason| reason.to_string())? == 0 {
            return Ok(());
        }
        if !output.give(chunk.freeze()).await {
            return Ok(());
        }
    }
}

impl Source for Local {
    fn traits(&self) -> Traits {
        Traits { priority: 20, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.load(query) }.boxed()
    }

    fn resolve<'a>(&'a self, _app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(url) }.boxed()
    }

    fn audio<'a>(&'a self, _app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let uri = request.track.uri.as_deref().unwrap_or_default();
            let (path, escapes) = self.locate(uri);
            if escapes {
                log!("warn", "Sources", "Path traversal attempt blocked in loadStream: \"{uri}\"");
                return Err(String::from("Path traversal is not allowed."));
            }
            let shown = path.to_string_lossy().into_owned();
            let kind = detect(&shown, &extension_of(&shown));
            let mut file = tokio::fs::File::open(&path).await.map_err(|reason| reason.to_string())?;
            let jumps = request.start > 0.0 && request.track.is_seekable && kind != "flac";
            if jumps {
                let size = file.metadata().await.map_err(|reason| reason.to_string())?.len();
                let (found, length) = metadata(&shown, size)?;
                let bitrate = js::at(&found, "bitrateKbps").as_f64().unwrap_or(128.0);
                let offset = if length > 0.0 { bitrate * request.start / 8.0 } else { 0.0 };
                file.seek(std::io::SeekFrom::Start(offset as u64)).await.map_err(|reason| reason.to_string())?;
            }
            let stream = AudioStream::new(streams::produce(|output| read(file, output)), Some(kind.to_owned()));
            Ok(if jumps { stream.starting_at(request.start) } else { stream })
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let uri = track.uri.as_deref().unwrap_or_default();
            let kind = detect(uri, &extension_of(uri));
            Ok(json!({"url": uri, "protocol": "local", "format": kind}))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_read_and_kept_inside_the_base() -> Result<(), String> {
        let base = std::env::temp_dir().join(format!("rustlink-local-{}", std::process::id()));
        std::fs::create_dir_all(&base).map_err(|error| error.to_string())?;
        let mut song = vec![0xff, 0xfb, 0x90, 0x00];
        song.resize(16_000, 0);
        std::fs::write(base.join("song.mp3"), song).map_err(|error| error.to_string())?;
        let source = Local::new(&json!({"basePath": base.to_string_lossy()}));
        let found = source.load("song.mp3")?;
        assert_eq!(found["data"]["info"]["length"], json!(1000));
        assert_eq!(found["data"]["pluginInfo"]["bitrateKbps"], json!(128));
        assert_eq!(source.load("../song.mp3")?["loadType"], "error");
        assert_eq!(source.load("missing.mp3")?["loadType"], "empty");
        std::fs::remove_dir_all(&base).map_err(|error| error.to_string())
    }
}
