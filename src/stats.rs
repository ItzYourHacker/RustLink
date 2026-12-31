use std::sync::Mutex;

use lazy_regex::regex_replace_all;
use serde_json::{Map, Value, json};
use sysinfo::{MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

use crate::app::App;
use crate::js;
use crate::log;
use crate::metrics::Metrics;
use crate::track::number;

const MAX_ENDPOINTS: usize = 500;
const MAX_ENDPOINT_LENGTH: usize = 200;

const GAUGES: &[(&str, &str)] = &[
    ("rustlink_players", "players"),
    ("rustlink_playing_players", "playingPlayers"),
    ("rustlink_uptime_ms", "uptime"),
    ("rustlink_memory_free_bytes", "memory.free"),
    ("rustlink_memory_used_bytes", "memory.used"),
    ("rustlink_memory_allocated_bytes", "memory.allocated"),
    ("rustlink_memory_reservable_bytes", "memory.reservable"),
    ("rustlink_cpu_cores", "cpu.cores"),
    ("rustlink_cpu_system_load", "cpu.systemLoad"),
    ("rustlink_cpu_rustlink_load", "cpu.lavalinkLoad"),
    ("rustlink_frames_sent", "frameStats.sent"),
    ("rustlink_frames_nulled", "frameStats.nulled"),
    ("rustlink_frames_deficit", "frameStats.deficit"),
    ("rustlink_frames_expected", "frameStats.expected"),
];

#[derive(Default)]
struct Counters {
    requests: Map<String, Value>,
    errors: Map<String, Value>,
    sources: Map<String, Value>,
    events: Map<String, Value>,
}

pub struct Stats {
    counters: Mutex<Counters>,
    system: Mutex<System>,
    pub metrics: Metrics,
}

pub struct Usage {
    pub free: u64,
    pub total: u64,
    pub resident: u64,
    pub virtual_size: u64,
    pub cpu_share: f64,
    pub cores: usize,
    pub load: f64,
}

fn bump(map: &mut Map<String, Value>, key: &str) {
    let count = map.get(key).and_then(Value::as_u64).unwrap_or_default();
    map.insert(key.to_owned(), Value::from(count + 1));
}

fn bump_endpoint(map: &mut Map<String, Value>, endpoint: &str) {
    let full = map.len() > MAX_ENDPOINTS && !map.contains_key(endpoint);
    bump(map, if full { "others" } else { endpoint });
}

pub fn sanitize_endpoint(endpoint: &str) -> String {
    if endpoint.is_empty() {
        return String::from("unknown");
    }
    let text = regex_replace_all!("/sessions/[A-Za-z0-9]+", endpoint, "/sessions/:sessionId");
    let text = regex_replace_all!("/players/[0-9]+", &text, "/players/:guildId");
    let text = regex_replace_all!("/tracks/[A-Za-z0-9_-]+", &text, "/tracks/:identifier");
    text.chars().take(MAX_ENDPOINT_LENGTH).collect()
}

fn mask_ip(ip: &str) -> String {
    if ip.contains(':') {
        return String::from("[IPv6]");
    }
    let parts: Vec<&str> = ip.split('.').collect();
    if parts.len() < 2 { ip.to_owned() } else { format!("{}.{}.xxx.xxx", parts[0], parts[1]) }
}

impl Stats {
    pub fn new() -> Self {
        log!("info", "StatsManager", "Initialized.");
        Self { counters: Mutex::default(), system: Mutex::new(System::new()), metrics: Metrics::default() }
    }

    fn count(&self, change: impl FnOnce(&mut Counters)) {
        if let Ok(mut counters) = self.counters.lock() {
            change(&mut counters);
        }
    }

    pub fn api_request(&self, path: &str) {
        let endpoint = sanitize_endpoint(path);
        self.count(|counters| bump_endpoint(&mut counters.requests, &endpoint));
        self.metrics.increment("rustlink_api_requests_total", &[&endpoint]);
    }

    pub fn request_duration(&self, path: &str, method: &str, status: u16, milliseconds: f64) {
        let labels = [&sanitize_endpoint(path), method, &status.to_string()];
        self.metrics.set("rustlink_http_request_duration_ms", &labels, milliseconds);
    }

    pub fn rate_limit_hit(&self, path: &str, ip: &str) {
        self.metrics.increment("rustlink_rate_limit_hits_total", &[&sanitize_endpoint(path), &mask_ip(ip)]);
    }

    pub fn dos_block(&self, ip: &str, reason: &str) {
        self.metrics.increment("rustlink_dos_protection_blocks_total", &[&mask_ip(ip), reason]);
    }

    pub fn source_result(&self, source: &str, success: bool) {
        let source = if source.is_empty() { "unknown" } else { source };
        let field = if success { "success" } else { "failure" };
        self.count(|counters| {
            let entry = counters.sources.entry(source).or_insert_with(|| json!({"success": 0, "failure": 0}));
            entry[field] = (entry[field].as_u64().unwrap_or_default() + 1).into();
        });
        self.metrics.increment("rustlink_source_requests_total", &[source, field]);
    }

    pub fn playback_event(&self, kind: &str) {
        self.count(|counters| bump(&mut counters.events, kind));
        self.metrics.increment("rustlink_playback_events_total", &[kind]);
    }

    pub fn snapshot(&self) -> Value {
        self.counters.lock().map_or(Value::Null, |counters| {
            json!({
                "api": {"requests": counters.requests, "errors": counters.errors},
                "sources": counters.sources,
                "playback": {"events": counters.events}
            })
        })
    }

    pub fn usage(&self) -> Usage {
        let load = System::load_average().one;
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let mut usage = Usage { free: 0, total: 0, resident: 0, virtual_size: 0, cpu_share: 0.0, cores, load };
        let Ok(mut system) = self.system.lock() else { return usage };
        system.refresh_specifics(RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()));
        usage.free = system.available_memory();
        usage.total = system.total_memory();
        if let Ok(pid) = sysinfo::get_current_pid() {
            let kind = ProcessRefreshKind::nothing().with_memory().with_cpu();
            system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), false, kind);
            if let Some(process) = system.process(pid) {
                usage.resident = process.memory();
                usage.virtual_size = process.virtual_memory();
                usage.cpu_share = f64::from(process.cpu_usage()) / 100.0;
            }
        }
        usage
    }
}

pub fn payload(app: &App) -> Map<String, Value> {
    let usage = app.stats.usage();
    let activity = app.sessions.activity();
    let (ips, banned) = app.route_planner.counts();
    let share = (usage.cpu_share / usage.cores as f64 * 100.0).round() / 100.0;
    let uptime = u64::try_from(app.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let gauges = [
        ("rustlink_route_planner_ips", ips as f64),
        ("rustlink_route_planner_banned_ips", banned as f64),
        ("rustlink_voice_connections", activity.voices as f64),
    ];
    for (name, amount) in gauges {
        app.stats.metrics.set(name, &[], amount);
    }
    let frames = (activity.players > 0).then(|| {
        json!({
            "sent": activity.sent,
            "nulled": activity.lost,
            "deficit": activity.expected.saturating_sub(activity.sent),
            "expected": activity.expected
        })
    });
    let payload = json!({
        "players": activity.players,
        "playingPlayers": activity.playing,
        "uptime": uptime,
        "memory": {
            "free": usage.free,
            "used": usage.resident,
            "allocated": usage.resident,
            "reservable": usage.total
        },
        "cpu": {"cores": usage.cores, "systemLoad": number(usage.load), "lavalinkLoad": number(share)},
        "frameStats": frames
    });
    match payload {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub fn refresh(app: &App) -> Map<String, Value> {
    let payload = payload(app);
    let whole = Value::Object(payload.clone());
    for (name, path) in GAUGES {
        app.stats.metrics.set(name, &[], js::at(&whole, path).as_f64().unwrap_or_default());
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_hide_identifiers() {
        assert_eq!(sanitize_endpoint("/v4/sessions/abc/players/123"), "/v4/sessions/:sessionId/players/:guildId");
        assert_eq!(sanitize_endpoint(""), "unknown");
        assert_eq!(mask_ip("10.1.2.3"), "10.1.xxx.xxx");
    }
}
