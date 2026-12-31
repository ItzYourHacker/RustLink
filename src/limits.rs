use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use lazy_regex::regex_captures;
use serde_json::Value;

use crate::js;
use crate::log;
use crate::web::Request;

const MIN_WINDOW_MS: f64 = 1000.0;
const MAX_CLEANUP_MS: f64 = 60_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quota {
    pub allowed: bool,
    pub limit: f64,
    pub remaining: f64,
    pub reset: i64,
}

#[derive(Clone, Copy)]
struct Rule {
    max_requests: f64,
    window_ms: f64,
}

#[derive(Default)]
struct Ignored {
    user_ids: Vec<String>,
    guild_ids: Vec<String>,
    ips: Vec<String>,
    paths: Vec<String>,
}

#[derive(Default)]
struct Usage {
    requests: VecDeque<i64>,
    last_seen: i64,
}

pub struct RateLimits {
    enabled: bool,
    trust_proxy: bool,
    global: Rule,
    per_ip: Rule,
    per_user: Rule,
    per_guild: Rule,
    ignore_paths: Vec<String>,
    ignore: Ignored,
    max_entries: usize,
    store: Mutex<HashMap<String, Usage>>,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Delay(u64),
    Block { status: u16, message: &'static str },
}

struct Visitor {
    count: f64,
    last_reset: i64,
    last_seen: i64,
    blocked_until: i64,
    strikes: i32,
}

pub struct DosProtection {
    enabled: bool,
    trust_proxy: bool,
    burst: f64,
    window_ms: f64,
    warn_ratio: f64,
    max_entries: usize,
    delay_ms: f64,
    block_ms: f64,
    backoff: f64,
    max_block_ms: f64,
    ignore: Ignored,
    visitors: Mutex<HashMap<String, Visitor>>,
}

fn texts(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(js::to_text).collect()
}

fn number_or(value: &Value, fallback: f64) -> f64 {
    match value {
        Value::Null => fallback,
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        other => js::parse_number(&js::to_text(other)),
    }
}

fn at_least(floor: f64, value: f64) -> f64 {
    if value.is_nan() { value } else { value.max(floor) }
}

impl Ignored {
    fn new(value: &Value) -> Self {
        Self {
            user_ids: texts(js::at(value, "userIds")),
            guild_ids: texts(js::at(value, "guildIds")),
            ips: texts(js::at(value, "ips")),
            paths: texts(js::at(value, "paths")),
        }
    }
}

fn contains(list: &[String], value: Option<&str>) -> bool {
    value.is_some_and(|value| list.iter().any(|item| item == value))
}

fn starts_with_any(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| path.starts_with(prefix.as_str()))
}

fn guild_id(path: &str) -> Option<&str> {
    regex_captures!(r"/players/([0-9]+)", path).map(|(_, id)| id)
}

fn remote_address(request: &Request, trust_proxy: bool) -> Option<String> {
    let forwarded = request.header("x-forwarded-for").filter(|value| !value.is_empty());
    let candidate = match forwarded {
        Some(list) if trust_proxy => list.split(',').next().map(|part| js::trim(part).to_owned()),
        _ => Some(request.remote.ip().to_string()),
    };
    normalize_ip(&candidate?)
}

fn normalize_ip(ip: &str) -> Option<String> {
    let mut text = js::trim(ip);
    text = text.strip_prefix("::ffff:").unwrap_or(text);
    if let Some(inner) = text.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        text = inner;
    }
    if text.matches(':').count() == 1
        && text.contains('.')
        && let Some((address, _)) = text.split_once(':')
        && !address.is_empty()
    {
        text = address;
    }
    (!text.is_empty()).then(|| text.to_owned())
}

impl Rule {
    fn new(value: &Value, max_requests: f64, window_ms: f64) -> Self {
        Self {
            max_requests: at_least(1.0, number_or(js::at(value, "maxRequests"), max_requests)),
            window_ms: at_least(MIN_WINDOW_MS, number_or(js::at(value, "timeWindowMs"), window_ms)),
        }
    }
}

impl Usage {
    fn prune(&mut self, window_ms: f64, now: i64) -> usize {
        let cutoff = now as f64 - window_ms;
        while self.requests.front().is_some_and(|time| *time as f64 <= cutoff) {
            self.requests.pop_front();
        }
        self.requests.len()
    }
}

impl RateLimits {
    pub fn new(config: &Value) -> Self {
        let rule = |name: &str, max: f64, window: f64| Rule::new(js::at(config, name), max, window);
        Self {
            enabled: match js::at(config, "enabled") {
                Value::Null => true,
                value => js::truthy(value),
            },
            trust_proxy: js::truthy(js::at(config, "trustProxy")),
            global: rule("global", 1000.0, 60_000.0),
            per_ip: rule("perIp", 100.0, 10_000.0),
            per_user: rule("perUserId", 50.0, 5000.0),
            per_guild: rule("perGuildId", 20.0, 5000.0),
            ignore_paths: texts(js::at(config, "ignorePaths")),
            ignore: Ignored::new(js::at(config, "ignore")),
            max_entries: at_least(100.0, number_or(js::at(config, "maxEntries"), 10_000.0)) as usize,
            store: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, request: &Request) -> Option<Quota> {
        self.check_at(request, js::now_ms())
    }

    fn check_at(&self, request: &Request, now: i64) -> Option<Quota> {
        let path = request.path();
        if !self.enabled || starts_with_any(path, &self.ignore_paths) || starts_with_any(path, &self.ignore.paths) {
            return None;
        }
        let ip = remote_address(request, self.trust_proxy);
        let user = request.header("user-id").filter(|id| !id.is_empty());
        let guild = guild_id(path);
        if contains(&self.ignore.ips, ip.as_deref())
            || contains(&self.ignore.user_ids, user)
            || contains(&self.ignore.guild_ids, guild)
        {
            return None;
        }

        let shown_ip = ip.as_deref().unwrap_or("unknown");
        let shown_user = user.unwrap_or("unknown");
        let steps = [
            (
                Some(String::from("global:all")),
                self.global,
                format!("Global rate limit exceeded for {}", ip.as_deref().unwrap_or("null")),
            ),
            (ip.as_ref().map(|ip| format!("ip:{ip}")), self.per_ip, format!("IP rate limit exceeded for {shown_ip}")),
            (
                user.map(|id| format!("userId:{id}")),
                self.per_user,
                format!("User-Id rate limit exceeded for {shown_user} (IP: {shown_ip})"),
            ),
            (
                guild.map(|id| format!("guildId:{id}")),
                self.per_guild,
                format!(
                    "Guild-Id rate limit exceeded for {} (IP: {shown_ip}, User: {shown_user})",
                    guild.unwrap_or_default()
                ),
            ),
        ];

        let mut best: Option<Quota> = None;
        for (key, rule, message) in steps {
            let Some(key) = key else { continue };
            let quota = self.count(key, rule, now);
            if !quota.allowed {
                log!("warn", "RateLimit", "{message}");
                return Some(quota);
            }
            let tighter = best.is_none_or(|best| {
                quota.remaining < best.remaining || (quota.remaining == best.remaining && quota.reset < best.reset)
            });
            if tighter {
                best = Some(quota);
            }
        }
        best
    }

    fn count(&self, key: String, rule: Rule, now: i64) -> Quota {
        let Ok(mut store) = self.store.lock() else {
            return Quota { allowed: true, limit: rule.max_requests, remaining: 0.0, reset: now };
        };
        let usage = store.entry(key).or_insert_with(|| Usage { last_seen: now, ..Usage::default() });
        let active = usage.prune(rule.window_ms, now) as f64;
        let reset = usage.requests.front().copied().unwrap_or(now) + rule.window_ms as i64;
        if active >= rule.max_requests {
            return Quota { allowed: false, limit: rule.max_requests, remaining: 0.0, reset };
        }
        usage.requests.push_back(now);
        usage.last_seen = now;
        let remaining = (rule.max_requests - active - 1.0).max(0.0);
        Quota { allowed: true, limit: rule.max_requests, remaining, reset }
    }

    pub fn cleanup_interval_ms(&self) -> u64 {
        let shortest = [self.global, self.per_ip, self.per_user, self.per_guild]
            .iter()
            .fold(f64::INFINITY, |shortest, rule| shortest.min(rule.window_ms));
        shortest.clamp(MIN_WINDOW_MS, MAX_CLEANUP_MS) as u64
    }

    pub fn cleanup(&self) {
        let now = js::now_ms();
        let Ok(mut store) = self.store.lock() else { return };
        store.retain(|key, usage| {
            let window = match key.split(':').next() {
                Some("global") => self.global.window_ms,
                Some("ip") => self.per_ip.window_ms,
                Some("userId") => self.per_user.window_ms,
                _ => self.per_guild.window_ms,
            };
            usage.prune(window, now) > 0 || (now - usage.last_seen) as f64 <= window * 3.0
        });
        drop_oldest(&mut store, self.max_entries, |usage| usage.last_seen);
    }
}

fn drop_oldest<T>(store: &mut HashMap<String, T>, limit: usize, seen: impl Fn(&T) -> i64) {
    let overflow = store.len().saturating_sub(limit);
    if overflow == 0 {
        return;
    }
    let mut ages: Vec<_> = store.iter().map(|(key, entry)| (seen(entry), key.clone())).collect();
    ages.sort();
    for (_, key) in ages.into_iter().take(overflow) {
        store.remove(&key);
    }
}

impl DosProtection {
    pub fn new(config: &Value) -> Self {
        let threshold = |name: &str, fallback: f64| number_or(js::at(js::at(config, "thresholds"), name), fallback);
        let mitigation = js::at(config, "mitigation");
        let positive = |name: &str, fallback: f64| {
            js::at(mitigation, name).as_f64().filter(|value| *value > 0.0).unwrap_or(fallback)
        };
        Self {
            enabled: match js::at(config, "enabled") {
                Value::Null => true,
                value => js::truthy(value),
            },
            trust_proxy: js::truthy(js::at(config, "trustProxy")),
            burst: at_least(1.0, threshold("burstRequests", 50.0)),
            window_ms: at_least(1000.0, threshold("timeWindowMs", 10_000.0)),
            warn_ratio: js::at(config, "thresholds.warnRatio").as_f64().map_or(0.5, |ratio| ratio.clamp(0.1, 1.0)),
            max_entries: at_least(100.0, threshold("maxEntries", 10_000.0)) as usize,
            delay_ms: at_least(0.0, number_or(js::at(mitigation, "delayMs"), 500.0)),
            block_ms: at_least(1000.0, number_or(js::at(mitigation, "blockDurationMs"), 300_000.0)),
            backoff: positive("backoffMultiplier", 2.0),
            max_block_ms: positive("maxBlockDurationMs", 2_400_000.0),
            ignore: Ignored::new(js::at(config, "ignore")),
            visitors: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, request: &Request) -> Verdict {
        self.check_at(request, js::now_ms())
    }

    fn check_at(&self, request: &Request, now: i64) -> Verdict {
        const BLOCKED: Verdict = Verdict::Block { status: 403, message: "Forbidden" };
        if !self.enabled {
            return Verdict::Allow;
        }
        let Some(ip) = remote_address(request, self.trust_proxy) else {
            return Verdict::Allow;
        };
        let target = request.target.as_str();
        if contains(&self.ignore.ips, Some(&ip))
            || contains(&self.ignore.user_ids, request.header("user-id"))
            || contains(&self.ignore.guild_ids, guild_id(target))
            || starts_with_any(target, &self.ignore.paths)
        {
            return Verdict::Allow;
        }

        let Ok(mut visitors) = self.visitors.lock() else {
            return Verdict::Allow;
        };
        let visitor = visitors.entry(ip.clone()).or_insert(Visitor {
            count: 0.0,
            last_reset: now,
            last_seen: now,
            blocked_until: 0,
            strikes: 0,
        });
        if now < visitor.blocked_until {
            log!("warn", "DosProtection", "IP {ip} is temporarily blocked.");
            return BLOCKED;
        }
        if (now - visitor.last_reset) as f64 > self.window_ms {
            visitor.count = 0.0;
            visitor.last_reset = now;
            if visitor.strikes > 0 && (now - visitor.last_seen) as f64 > self.window_ms * 2.0 {
                visitor.strikes -= 1;
            }
        }
        visitor.count += 1.0;
        visitor.last_seen = now;

        if visitor.count > self.burst {
            visitor.strikes += 1;
            let duration = (self.block_ms * self.backoff.powi((visitor.strikes - 1).max(0))).min(self.max_block_ms);
            visitor.blocked_until = now + duration as i64;
            let shown = js::number_to_string(duration);
            log!("warn", "DosProtection", "IP {ip} exceeded burst limit. Blocking for {shown}ms.");
            return BLOCKED;
        }
        if visitor.count >= (self.burst * self.warn_ratio).floor().max(1.0) && self.delay_ms > 0.0 {
            log!("debug", "DosProtection", "IP {ip} is nearing burst limit. Introducing delay.");
            return Verdict::Delay(self.delay_ms as u64);
        }
        Verdict::Allow
    }

    pub fn cleanup_interval_ms(&self) -> u64 {
        self.window_ms.clamp(MIN_WINDOW_MS, MAX_CLEANUP_MS) as u64
    }

    pub fn cleanup(&self) {
        let now = js::now_ms();
        let Ok(mut visitors) = self.visitors.lock() else { return };
        visitors.retain(|_, visitor| {
            now <= visitor.blocked_until || (now - visitor.last_seen) as f64 <= self.window_ms * 3.0
        });
        for visitor in visitors.values_mut() {
            if (now - visitor.last_reset) as f64 > self.window_ms {
                visitor.count = 0.0;
                visitor.last_reset = now;
            }
        }
        drop_oldest(&mut visitors, self.max_entries, |visitor| visitor.last_seen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(path: &str, headers: &[(&str, &str)]) -> Result<Request, String> {
        Request::synthetic("GET", path, headers)
    }

    #[test]
    fn tightest_quota_wins_and_limits_apply() -> Result<(), String> {
        let limits = RateLimits::new(&json!({"perIp": {"maxRequests": 2, "timeWindowMs": 1000}}));
        let info = request("/v4/info", &[])?;
        let first = limits.check_at(&info, 1000);
        assert_eq!(first, Some(Quota { allowed: true, limit: 2.0, remaining: 1.0, reset: 2000 }));
        assert_eq!(limits.check_at(&info, 1100).map(|q| q.remaining), Some(0.0));
        assert_eq!(limits.check_at(&info, 1200).map(|q| q.allowed), Some(false));
        assert_eq!(limits.check_at(&info, 2001).map(|q| q.allowed), Some(true));
        Ok(())
    }

    #[test]
    fn bursts_delay_then_block_with_backoff() -> Result<(), String> {
        let config = json!({"thresholds": {"burstRequests": 4}, "mitigation": {"blockDurationMs": 1000}});
        let dos = DosProtection::new(&config);
        let info = request("/v4/info", &[])?;
        assert_eq!(dos.check_at(&info, 1), Verdict::Allow);
        assert_eq!(dos.check_at(&info, 2), Verdict::Delay(500));
        assert_eq!(dos.check_at(&info, 3), Verdict::Delay(500));
        assert_eq!(dos.check_at(&info, 4), Verdict::Delay(500));
        let blocked = Verdict::Block { status: 403, message: "Forbidden" };
        assert_eq!(dos.check_at(&info, 5), blocked);
        assert_eq!(dos.check_at(&info, 1004), blocked);
        assert_eq!(dos.check_at(&info, 1005), blocked);
        assert_eq!(dos.check_at(&info, 3004), blocked);
        Ok(())
    }

    #[test]
    fn forwarded_addresses_count_only_when_trusted() -> Result<(), String> {
        let forwarded = request("/v4/info", &[("x-forwarded-for", "10.0.0.9, 1.1.1.1")])?;
        assert_eq!(remote_address(&forwarded, false).as_deref(), Some("127.0.0.1"));
        assert_eq!(remote_address(&forwarded, true).as_deref(), Some("10.0.0.9"));
        assert_eq!(normalize_ip("::ffff:1.2.3.4:80").as_deref(), Some("1.2.3.4"));
        Ok(())
    }
}
