use std::process::Command;
use std::sync::{Arc, Weak};
use std::time::Instant;

use serde_json::{Value, json};

use crate::api::profiler::Traces;
use crate::cache::Cache;
use crate::connection::Connection;
use crate::js;
use crate::limits::{DosProtection, RateLimits};
use crate::log;
use crate::lyrics::Lyrics;
use crate::net::Net;
use crate::player::endings::Endings;
use crate::plugins::Plugins;
use crate::profiling::Profiling;
use crate::route_planner::RoutePlanner;
use crate::sessions::Sessions;
use crate::sources::Sources;
use crate::sources::youtube::proof::Prover;
use crate::stats::Stats;
use crate::track::TrackInfo;
use crate::voice::relay::Listeners;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const NODE_VERSION: &str = "v22.24.0";

pub struct Git {
    pub branch: String,
    pub commit: String,
    pub commit_time: i64,
}

pub struct App {
    me: Weak<App>,
    pub config: Value,
    pub cluster_enabled: bool,
    pub git: Git,
    pub started: Instant,
    pub stats: Stats,
    pub rate_limits: RateLimits,
    pub dos_protection: DosProtection,
    pub route_planner: Arc<RoutePlanner>,
    pub net: Arc<Net>,
    pub credentials: Cache,
    pub track_cache: Cache,
    pub sources: Sources,
    pub lyrics: Lyrics,
    pub connection: Connection,
    pub sessions: Sessions,
    pub listeners: Listeners,
    pub traces: Traces,
    pub prover: Prover,
    pub plugins: Plugins,
    pub endings: Endings,
    pub profiling: Arc<Profiling>,
    pub password: String,
    pub cors: bool,
}

impl App {
    pub fn new(config: Value, cluster_enabled: bool) -> Arc<Self> {
        let route_planner = Arc::new(RoutePlanner::new(js::at(&config, "network.routePlanner")));
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            git: git_info(),
            started: Instant::now(),
            stats: Stats::new(),
            rate_limits: RateLimits::new(section(&config, "rateLimit")),
            dos_protection: DosProtection::new(section(&config, "dosProtection")),
            net: Arc::new(Net::new(Arc::clone(&route_planner))),
            route_planner,
            credentials: Cache::credentials(&config),
            track_cache: Cache::tracks(&config),
            sources: Sources::default(),
            lyrics: Lyrics::default(),
            connection: Connection::new(&config),
            sessions: Sessions::default(),
            listeners: Listeners::default(),
            traces: Traces::default(),
            prover: Prover::default(),
            plugins: Plugins::default(),
            endings: Endings::default(),
            profiling: Arc::default(),
            password: js::to_text(js::at(&config, "server.password")),
            cors: js::at(&config, "server.cors") == &Value::Bool(true),
            cluster_enabled,
            config,
        })
    }

    pub fn broadcast_connection(&self, report: &Value) {
        for session in self.sessions.active() {
            let Some(player) = session.players().into_iter().next() else { continue };
            let event = json!({
                "op": "event",
                "type": "ConnectionStatusEvent",
                "guildId": player.guild,
                "status": js::at(report, "status"),
                "metrics": js::at(report, "metrics")
            });
            session.send(js::stringify(&event));
        }
    }

    pub fn forget_track(&self, track: &TrackInfo) {
        self.track_cache.remove(&format!("{}:{}", track.source_name, track.identifier));
    }

    pub fn enabled_sources(&self) -> Vec<String> {
        let sources = self.setting("sources").as_object().into_iter().flatten();
        sources.filter(|(_, source)| js::truthy(js::at(source, "enabled"))).map(|(name, _)| name.clone()).collect()
    }

    pub fn handle(&self) -> Weak<Self> {
        self.me.clone()
    }

    pub fn setting(&self, path: &str) -> &Value {
        js::at(&self.config, path)
    }

    pub fn has_source_worker(&self) -> bool {
        self.cluster_enabled && self.enabled("cluster.specializedSourceWorker.enabled")
    }

    pub fn enabled(&self, path: &str) -> bool {
        js::truthy(self.setting(path))
    }
}

fn section<'a>(config: &'a Value, name: &str) -> &'a Value {
    [format!("api.{name}"), format!("security.{name}")]
        .iter()
        .map(|path| js::at(config, path))
        .find(|value| !value.is_null())
        .unwrap_or_else(|| js::at(config, name))
}

pub fn version_parts() -> Value {
    json!({
        "semver": VERSION,
        "major": js::parse_number(env!("CARGO_PKG_VERSION_MAJOR")) as u64,
        "minor": js::parse_number(env!("CARGO_PKG_VERSION_MINOR")) as u64,
        "patch": js::parse_number(env!("CARGO_PKG_VERSION_PATCH")) as u64,
        "prerelease": [],
        "build": []
    })
}

fn git(arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("git").args(arguments).output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Command failed: git {}\n{reason}", arguments.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_info() -> Git {
    let output = match git(&["log", "-1", "--format=%D%n%h%n%ct"]) {
        Ok(output) => output,
        Err(reason) => {
            log!("warn", "Git", "Unable to retrieve git information. {reason}");
            let unknown = || String::from("unknown");
            return Git { branch: unknown(), commit: unknown(), commit_time: -1 };
        }
    };
    let mut lines = output.lines();
    let refs = lines.next().unwrap_or_default();
    let commit = lines.next().map(str::trim).filter(|line| !line.is_empty()).unwrap_or("unknown");
    let seconds = lines.next().and_then(js::parse_int).unwrap_or_default();
    let branch = match refs.split_once("HEAD -> ") {
        Some((_, rest)) => rest.split(',').next().unwrap_or("unknown").trim().to_owned(),
        None => git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|_| String::from("unknown")),
    };
    Git { branch, commit: commit.to_owned(), commit_time: seconds * 1000 }
}
