use std::sync::Mutex;

use rand::Rng;
use serde_json::{Map, Value, json};

use crate::js;
use crate::log;

const DEFAULT_COOLDOWN_MS: f64 = 600_000.0;
const ATTEMPTS_PER_BLOCK: usize = 10;
const FAILURES_TO_BAN_BLOCK: usize = 5;
const MAX_SAFE_INTEGER: u128 = 9_007_199_254_740_991;

struct Block {
    cidr: String,
    network: u128,
    size: Option<u128>,
    last_offset: Option<u128>,
    is_ipv6: bool,
}

#[derive(Default)]
struct State {
    blocks: Vec<Block>,
    banned_ips: Vec<(String, i64)>,
    banned_blocks: Vec<(String, i64)>,
    last_block: Option<usize>,
}

pub struct RoutePlanner {
    strategy: Value,
    cooldown: Value,
    first_cidr: Option<String>,
    state: Mutex<State>,
}

fn cidr_of(entry: &Value) -> Option<&str> {
    entry.as_str().or_else(|| js::at(entry, "cidr").as_str())
}

fn parse_ip(ip: &str) -> Result<u128, String> {
    if !ip.contains(':') {
        let invalid = || format!("Invalid IPv4 address: {ip}");
        let octets: Vec<&str> = ip.split('.').collect();
        if octets.len() != 4 {
            return Err(invalid());
        }
        return octets.iter().try_fold(0, |total, octet| {
            let value = js::parse_int(octet).and_then(|n| u8::try_from(n).ok()).ok_or_else(invalid)?;
            Ok(total << 8 | u128::from(value))
        });
    }

    let invalid = || format!("Invalid IPv6 address: {ip}");
    let split = |side: &str| -> Vec<String> {
        if side.is_empty() { Vec::new() } else { side.split(':').map(str::to_owned).collect() }
    };
    let groups = match ip.split_once("::") {
        Some((left, rest)) => {
            let mut groups = split(left);
            let right = split(rest.split("::").next().unwrap_or_default());
            let missing = 8_usize.checked_sub(groups.len() + right.len()).ok_or_else(invalid)?;
            groups.extend(std::iter::repeat_n(String::from("0"), missing));
            groups.extend(right);
            groups
        }
        None => split(ip),
    };
    if groups.len() != 8 {
        return Err(invalid());
    }
    let hex = |group: &String| if group.is_empty() { Some(0) } else { u16::from_str_radix(group, 16).ok() };
    groups.iter().try_fold(0, |total, group| {
        let value = hex(group).ok_or_else(|| format!("Cannot convert 0x{} to a BigInt", groups.join("")))?;
        Ok(total << 16 | u128::from(value))
    })
}

fn format_ip(value: u128, is_ipv6: bool) -> String {
    if is_ipv6 {
        return (0..8).rev().map(|i| format!("{:x}", value >> (i * 16) & 0xffff)).collect::<Vec<_>>().join(":");
    }
    (0..4).rev().map(|i| (value >> (i * 8) & 0xff).to_string()).collect::<Vec<_>>().join(".")
}

impl Block {
    fn parse(cidr: &str) -> Result<Self, String> {
        let mut parts = cidr.split('/');
        let (Some(base), Some(mask)) = (parts.next().filter(|p| !p.is_empty()), parts.next().filter(|p| !p.is_empty()))
        else {
            return Err(format!("Invalid CIDR format: {cidr}"));
        };
        let is_ipv6 = base.contains(':');
        let bits: u32 = if is_ipv6 { 128 } else { 32 };
        let mask = js::parse_int(mask)
            .and_then(|mask| u32::try_from(mask).ok())
            .filter(|mask| *mask <= bits)
            .ok_or_else(|| format!("Invalid mask length in CIDR: {cidr}"))?;
        let host_bits = bits - mask;
        let size = 1_u128.checked_shl(host_bits);
        let host_mask = size.map_or(u128::MAX, |size| size - 1);
        Ok(Self { cidr: cidr.to_owned(), network: parse_ip(base)? & !host_mask, size, last_offset: None, is_ipv6 })
    }

    fn contains(&self, ip: u128) -> bool {
        ip.checked_sub(self.network).is_some_and(|offset| self.size.is_none_or(|size| offset < size))
    }

    fn next_ip(&mut self) -> String {
        let next = self.last_offset.map_or(0, |offset| offset.wrapping_add(1));
        let offset = self.size.map_or(next, |size| next % size);
        self.last_offset = Some(offset);
        format_ip(self.network + offset, self.is_ipv6)
    }
}

fn expiry(list: &[(String, i64)], key: &str) -> Option<i64> {
    list.iter().find(|(entry, _)| entry == key).map(|(_, until)| *until)
}

fn ban(list: &mut Vec<(String, i64)>, key: &str, until: i64) {
    match list.iter_mut().find(|(entry, _)| entry == key) {
        Some(entry) => entry.1 = until,
        None => list.push((key.to_owned(), until)),
    }
}

impl RoutePlanner {
    pub fn new(config: &Value) -> Self {
        let entries: Vec<&str> =
            js::at(config, "ipBlocks").as_array().into_iter().flatten().filter_map(cidr_of).collect();
        let mut state = State::default();
        for cidr in &entries {
            match Block::parse(cidr) {
                Ok(block) => state.blocks.push(block),
                Err(reason) => log!("error", "RoutePlanner", "Failed to parse block {cidr}: {reason}"),
            }
        }
        if !entries.is_empty() {
            log!("info", "RoutePlanner", "Initialized with {} IP blocks.", state.blocks.len());
        }
        Self {
            strategy: js::at(config, "strategy").clone(),
            cooldown: js::at(config, "bannedIpCooldown").clone(),
            first_cidr: entries.first().map(|cidr| (*cidr).to_owned()),
            state: Mutex::new(state),
        }
    }

    pub fn next_ip(&self) -> Option<String> {
        let mut state = self.state.lock().ok()?;
        if state.blocks.is_empty() {
            return None;
        }
        let now = js::now_ms();
        if self.strategy == "LoadBalance" { random_ip(&state, now) } else { rotated_ip(&mut state, now) }
    }

    pub fn ban(&self, ip: &str) {
        let configured = self.cooldown.as_f64().filter(|ms| *ms != 0.0).unwrap_or(DEFAULT_COOLDOWN_MS);
        let now = js::now_ms();
        let Ok(mut state) = self.state.lock() else { return };
        state.banned_ips.retain(|(_, until)| now <= *until);
        ban(&mut state.banned_ips, ip, now + configured as i64);

        if let Ok(address) = parse_ip(ip) {
            let block = state.blocks.iter().find(|block| block.contains(address));
            let crowded = block.filter(|block| {
                let failed = state.banned_ips.iter().filter_map(|(ip, _)| parse_ip(ip).ok());
                failed.filter(|ip| block.contains(*ip)).count() >= FAILURES_TO_BAN_BLOCK
            });
            if let Some(cidr) = crowded.map(|block| block.cidr.clone()) {
                ban(&mut state.banned_blocks, &cidr, now + (configured * 2.0) as i64);
                log!("warn", "RoutePlanner", "Banning Block: {cidr} due to multiple failures.");
            }
        }
        log!("warn", "RoutePlanner", "Banning IP: {ip} for {}ms", js::number_to_string(configured));
    }

    pub fn free(&self, ip: &str) {
        let Ok(mut state) = self.state.lock() else { return };
        let before = state.banned_ips.len();
        state.banned_ips.retain(|(entry, _)| entry != ip);
        if state.banned_ips.len() != before {
            log!("info", "RoutePlanner", "Freed IP: {ip}");
        }
    }

    pub fn free_all(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.banned_ips.clear();
            state.banned_blocks.clear();
        }
        log!("info", "RoutePlanner", "Freed all banned IPs and blocks.");
    }

    pub fn counts(&self) -> (usize, usize) {
        self.state.lock().map_or((0, 0), |state| (state.blocks.len(), state.banned_ips.len()))
    }

    pub fn status(&self) -> Value {
        let now = js::now_ms();
        let cooldown = self.cooldown.as_f64().unwrap_or(DEFAULT_COOLDOWN_MS) as i64;
        let failing: Vec<Value> = self
            .state
            .lock()
            .map(|state| state.banned_ips.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, until)| now < *until)
            .map(|(ip, until)| {
                let since = until - cooldown;
                json!({"failingAddress": ip, "failingTimestamp": since, "failingTime": crate::dates::to_string(since)})
            })
            .collect();
        let is_ipv6 = self.first_cidr.as_ref().is_some_and(|cidr| cidr.contains(':'));
        let mut details = Map::new();
        details.insert(
            String::from("ipBlock"),
            json!({"type": if is_ipv6 { "Inet6Address" } else { "Inet4Address" }, "size": self.counts().0}),
        );
        details.insert(String::from("failingAddresses"), failing.into());
        let strategy = if self.strategy.is_null() { json!("RotateOnBan") } else { self.strategy.clone() };
        details.insert(String::from("strategy"), strategy);
        for key in ["currentAddress", "blockIndex", "ipIndex"] {
            details.insert(key.to_owned(), Value::Null);
        }
        json!({"class": "BalancingIpRoutePlanner", "details": details})
    }
}

fn rotated_ip(state: &mut State, now: i64) -> Option<String> {
    for _ in 0..state.blocks.len() {
        let index = state.last_block.map_or(0, |last| (last + 1) % state.blocks.len());
        state.last_block = Some(index);
        let block = &mut state.blocks[index];
        if expiry(&state.banned_blocks, &block.cidr).is_some_and(|until| now < until) {
            continue;
        }
        for _ in 0..ATTEMPTS_PER_BLOCK {
            let ip = block.next_ip();
            if expiry(&state.banned_ips, &ip).is_none_or(|until| now > until) {
                return Some(ip);
            }
        }
    }
    None
}

fn random_ip(state: &State, now: i64) -> Option<String> {
    let free: Vec<&Block> = state
        .blocks
        .iter()
        .filter(|block| expiry(&state.banned_blocks, &block.cidr).is_none_or(|until| now > until))
        .collect();
    if free.is_empty() {
        return None;
    }
    let mut random = rand::rng();
    let block = free[random.random_range(0..free.len())];
    let span = block.size.unwrap_or(MAX_SAFE_INTEGER).min(MAX_SAFE_INTEGER);
    Some(format_ip(block.network + random.random_range(0..span), block.is_ipv6))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_through_blocks_and_skips_banned_addresses() {
        let planner = RoutePlanner::new(&json!({"ipBlocks": ["10.0.0.0/30", {"cidr": "2001:db8::/64"}, "bad"]}));
        assert_eq!(planner.counts().0, 2);
        assert_eq!(planner.next_ip().as_deref(), Some("10.0.0.0"));
        assert_eq!(planner.next_ip().as_deref(), Some("2001:db8:0:0:0:0:0:0"));
        planner.ban("10.0.0.1");
        assert_eq!(planner.next_ip().as_deref(), Some("10.0.0.2"));
    }

    #[test]
    fn five_failures_ban_the_block() {
        let planner = RoutePlanner::new(&json!({"ipBlocks": ["10.0.0.0/24"]}));
        for last in 1..=5 {
            planner.ban(&format!("10.0.0.{last}"));
        }
        assert_eq!(planner.next_ip(), None);
        planner.free_all();
        assert_eq!(planner.next_ip().as_deref(), Some("10.0.0.0"));
    }

    #[test]
    fn a_ban_ends_and_is_forgotten() {
        let planner = RoutePlanner::new(&json!({"ipBlocks": ["10.0.0.0/30"], "bannedIpCooldown": 20}));
        for last in 0..4 {
            planner.ban(&format!("10.0.0.{last}"));
        }
        assert_eq!(planner.next_ip(), None);
        std::thread::sleep(std::time::Duration::from_millis(40));
        let first = planner.next_ip();
        assert!(first.is_some());
        planner.ban(first.as_deref().unwrap_or_default());
        assert_eq!(planner.counts().1, 1);
        assert_ne!(planner.next_ip(), first);
    }
}
