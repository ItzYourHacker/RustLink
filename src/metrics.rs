use std::fmt::Write;
use std::sync::Mutex;

use crate::js;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Counter,
    Gauge,
}

struct Family {
    name: &'static str,
    help: &'static str,
    kind: Kind,
    labels: &'static [&'static str],
    series: Vec<(Vec<String>, f64)>,
}

pub struct Metrics {
    families: Mutex<Vec<Family>>,
}

const MOST_SERIES: usize = 1000;
const OTHERS: &str = "others";

const WORKER: &[&str] = &["worker_id", "worker_pid"];

const DEFINITIONS: &[(&str, &str, Kind, &[&str])] = &[
    ("process_cpu_user_seconds_total", "Total user CPU time spent in seconds.", Kind::Counter, &[]),
    ("process_cpu_system_seconds_total", "Total system CPU time spent in seconds.", Kind::Counter, &[]),
    ("process_cpu_seconds_total", "Total user and system CPU time spent in seconds.", Kind::Counter, &[]),
    ("process_start_time_seconds", "Start time of the process since unix epoch in seconds.", Kind::Gauge, &[]),
    ("process_resident_memory_bytes", "Resident memory size in bytes.", Kind::Gauge, &[]),
    ("process_virtual_memory_bytes", "Virtual memory size in bytes.", Kind::Gauge, &[]),
    ("process_open_fds", "Number of open file descriptors.", Kind::Gauge, &[]),
    ("process_max_fds", "Maximum number of open file descriptors.", Kind::Gauge, &[]),
    ("rustlink_api_requests_total", "Total number of API requests", Kind::Counter, &["endpoint"]),
    ("rustlink_api_errors_total", "Total number of API errors", Kind::Counter, &["endpoint"]),
    ("rustlink_source_requests_total", "Total number of source requests", Kind::Counter, &["source", "status"]),
    ("rustlink_playback_events_total", "Total number of playback events", Kind::Counter, &["event_type"]),
    ("rustlink_players", "Total number of players", Kind::Gauge, &[]),
    ("rustlink_playing_players", "Number of currently playing players", Kind::Gauge, &[]),
    ("rustlink_uptime_ms", "Server uptime in milliseconds", Kind::Gauge, &[]),
    ("rustlink_memory_free_bytes", "Free system memory in bytes", Kind::Gauge, &[]),
    ("rustlink_memory_used_bytes", "Used memory in bytes", Kind::Gauge, &[]),
    ("rustlink_memory_allocated_bytes", "Allocated memory in bytes", Kind::Gauge, &[]),
    ("rustlink_memory_reservable_bytes", "Reservable memory in bytes", Kind::Gauge, &[]),
    ("rustlink_cpu_cores", "Number of CPU cores", Kind::Gauge, &[]),
    ("rustlink_cpu_system_load", "System CPU load average", Kind::Gauge, &[]),
    ("rustlink_cpu_rustlink_load", "Rustlink CPU load", Kind::Gauge, &[]),
    ("rustlink_frames_sent", "Total number of audio frames sent", Kind::Gauge, &[]),
    ("rustlink_frames_nulled", "Total number of nulled audio frames", Kind::Gauge, &[]),
    ("rustlink_frames_deficit", "Audio frame deficit", Kind::Gauge, &[]),
    ("rustlink_frames_expected", "Total number of expected audio frames", Kind::Gauge, &[]),
    ("rustlink_worker_players", "Number of players per worker", Kind::Gauge, WORKER),
    ("rustlink_worker_playing_players", "Number of playing players per worker", Kind::Gauge, WORKER),
    ("rustlink_worker_memory_used_bytes", "Worker memory used in bytes", Kind::Gauge, WORKER),
    ("rustlink_worker_memory_allocated_bytes", "Worker memory allocated in bytes", Kind::Gauge, WORKER),
    ("rustlink_worker_cpu_load", "Worker CPU load", Kind::Gauge, WORKER),
    ("rustlink_worker_event_loop_lag_ms", "Worker event loop lag in milliseconds", Kind::Gauge, WORKER),
    ("rustlink_worker_command_queue_length", "Worker command queue length", Kind::Gauge, WORKER),
    ("rustlink_worker_frames_sent", "Audio frames sent by worker", Kind::Gauge, WORKER),
    ("rustlink_worker_frames_nulled", "Audio frames nulled by worker", Kind::Gauge, WORKER),
    ("rustlink_worker_frames_deficit", "Audio frame deficit by worker", Kind::Gauge, WORKER),
    ("rustlink_worker_frames_expected", "Audio frames expected by worker", Kind::Gauge, WORKER),
    ("rustlink_worker_uptime_seconds", "Worker uptime in seconds", Kind::Gauge, WORKER),
    ("rustlink_worker_health", "Worker health status (1 = healthy, 0 = unhealthy)", Kind::Gauge, WORKER),
    ("rustlink_total_workers", "Total number of active workers", Kind::Gauge, &[]),
    ("rustlink_worker_restarts_total", "Total number of worker restarts", Kind::Counter, &["worker_id"]),
    ("rustlink_worker_failures_total", "Total number of worker failures", Kind::Counter, &["worker_id", "exit_code"]),
    ("rustlink_command_queue_size", "Total size of command queue across all workers", Kind::Gauge, &[]),
    (
        "rustlink_command_execution_time_ms",
        "Command execution time in milliseconds",
        Kind::Gauge,
        &["command_type", "worker_id"],
    ),
    ("rustlink_command_timeouts_total", "Total number of command timeouts", Kind::Counter, &["command_type"]),
    ("rustlink_command_retries_total", "Total number of command retries", Kind::Counter, &["command_type"]),
    ("rustlink_player_restorations_total", "Total number of player restorations", Kind::Counter, &["worker_id"]),
    (
        "rustlink_player_destructions_total",
        "Total number of player destructions",
        Kind::Counter,
        &["session_id", "reason"],
    ),
    ("rustlink_track_loads_total", "Total number of track loads", Kind::Counter, &["source", "status"]),
    ("rustlink_track_load_duration_ms", "Track load duration in milliseconds", Kind::Gauge, &["source"]),
    ("rustlink_stream_errors_total", "Total number of stream errors", Kind::Counter, &["error_type", "source"]),
    ("rustlink_player_stuck_total", "Total number of stuck players", Kind::Counter, &["guild_id", "reason"]),
    ("rustlink_voice_connections", "Number of active voice connections", Kind::Gauge, &[]),
    (
        "rustlink_voice_connection_errors_total",
        "Total number of voice connection errors",
        Kind::Counter,
        &["error_type"],
    ),
    ("rustlink_websocket_connections", "Number of active WebSocket connections", Kind::Gauge, &[]),
    (
        "rustlink_websocket_messages_total",
        "Total number of WebSocket messages",
        Kind::Counter,
        &["direction", "op_type"],
    ),
    ("rustlink_session_resumes_total", "Total number of session resumes", Kind::Counter, &["client_name", "success"]),
    ("rustlink_route_planner_ips", "Number of available IPs in route planner", Kind::Gauge, &[]),
    ("rustlink_route_planner_banned_ips", "Number of banned IPs in route planner", Kind::Gauge, &[]),
    ("rustlink_lyrics_requests_total", "Total number of lyrics requests", Kind::Counter, &["provider", "status"]),
    ("rustlink_filter_usage_total", "Total number of filter usage", Kind::Counter, &["filter_type"]),
    (
        "rustlink_http_request_duration_ms",
        "HTTP request duration in milliseconds",
        Kind::Gauge,
        &["endpoint", "method", "status_code"],
    ),
    ("rustlink_rate_limit_hits_total", "Total number of rate limit hits", Kind::Counter, &["endpoint", "ip"]),
    ("rustlink_dos_protection_blocks_total", "Total number of DoS protection blocks", Kind::Counter, &["ip", "reason"]),
];

impl Default for Metrics {
    fn default() -> Self {
        let families = DEFINITIONS
            .iter()
            .map(|&(name, help, kind, labels)| Family {
                name,
                help,
                kind,
                labels,
                series: if labels.is_empty() { vec![(Vec::new(), 0.0)] } else { Vec::new() },
            })
            .collect();
        Self { families: Mutex::new(families) }
    }
}

impl Metrics {
    fn update(&self, name: &str, labels: &[&str], change: impl FnOnce(&mut f64)) {
        let Ok(mut families) = self.families.lock() else { return };
        let Some(family) = families.iter_mut().find(|family| family.name == name) else { return };
        let find = |family: &Family, labels: &[&str]| {
            family.series.iter().position(|(values, _)| values.iter().map(String::as_str).eq(labels.iter().copied()))
        };
        let others = vec![OTHERS; labels.len()];
        let mut labels = labels;
        let mut at = find(family, labels);
        if at.is_none() && family.series.len() >= MOST_SERIES {
            labels = &others;
            at = find(family, labels);
        }
        let index = at.unwrap_or_else(|| {
            family.series.push((labels.iter().map(|label| (*label).to_owned()).collect(), 0.0));
            family.series.len() - 1
        });
        change(&mut family.series[index].1);
    }

    pub fn increment(&self, name: &str, labels: &[&str]) {
        self.update(name, labels, |value| *value += 1.0);
    }

    pub fn set(&self, name: &str, labels: &[&str], amount: f64) {
        self.update(name, labels, |value| *value = amount);
    }

    pub fn render(&self) -> String {
        let Ok(families) = self.families.lock() else { return String::new() };
        let blocks: Vec<String> = families.iter().map(Family::render).collect();
        format!("{}\n", blocks.join("\n\n"))
    }
}

impl Family {
    fn render(&self) -> String {
        let kind = if self.kind == Kind::Counter { "counter" } else { "gauge" };
        let mut out = format!("# HELP {} {}\n# TYPE {} {kind}", self.name, self.help, self.name);
        for (values, amount) in &self.series {
            let labels: Vec<String> = self
                .labels
                .iter()
                .zip(values)
                .map(|(label, value)| {
                    let value = value.replace('\\', "\\\\").replace('\n', "\\n").replace('"', "\\\"");
                    format!("{label}=\"{value}\"")
                })
                .collect();
            let labels = if labels.is_empty() { String::new() } else { format!("{{{}}}", labels.join(",")) };
            let _ = write!(out, "\n{}{labels} {}", self.name, js::number_to_string(*amount));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_exposition_format() {
        let metrics = Metrics::default();
        metrics.increment("rustlink_api_requests_total", &["/v4/info"]);
        metrics.increment("rustlink_api_requests_total", &["/v4/info"]);
        let text = metrics.render();
        assert!(text.contains(
            "# TYPE rustlink_api_requests_total counter\nrustlink_api_requests_total{endpoint=\"/v4/info\"} 2\n\n"
        ));
        assert!(text.contains("# TYPE rustlink_players gauge\nrustlink_players 0\n\n"));
    }

    #[test]
    fn unknown_paths_do_not_pile_up() {
        let metrics = Metrics::default();
        for path in 0..5000 {
            metrics.increment("rustlink_api_requests_total", &[&format!("/{path}")]);
        }
        let text = metrics.render();
        assert_eq!(text.matches("rustlink_api_requests_total{").count(), MOST_SERIES + 1);
        assert!(text.contains("rustlink_api_requests_total{endpoint=\"others\"} 4000"));
    }
}
