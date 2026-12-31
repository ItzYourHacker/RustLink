use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lazy_regex::{regex, regex_captures};
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::time::timeout;

use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::track::number;

const FIRST_CHECK: Duration = Duration::from_secs(5);
const SPEED_TEST_EVERY_MS: i64 = 1_500_000;
const TEST_SIZE: f64 = 10_485_760.0;
const ENDPOINTS: &[(&str, &str)] = &[
    ("Cachefly", "http://cachefly.cachefly.net/10mb.test"),
    ("Cloudflare", "https://speed.cloudflare.com/__down?bytes=10485760"),
    ("ThinkBroadband", "http://ipv4.download.thinkbroadband.com/10MB.zip"),
    ("Speedtest (Otenet)", "http://speedtest.ftp.otenet.gr/files/test10Mb.db"),
    ("Proof", "http://proof.ovh.net/files/10Mb.dat"),
];
const DNS_HOSTS: &[&str] = &["google.com", "cloudflare.com", "8.8.8.8"];
const PING_HOSTS: &[&str] = &["1.1.1.1", "8.8.8.8", "cloudflare.com"];

struct State {
    status: &'static str,
    metrics: Value,
    speed_tested_at: i64,
    last_ping: Option<f64>,
}

pub struct Connection {
    config: Value,
    state: Mutex<State>,
}

struct Speed {
    bytes: f64,
    seconds: f64,
    latency: Option<f64>,
}

fn hosts(value: &Value, usual: &[&str]) -> Vec<String> {
    let configured: Vec<String> = value.as_array().into_iter().flatten().map(js::to_text).collect();
    if configured.is_empty() { usual.iter().map(|host| (*host).to_owned()).collect() } else { configured }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn two_places(value: f64) -> Value {
    number(format!("{value:.2}").parse().unwrap_or(value))
}

fn merge(target: &mut Value, fields: Vec<(&str, Option<Value>)>) {
    if let Some(target) = target.as_object_mut() {
        for (name, value) in fields {
            match value {
                Some(value) => target.insert(name.to_owned(), value),
                None => target.shift_remove(name),
            };
        }
    }
}

fn read_ping(host: &str, output: &str) -> Option<Value> {
    if output.contains("100% packet loss") || output.contains("Network is unreachable") {
        return None;
    }
    let value = |text: &str| number(text.parse().unwrap_or(f64::NAN));
    let summary = regex_captures!(
        r"(?:round-trip|rtt) min/avg/max/(?:stddev|mdev) = ([0-9.]+)/([0-9.]+)/([0-9.]+)/([0-9.]+) ms",
        output
    );
    let (min, average, max) = match summary {
        Some((_, min, average, max, _)) => (value(min), value(average), value(max)),
        None => {
            let times =
                regex!("time=([0-9.]+) ms").captures_iter(output).filter_map(|found| found[1].parse::<f64>().ok());
            let times: Vec<f64> = times.filter(|time| *time > 0.0).collect();
            let average = times.iter().sum::<f64>() / times.len() as f64;
            let (min, max) = (times.iter().copied().reduce(f64::min)?, times.iter().copied().reduce(f64::max)?);
            (number(min), number(average), number(max))
        }
    };
    let mut result = json!({"host": host, "alive": true, "minMs": min, "avgMs": average, "maxMs": max});
    if let Some((_, loss)) = regex_captures!("([0-9]+)% packet loss", output) {
        result["packetLoss"] = value(loss);
    }
    Some(result)
}

fn gateway() -> Option<String> {
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    let route = routes.lines().skip(1).map(|line| line.split_whitespace().collect::<Vec<_>>());
    let route =
        route.filter(|fields| fields.get(1) == Some(&"00000000")).find(|fields| fields.get(2) != Some(&"00000000"))?;
    let address = u32::from_str_radix(route.get(2)?, 16).ok()?;
    Some(IpAddr::from(address.to_le_bytes()).to_string())
}

fn network() -> Value {
    let resolvers = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let servers: Vec<&str> =
        resolvers.lines().filter_map(|line| line.trim().strip_prefix("nameserver")).map(str::trim).collect();
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let Some(interface) = interfaces.iter().find(|interface| interface.ip().is_ipv4() && !interface.is_loopback())
    else {
        return json!({"isConnected": false, "connectionType": "unknown", "dnsServers": servers});
    };
    let name = interface.name.to_lowercase();
    let kind = if name.contains("wifi") || name.contains("wlan") || name.starts_with("wl") {
        "wifi"
    } else if name.contains("rmnet") || name.contains("wwan") {
        "mobile"
    } else if name.contains("eth") || name.starts_with("en") {
        "ethernet"
    } else {
        "unknown"
    };
    let mut info = json!({
        "isConnected": true,
        "connectionType": kind,
        "ipAddress": interface.ip().to_string(),
        "interfaceName": interface.name,
        "dnsServers": servers
    });
    if let Some(gateway) = gateway() {
        info["gateway"] = gateway.into();
    }
    info
}

fn summary(status: &str, metrics: &Value) -> String {
    let text = |path: &str| js::at(metrics, path).as_str().filter(|text| !text.is_empty());
    let whole = |path: &str| js::number_to_string(js::round(js::at(metrics, path).as_f64().unwrap_or_default()));
    let shown = |path: &str| js::to_text(js::at(metrics, path));
    let known = |path: &str| !js::at(metrics, path).is_null();
    let speed = if known("speed.mbps") { format!("{} Mbps", shown("speed.mbps")) } else { String::from("n/a") };
    let latency = if known("latencyMs") { format!("{}ms", whole("latencyMs")) } else { String::from("n/a") };
    let dns = if js::at(metrics, "dns.isOnline") == true {
        format!(
            "DNS lookup (name resolution) is online via {} in {}ms.",
            text("dns.host").unwrap_or("unknown"),
            whole("dns.latencyMs")
        )
    } else {
        String::from("DNS lookup failed (name resolution appears offline).")
    };
    let ping = if known("ping") {
        let loss = if known("ping.packetLoss") { shown("ping.packetLoss") } else { String::from("0") };
        let (host, average) = (shown("ping.host"), whole("ping.avgMs"));
        format!("Ping (round-trip latency) to {host} averages {average}ms with {loss}% packet loss.")
    } else {
        String::from("Ping data unavailable.")
    };
    let network = if js::at(metrics, "network.isConnected") == true {
        let kind = match text("network.connectionType") {
            Some("wifi") => "Wi-Fi",
            Some("ethernet") => "Ethernet",
            Some("mobile") => "Mobile",
            _ => "Unknown",
        };
        let part = |lead: &str, path: &str| text(path).map(|value| format!("{lead}{value}")).unwrap_or_default();
        let servers: Vec<String> =
            js::at(metrics, "network.dnsServers").as_array().into_iter().flatten().map(js::to_text).collect();
        let servers = if servers.is_empty() { String::new() } else { format!(", DNS servers {}", servers.join(", ")) };
        format!(
            "Network connection: {kind}{}{}{}{servers}.",
            part(" on interface ", "network.interfaceName"),
            part(" with IP ", "network.ipAddress"),
            part(", gateway ", "network.gateway")
        )
    } else {
        String::from("Network connection: disconnected.")
    };
    let endpoint = text("endpoint.name").unwrap_or("unknown");
    format!(
        "Status: {status} (quality rating). Download speed: {speed} from {endpoint}. Time to first byte (TTFB, how fast the server starts sending data): {latency}. {dns} {ping} {network}"
    )
}

impl Connection {
    pub fn new(config: &Value) -> Self {
        let own = js::at(config, "network.connection");
        let own = if js::truthy(own) { own } else { js::at(config, "connection") };
        Self {
            config: own.clone(),
            state: Mutex::new(State {
                status: "unknown",
                metrics: json!({"timestamp": js::now_ms()}),
                speed_tested_at: 0,
                last_ping: None,
            }),
        }
    }

    pub fn report(&self) -> Value {
        self.state.lock().map(|state| json!({"status": state.status, "metrics": state.metrics})).unwrap_or_default()
    }

    fn milliseconds(&self, name: &str) -> Option<Duration> {
        js::at(&self.config, name).as_u64().map(Duration::from_millis)
    }

    async fn dns(&self) -> Value {
        let limit = self.milliseconds("timeout").unwrap_or(Duration::from_secs(10));
        for host in hosts(js::at(&self.config, "dnsHosts"), DNS_HOSTS) {
            let started = Instant::now();
            let reason = match timeout(limit, tokio::net::lookup_host((host.as_str(), 0))).await {
                Ok(Ok(_)) => return json!({"isOnline": true, "host": host, "latencyMs": elapsed_ms(started)}),
                Ok(Err(reason)) => reason.to_string(),
                Err(_) => String::from("DNS lookup timed out"),
            };
            log!("debug", "ConnectionManager", "DNS check failed for {host}: {reason}");
        }
        json!({"isOnline": false, "error": "No DNS host responded"})
    }

    async fn ping(&self) -> Option<Value> {
        let limit = self.milliseconds("timeout").unwrap_or(Duration::from_secs(5));
        let seconds = limit.as_secs_f64().ceil().to_string();
        for host in hosts(js::at(&self.config, "pingHosts"), PING_HOSTS) {
            let mut command = Command::new("ping");
            command.args(["-c", "4", "-W", &seconds, "--", &host]).kill_on_drop(true);
            if let Ok(Ok(output)) = timeout(limit + Duration::from_secs(2), command.output()).await
                && output.status.success()
                && output.stderr.trim_ascii().is_empty()
                && let Some(result) = read_ping(&host, &String::from_utf8_lossy(&output.stdout))
            {
                return Some(result);
            }
        }
        None
    }

    async fn speed(&self, app: &App, endpoint: &Value) -> Option<Speed> {
        let configured =
            self.milliseconds("timeout").filter(|limit| !limit.is_zero()).unwrap_or(Duration::from_secs(10));
        let limit = self.milliseconds("maxTestDurationMs").unwrap_or(configured);
        let most = ["maxDownloadBytes"].iter().find_map(|name| js::at(&self.config, name).as_f64());
        let most = most.or_else(|| js::at(endpoint, "expectedSizeBytes").as_f64()).filter(|bytes| *bytes > 0.0);
        let started = Instant::now();
        let call = Call::get(js::to_text(js::at(endpoint, "url")))
            .header("Accept-Encoding", "identity")
            .http1()
            .timeout(configured.as_millis() as u64);
        let mut reply = app.net.stream(&call).await.ok().filter(|reply| reply.status() == 200)?;
        let mut speed = Speed { bytes: 0.0, seconds: 0.0, latency: None };
        let download = async {
            while let Ok(Some(chunk)) = reply.chunk().await {
                speed.latency.get_or_insert_with(|| elapsed_ms(started));
                speed.bytes += chunk.len() as f64;
                if most.is_some_and(|most| speed.bytes >= most) {
                    break;
                }
            }
        };
        let _ = timeout(limit, download).await;
        speed.seconds = started.elapsed().as_secs_f64();
        Some(speed).filter(|speed| speed.bytes > 0.0)
    }

    fn rating(&self, mbps: f64) -> &'static str {
        let limit = |name: &str, usual: f64| js::at(&self.config, name).as_f64().unwrap_or(usual);
        if mbps < limit("thresholds.bad", 1.0) {
            "bad"
        } else if mbps < limit("thresholds.average", 5.0) {
            "average"
        } else {
            "good"
        }
    }

    fn change(&self, app: &App, change: impl FnOnce(&mut State) -> bool) {
        if self.state.lock().is_ok_and(|mut state| change(&mut state)) {
            app.broadcast_connection(&self.report());
        }
    }

    async fn check(&self, app: &App) {
        let now = js::now_ms();
        let dns = self.dns().await;
        let ping = self.ping().await;
        let network = network();
        let average = ping.as_ref().and_then(|ping| js::at(ping, "avgMs").as_f64());
        let (tested_at, last) = self
            .state
            .lock()
            .map(|mut state| (state.speed_tested_at, std::mem::replace(&mut state.last_ping, average)))
            .unwrap_or_default();
        let unstable = average.zip(last).filter(|(average, last)| *average > last * 1.5 || average - last > 100.0);
        if tested_at != 0 && now - tested_at <= SPEED_TEST_EVERY_MS {
            let Some((average, last)) = unstable else {
                self.change(app, |state| {
                    let fields = vec![
                        ("dns", Some(dns)),
                        ("ping", ping),
                        ("network", Some(network)),
                        ("timestamp", Some(now.into())),
                    ];
                    merge(&mut state.metrics, fields);
                    true
                });
                return;
            };
            let (last, average) = (js::number_to_string(last), js::number_to_string(average));
            log!(
                "debug",
                "ConnectionManager",
                "Ping instability detected ({last}ms -> {average}ms). Triggering immediate speed test."
            );
        }

        let configured = js::at(&self.config, "testEndpoints").as_array().filter(|list| !list.is_empty()).cloned();
        let usual =
            |(name, url): &(&str, &str)| json!({"name": name, "url": url, "expectedSizeBytes": TEST_SIZE as u64});
        for endpoint in configured.unwrap_or_else(|| ENDPOINTS.iter().map(usual).collect()) {
            let Some(speed) = self.speed(app, &endpoint).await else { continue };
            let bps = speed.bytes / speed.seconds;
            let kbps = bps * 8.0 / 1024.0;
            let mbps = kbps / 1024.0;
            let rating = self.rating(mbps);
            let mut metrics = Value::Object(Map::new());
            let fields = vec![
                ("speed", Some(json!({"bps": number(bps), "kbps": number(kbps), "mbps": two_places(mbps)}))),
                ("downloadedBytes", Some(number(speed.bytes))),
                ("durationSeconds", Some(two_places(speed.seconds))),
                ("latencyMs", speed.latency.map(number)),
                ("endpoint", Some(endpoint)),
                ("dns", Some(dns)),
                ("ping", ping),
                ("network", Some(network)),
                ("timestamp", Some(now.into())),
            ];
            merge(&mut metrics, fields);
            let always = js::truthy(js::at(&self.config, "logAllChecks"));
            self.change(app, |state| {
                let changed = always || state.status != rating;
                if changed {
                    let speed = js::to_text(js::at(&metrics, "speed.mbps"));
                    let details = summary(rating, &metrics);
                    if rating == "bad" {
                        log!("warn", "Network", "Connection is very slow ({speed} Mbps). {details}");
                    } else {
                        log!("network", "ConnectionManager", "Connection speed: {speed} Mbps ({rating}). {details}");
                    }
                }
                state.metrics = metrics;
                state.speed_tested_at = now;
                state.status = rating;
                changed
            });
            return;
        }
        self.change(app, |state| {
            if state.speed_tested_at != 0 || state.status == "disconnected" {
                return false;
            }
            state.status = "disconnected";
            state.metrics = Value::Object(Map::new());
            let fields = vec![
                ("dns", Some(dns)),
                ("ping", ping),
                ("network", Some(network)),
                ("error", Some("All connection tests failed".into())),
                ("timestamp", Some(now.into())),
            ];
            merge(&mut state.metrics, fields);
            true
        });
    }

    pub async fn watch(&self, app: &App) {
        let interval = js::at(&self.config, "interval").as_u64().filter(|interval| *interval > 0).unwrap_or(300_000);
        log!("info", "ConnectionManager", "Starting connection checks every {interval}ms.");
        let mut timer = tokio::time::interval(Duration::from_millis(interval));
        timer.tick().await;
        let first = tokio::time::sleep(FIRST_CHECK);
        tokio::pin!(first);
        let mut waiting = true;
        loop {
            tokio::select! {
                () = &mut first, if waiting => waiting = false,
                _ = timer.tick() => {}
            }
            self.check(app).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_output_is_read() {
        let output =
            "4 packets transmitted, 4 received, 25% packet loss, time 3004ms\nrtt min/avg/max/mdev = 1.5/2.25/3/0.1 ms";
        let expected = json!({"host": "h", "alive": true, "minMs": 1.5, "avgMs": 2.25, "maxMs": 3, "packetLoss": 25});
        assert_eq!(read_ping("h", output), Some(expected));
        assert_eq!(read_ping("h", "4 packets transmitted, 0 received, 100% packet loss"), None);
        let expected = json!({"host": "h", "alive": true, "minMs": 1, "avgMs": 2, "maxMs": 3});
        assert_eq!(read_ping("h", "time=1 ms\ntime=3 ms"), Some(expected));
    }
}
