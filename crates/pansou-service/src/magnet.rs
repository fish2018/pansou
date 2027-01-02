//! On-demand magnet statistics. Nothing on the search or status paths starts network work.
mod input {
    use super::{Mode, Tracker, Transport};
    use pansou_net::scrape::Hash;
    use percent_encoding::percent_decode_str;
    use std::borrow::Cow;
    use url::Url;

    const INVALID: &str = "invalid_magnet";
    const PRIVATE: &str = "not_authorized";

    fn decode(raw: &str) -> Result<Cow<'_, str>, &'static str> {
        for (index, _) in raw.match_indices('%') {
            if !raw
                .as_bytes()
                .get(index + 1..index + 3)
                .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit))
            {
                return Err(INVALID);
            }
        }
        let text = percent_decode_str(raw).decode_utf8().map_err(|_| INVALID)?;
        if text.chars().any(char::is_control) {
            return Err(INVALID);
        }
        Ok(text)
    }
    fn v1_hash(value: &str) -> Option<Hash> {
        let mut hash = [0; 20];
        match value.len() {
            40 => hex::decode_to_slice(value, &mut hash).ok()?,
            32 => {
                for (i, ch) in value.bytes().enumerate() {
                    let n = match ch {
                        b'a'..=b'z' => ch - b'a',
                        b'2'..=b'7' => ch - b'2' + 26,
                        _ => return None,
                    };
                    for bit in 0..5 {
                        let pos = i * 5 + bit;
                        hash[pos / 8] |= ((n >> (4 - bit)) & 1) << (7 - pos % 8);
                    }
                }
            }
            _ => return None,
        }
        Some(hash)
    }

    // Check the original authority and path too, before URL normalization can
    // erase a passkey or dot segments. An embedded host is never resolved here.
    fn plain_announce(raw: &str, target: &Url, host: &str) -> bool {
        if !matches!(target.scheme(), "http" | "https" | "udp")
            || !host.contains('.')
            || host.len() > 253
            || host.split('.').any(|s| {
                s.is_empty()
                    || s.len() > 63
                    || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            || matches!(
                host.rsplit('.').next(),
                Some("invalid" | "test" | "internal" | "local" | "localhost" | "onion")
            )
            || host.parse::<std::net::IpAddr>().is_ok()
        {
            return false;
        }
        let Some((_, rest)) = raw.split_once("://") else {
            return false;
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let name = match authority.split_once(':') {
            Some((name, port)) if port.parse::<u16>().is_ok_and(|p| p > 0) => name,
            Some(_) => return false,
            None => authority,
        };
        name.eq_ignore_ascii_case(host)
            && (matches!(path, "announce" | "announce.php")
                || target.scheme() == "udp" && path.is_empty())
    }

    pub(super) fn parse(
        raw: &str,
        mode: Mode,
        approved: &[Tracker],
    ) -> Result<(Hash, Vec<Tracker>, &'static str, usize), &'static str> {
        if raw.len() > 8192
            || raw.contains('#')
            || !raw
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
        {
            return Err(INVALID);
        }
        let mut v1 = None;
        let mut v2 = None;
        let mut listed = Vec::new();
        let mut trackers = 0;
        for (i, part) in raw[8..].split('&').enumerate() {
            if i >= 64 {
                return Err(INVALID);
            }
            let (name, value) = part.split_once('=').ok_or(INVALID)?;
            let name = decode(name)?.to_ascii_lowercase();
            let name = match name.split_once('.') {
                Some((prefix, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                    prefix
                }
                None => name.as_str(),
                _ => return Err(PRIVATE),
            };
            let value = decode(value)?;
            match name {
                "xt" => {
                    let xt = value.to_ascii_lowercase();
                    if let Some(s) = xt.strip_prefix("urn:btih:") {
                        let hash = v1_hash(s).ok_or(INVALID)?;
                        if v1.replace(hash).is_some_and(|old| old != hash) {
                            return Err(INVALID);
                        }
                    } else if let Some(s) = xt.strip_prefix("urn:btmh:1220") {
                        let mut hash = [0; 32];
                        hex::decode_to_slice(s, &mut hash).map_err(|_| INVALID)?;
                        if v2.replace(hash).is_some_and(|old| old != hash) {
                            return Err(INVALID);
                        }
                    } else {
                        return Err(INVALID);
                    }
                }
                "tr" => {
                    trackers += 1;
                    if trackers > 48 {
                        return Err(INVALID);
                    }
                    // Tracker URLs are hints. Only entries from the static public pool are
                    // eligible, and the exact embedded endpoint is preferred.
                    let target = Url::parse(&value).map_err(|_| PRIVATE)?;
                    let host = target.domain().ok_or(PRIVATE)?;
                    if !plain_announce(&value, &target, host) {
                        return Err(PRIVATE);
                    }
                    let Some(port) = target.port_or_known_default() else {
                        continue;
                    };
                    let transport = match target.scheme() {
                        "https" if port == 443 => Transport::Https,
                        "udp" => Transport::Udp,
                        _ => continue,
                    };
                    if let Some(tracker) = approved.iter().copied().find(|tracker| {
                        tracker.transport == transport
                            && tracker.host.eq_ignore_ascii_case(host)
                            && tracker.port == port
                    }) && !listed.contains(&tracker)
                    {
                        listed.push(tracker);
                    }
                }
                "dn" => (),
                "xl" if value.parse::<u64>().is_ok() => (),
                _ => return Err(PRIVATE),
            }
        }
        // BEP 52 uses the first 20 bytes of a v2 info hash for tracker requests.
        // A hybrid link uses its v1 swarm only.
        let (hash, scope) = match (v1, v2) {
            (Some(hash), _) => (hash, "v1"),
            (None, Some(hash)) => (hash[..20].try_into().map_err(|_| INVALID)?, "v2"),
            _ => return Err(INVALID),
        };
        let embedded = listed.len();
        let mut targets = listed;
        if mode == Mode::Public {
            for tracker in approved {
                if !targets.contains(tracker) {
                    targets.push(*tracker);
                }
            }
        }
        if targets.is_empty() {
            return Err("no_approved_tracker");
        }
        Ok((hash, targets, scope, embedded))
    }

    #[cfg(test)]
    mod tests {
        use super::super::TRACKERS;
        use super::*;
        #[test]
        fn public_directory_prioritizes_embedded_trackers_and_supports_udp() {
            let base = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
            for &tracker in TRACKERS {
                let scheme = tracker.transport.name();
                let raw = format!(
                    "{base}&tr={scheme}://{}:{}/announce",
                    tracker.host, tracker.port
                );
                assert_eq!(parse(&raw, Mode::Listed, TRACKERS).unwrap().1, [tracker]);
                let (_, targets, _, embedded) = parse(&raw, Mode::Public, TRACKERS).unwrap();
                assert_eq!(targets[0], tracker);
                assert_eq!(embedded, 1);
                assert_eq!(targets.len(), TRACKERS.len());
                assert_ne!(targets[0], targets[1]);
            }
        }

        #[test]
        fn inspect_every_parameter_before_disclosure() {
            let raw = format!(
                "MAGNET:?XT.1=urn%3Abtih%3A{}&xt=URN:BTIH:{}",
                "0".repeat(40),
                "A".repeat(32)
            );
            let public = |s: &str| parse(s, Mode::Public, TRACKERS);
            assert_eq!(public(&raw).unwrap().0, [0; 20]);
            assert_eq!(
                parse(&raw, Mode::Listed, TRACKERS).unwrap_err(),
                "no_approved_tracker"
            );
            let listed = format!("{raw}&Tr.2=https%3A%2F%2Ftrack3r.site%3A443%2Fannounce");
            assert_eq!(
                parse(&listed, Mode::Listed, TRACKERS).unwrap().1,
                [*TRACKERS
                    .iter()
                    .find(|tracker| tracker.id == "track3r")
                    .unwrap()]
            );
            for suffix in [
                "&xt=urn:btih:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
                "&tr.3=https://track3r.site/private/../announce",
                "&tr=https://track3r.site/announce?passkey=foo",
                "&tr=http://127.0.0.1",
                "&tr=udp://tracker.altrosky.nl:6969/announce?passkey=secret",
                "&tr=udp://opentracker.i2p.rocks:6969/private",
                "&x.pe=example",
                "&dn=%gg",
                "&xt=urn%253Abtih%253Afoo",
                "&private=1",
            ] {
                assert!(public(&format!("{listed}{suffix}")).is_err())
            }
            let v2 = format!("xt=urn:btmh:1220{}", "a".repeat(64));
            assert_eq!(public(&format!("magnet:?{v2}")).unwrap().0, [0xaa; 20]);
            assert_eq!(public(&format!("{raw}&{v2}")).unwrap().2, "v1");
            assert_eq!(public(&format!("magnet:?{v2}")).unwrap().2, "v2");
            let mixed = format!(
                "{raw}&tr=udp://p4p.arenabg.com:1337&tr=http://004430.xyz/announce&tr=https://nyaa.tracker.wf:443/announce"
            );
            let p4p = *TRACKERS
                .iter()
                .find(|tracker| tracker.host == "p4p.arenabg.com")
                .unwrap();
            let mut expected = vec![p4p];
            expected.extend(TRACKERS.iter().copied().filter(|tracker| *tracker != p4p));
            assert_eq!(public(&mixed).unwrap().1, expected);
        }
    }
}
use crate::check::{CheckItem, CheckResult, StatusItem, now_ms};
use futures_util::stream::{FuturesUnordered, StreamExt};
use moka::sync::Cache;
use pansou_core::{LinkStatus, LinkValidity, MagnetActivity, MagnetTrackerReport};
use pansou_net::{
    Limits, ProxyConfig,
    scrape::{Counts, Failure, Hash, Reply, Route},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::{Instant, timeout_at},
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Listed,
    Public,
}
impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Listed => "listed",
            Self::Public => "public",
        }
    }
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Plan {
    revision: String,
    route: String,
    targets: Vec<Target>,
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Target {
    id: String,
    operator: String,
    transport: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Transport {
    Https,
    Udp,
}
impl Transport {
    fn name(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Udp => "udp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Tracker {
    id: &'static str,
    host: &'static str,
    port: u16,
    transport: Transport,
}

// Candidates from ngosang + XIU2. Only this static public pool can receive
// requests, even when a magnet carries arbitrary tracker hints.
// Keep the established HTTPS pair and use UDP for broader fallback coverage.
const TRACKERS: &[Tracker] = &[
    https("aburaya", "tracker.aburaya.live"),
    https("nekomi", "tracker.nekomi.cn"),
    udp("opentrackr", "tracker.opentrackr.org", 1337),
    udp("stealth", "open.stealth.si", 80),
    udp("torrent-eu", "tracker.torrent.eu.org", 451),
    https("7471", "tracker.7471.top"),
    udp("demonii", "open.demonii.com", 1337),
    https("track3r", "track3r.site"),
    https("hloli", "t1.hloli.org"),
    https("pmman", "tracker.pmman.tech"),
    https("therarbg", "ht.therarbg.to"),
    https("gcrenwp", "tracker.gcrenwp.top"),
    https("004430", "004430.xyz"),
    udp("tracker-cl", "open.tracker.cl", 1337),
    udp("desync", "exodus.desync.com", 6969),
    udp("qu-ax", "tracker.qu.ax", 6969),
    udp("theoks", "tracker.theoks.net", 6969),
    udp("i2p-rocks", "opentracker.i2p.rocks", 6969),
    udp("openbittorrent", "tracker.openbittorrent.com", 6969),
    udp("opentor", "opentor.org", 2710),
    udp("altrosky", "tracker.altrosky.nl", 6969),
    udp("arenabg", "p4p.arenabg.com", 1337),
    udp("ducks", "tracker.ducks.party", 1984),
    udp("cyberia", "tracker.cyberia.is", 6969),
    udp("dler", "tracker.dler.org", 6969),
    udp("internetwarriors", "tracker.internetwarriors.net", 1337),
    udp("pirateparty", "tracker.pirateparty.gr", 6969),
    udp("tiny-vps", "tracker.tiny-vps.com", 6969),
];
const MAX_ENDPOINTS: usize = 6;
const PRIMARY_ENDPOINTS: usize = 2;
const RETRY_MS: u128 = 20_000;
const DEFERRED: &str = "endpoint_deferred";

const fn https(id: &'static str, host: &'static str) -> Tracker {
    Tracker {
        id,
        host,
        port: 443,
        transport: Transport::Https,
    }
}
const fn udp(id: &'static str, host: &'static str, port: u16) -> Tracker {
    Tracker {
        id,
        host,
        port,
        transport: Transport::Udp,
    }
}
const GRANT_MS: u128 = 30 * 60 * 1000;
const MAX_HASHES: usize = 20;
// Anonymous searches share one public scope. Authenticated names only come
// from the same middleware as search, never from the check request body.
type Audience = Option<[u8; 32]>;
type Grant = (Audience, [u8; 32]);
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    actor: Audience,
    mode: Mode,
    target: Tracker,
    hash: Hash,
}
#[derive(Clone, Copy)]
struct Observation {
    counts: Result<Counts, &'static str>,
    at: u128,
    end: u128,
}

struct Query {
    grant: Grant,
    until: u128,
    scope: &'static str,
    embedded: usize,
    keys: Vec<Key>,
}
impl Query {
    fn plan(&self, service: &Magnets, keys: &[Key]) -> Plan {
        Plan {
            revision: format!("{}-{}", service.revision, self.keys[0].mode.name()),
            route: service.route.name().into(),
            targets: keys
                .iter()
                .map(|k| Target {
                    id: k.target.id.to_string(),
                    operator: format!("{}:{}", k.target.host, k.target.port),
                    transport: k.target.transport.name().into(),
                })
                .collect(),
        }
    }
}

struct Actor {
    // Single flight per principal. Followers re-read the endpoint cache after the leader exits.
    active: Mutex<()>,
    queue: Semaphore,
    sent: Mutex<VecDeque<(Instant, usize)>>,
}
struct Endpoint {
    next: Instant,
    failures: u8,
    limit: usize,
}
pub(crate) struct Magnets {
    revision: String,
    approved: &'static [Tracker],
    route: Route,
    actors: Cache<Audience, Arc<Actor>>,
    grants: Cache<Grant, u128>,
    observations: Cache<Key, Observation>,
    endpoints: HashMap<Tracker, Mutex<Endpoint>>,
    slots: Semaphore,
    limits: Arc<Limits>,
    #[cfg(test)]
    mock: Option<Mock>,
}
#[cfg(test)]
type Mock = Arc<dyn Fn(&str, &[Hash]) -> Result<Reply, Failure> + Sync + Send>;

impl Magnets {
    pub fn configured(limits: Arc<Limits>, bytes: usize, proxy: &ProxyConfig) -> Option<Self> {
        let Some(route) = Route::from_config(proxy) else {
            tracing::warn!("magnet checks disabled: deployment proxy cannot pin tracker addresses");
            return None;
        };
        if !limits.supports_scrape() || bytes < 16384 {
            tracing::warn!("magnet checks disabled: independent check capacity unavailable");
            return None;
        }
        Self::new(limits, bytes, route, TRACKERS)
    }
    fn new(
        limits: Arc<Limits>,
        bytes: usize,
        route: Route,
        approved: &'static [Tracker],
    ) -> Option<Self> {
        let endpoints = approved
            .iter()
            .map(|&t| {
                (
                    t,
                    Mutex::new(Endpoint {
                        next: Instant::now(),
                        failures: 0,
                        limit: MAX_HASHES,
                    }),
                )
            })
            .collect();
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).ok()?;
        Some(Self {
            revision: hex::encode(nonce),
            approved,
            route,
            actors: Cache::builder()
                .max_capacity(128)
                .time_to_idle(Duration::from_secs(120))
                .build(),
            endpoints,
            grants: Cache::builder()
                .eviction_policy(moka::policy::EvictionPolicy::lru())
                .max_capacity((bytes / 2 / 256) as u64)
                .time_to_live(Duration::from_millis(GRANT_MS as u64))
                .build(),
            observations: Cache::builder()
                .eviction_policy(moka::policy::EvictionPolicy::lru())
                .max_capacity((bytes / 2 / 512) as u64)
                .time_to_live(Duration::from_secs(900))
                .build(),
            slots: Semaphore::new(MAX_ENDPOINTS),
            limits,
            #[cfg(test)]
            mock: None,
        })
    }
    pub fn usage(&self) -> u64 {
        self.grants.entry_count() * 256 + self.observations.entry_count() * 512
    }
    fn query(
        &self,
        user: Option<&str>,
        source: &str,
        url: &str,
        password: &str,
        mode: Mode,
        from_search: bool,
    ) -> Result<Query, &'static str> {
        if !password.is_empty() || source.is_empty() {
            return Err("not_authorized");
        }
        let (hash, targets, scope, embedded) = input::parse(url, mode, self.approved)?;
        let actor: Audience = user.map(|name| Sha256::digest(name).into());
        let grant: Grant = (
            actor,
            Sha256::new()
                .chain_update(source)
                .chain_update([0])
                .chain_update(url)
                .finalize()
                .into(),
        );
        let now = now_ms();
        let until = if from_search {
            self.grants.insert(grant, now + GRANT_MS);
            now + GRANT_MS
        } else {
            self.grants
                .get(&grant)
                .filter(|&end| end > now)
                .ok_or("not_authorized")?
        };
        let keys = targets
            .into_iter()
            .map(|target| Key {
                actor,
                mode,
                target,
                hash,
            })
            .collect();
        Ok(Query {
            grant,
            until,
            scope,
            embedded,
            keys,
        })
    }
    fn authorized(&self, q: &Query) -> bool {
        let now = now_ms();
        q.until > now && self.grants.get(&q.grant).is_some_and(|end| end > now)
    }
    // Check eligibility separately from the lifetime of a displayable result.
    fn round(&self, q: &Query) -> (Vec<Key>, Option<u128>) {
        let now = now_ms();
        let mut keys = Vec::with_capacity(MAX_ENDPOINTS);
        let mut due = Vec::new();
        let mut last = 0;
        let mut deferred_until = None;
        for &key in &q.keys {
            match self.observations.get(&key) {
                Some(o) if o.counts == Err(DEFERRED) => {
                    last = last.max(o.at);
                    if o.end > now {
                        deferred_until =
                            Some(deferred_until.map_or(o.end, |end: u128| end.min(o.end)));
                    } else if due.len() < MAX_ENDPOINTS {
                        due.push(key);
                    }
                }
                Some(o) => last = last.max(o.at),
                None if keys.len() < MAX_ENDPOINTS => keys.push(key),
                None => (),
            }
        }
        if !due.is_empty() && keys.len() < MAX_ENDPOINTS {
            keys.extend(due.into_iter().take(MAX_ENDPOINTS - keys.len()));
            keys.sort_by_key(|key| q.keys.iter().position(|candidate| candidate == key));
        }
        let retry_at = match (keys.is_empty(), last) {
            (false, 0) => None,
            (false, _) => Some(last + RETRY_MS),
            (true, _) => deferred_until.map(|end| end.max(last + RETRY_MS)),
        }
        .filter(|&end| end < q.until);
        (keys, retry_at)
    }
    fn cached(&self, k: &Key) -> Option<Observation> {
        self.observations.get(k).filter(|v| v.end > now_ms())
    }
    pub fn search(
        &self,
        user: Option<&str>,
        source: &str,
        url: &str,
        password: &str,
    ) -> MagnetActivity {
        match self.query(user, source, url, password, Mode::Public, true) {
            Ok(query) => self.aggregate(&query, None, false).0,
            Err(reason) => unknown(reason),
        }
    }
    fn prepare(
        &self,
        user: Option<&str>,
        item: &CheckItem,
        proxy: &str,
    ) -> Result<Query, &'static str> {
        if !proxy.is_empty() {
            return Err("route_unavailable");
        }
        self.query(
            user,
            &item.source,
            &item.url,
            &item.password,
            item.magnet_activity.ok_or("not_authorized")?,
            false,
        )
    }
    // The API keeps checked_at even for a failed attempt. Only a real report has observed_at.
    fn aggregate(
        &self,
        q: &Query,
        skipped: Option<&'static str>,
        details: bool,
    ) -> (MagnetActivity, u128) {
        let mut last_attempt = None;
        let mut activity = unknown("not_checked");
        let mut best = None;
        let mut failure_end = q.until;
        for (index, k) in q.keys.iter().enumerate() {
            let Some(value) = self.cached(k) else {
                continue;
            };
            if value.counts == Err(DEFERRED) {
                continue;
            }
            activity.consulted += 1;
            if details {
                let counts = value.counts.ok();
                activity.tracker_reports.push(MagnetTrackerReport {
                    id: k.target.id,
                    operator: format!("{}:{}", k.target.host, k.target.port),
                    transport: k.target.transport.name(),
                    embedded: index < q.embedded,
                    reason: value.counts.err(),
                    seeders: counts.map(|v| v.0),
                    leechers: counts.map(|v| v.1),
                });
            }
            last_attempt = Some(value.at.max(last_attempt.unwrap_or(0)));
            let (seeders, leechers) = match value.counts {
                Ok(v) => v,
                Err(reason) => {
                    failure_end = failure_end.min(value.end);
                    activity.reason = Some(reason);
                    continue;
                }
            };
            activity.reports += 1;
            // Keep the expiry attached to the report that wins aggregation. A
            // zero or weaker report from another endpoint must not shorten the
            // lifetime of a positive report.
            let candidate = (seeders, leechers, value.at, k.target.id, value.end);
            best = Some(candidate.max(best.unwrap_or(candidate)));
        }
        activity.partial = activity.reports < activity.consulted;
        let skipped = skipped.filter(|_| !best.is_some_and(|(seeders, ..)| seeders > 0));
        activity.budget_limited = skipped == Some("budget_limited");
        if activity.consulted > 0 && activity.reports == 0 {
            activity.expires_at = Some(failure_end);
        }
        if let Some((seeders, leechers, at, target, report_end)) = best {
            activity.expires_at = Some(report_end.min(q.until));
            activity.status = match (seeders, leechers) {
                (0, 0) => "none_reported",
                (0, _) => "peers_only",
                _ => "seeded",
            };
            activity.grade = Some(match seeders {
                50.. => "S",
                10.. => "A",
                3.. => "B",
                1.. => "C",
                _ if leechers > 0 => "D",
                _ => "E",
            });
            activity.seeders = Some(seeders);
            activity.leechers = Some(leechers);
            activity.observed_at = Some(at);
            activity.reported_by = Some(target.to_string());
            activity.source = Some("tracker");
            activity.scope = Some(q.scope);
            activity.reason = skipped;
        } else if activity.consulted == 0 && skipped.is_some() {
            activity.reason = skipped;
        }
        if activity.status != "seeded" {
            let (keys, retry_at) = self.round(q);
            activity.retry_at = retry_at;
            if skipped.is_some() && !keys.is_empty() {
                let next = now_ms() + RETRY_MS;
                activity.retry_at =
                    Some(retry_at.map_or(next, |at| at.max(next))).filter(|&at| at < q.until);
            }
        }
        let checked_at = activity.observed_at.or(last_attempt).unwrap_or_else(now_ms);
        (activity, checked_at)
    }
}

pub(crate) fn unknown(reason: &'static str) -> MagnetActivity {
    MagnetActivity {
        status: "unknown",
        reason: Some(reason),
        grade: None,
        scope: None,
        source: None,
        seeders: None,
        leechers: None,
        reported_by: None,
        reports: 0,
        consulted: 0,
        tracker_reports: Vec::new(),
        partial: false,
        budget_limited: reason == "budget_limited",
        observed_at: None,
        expires_at: None,
        retry_at: None,
    }
}
pub(crate) fn validity(a: &MagnetActivity) -> LinkValidity {
    if a.status == "seeded" && a.expires_at.is_some_and(|end| end > now_ms()) {
        LinkValidity {
            status: LinkStatus::Valid,
            checked_at: a.observed_at,
            expires_at: a.expires_at,
        }
    } else {
        LinkValidity::default()
    }
}
pub(crate) fn status(
    service: Option<&Magnets>,
    user: Option<&str>,
    item: &CheckItem,
    proxy: &str,
) -> StatusItem {
    let result = service.ok_or("disabled").and_then(|s| {
        s.prepare(user, item, proxy).map(|q| {
            let (keys, _) = s.round(&q);
            let targets = if keys.is_empty() {
                &q.keys[..q.keys.len().min(MAX_ENDPOINTS)]
            } else {
                &keys
            };
            (
                s.aggregate(&q, None, item.magnet_details).0,
                q.plan(s, targets),
            )
        })
    });
    let (activity, activity_plan) = match result {
        Ok((a, p)) => (a, Some(p)),
        Err(reason) => (unknown(reason), None),
    };
    StatusItem {
        validity: validity(&activity),
        activity: Some(activity),
        activity_plan,
    }
}

struct Batch {
    target: Tracker,
    mode: Mode,
    keys: Vec<Key>,
    embedded: usize,
    primary: usize,
}
struct Work {
    query: Result<Query, &'static str>,
    selected: Vec<Key>,
    skipped: Option<&'static str>,
    joined: bool,
}
impl Magnets {
    async fn dispatch(
        &self,
        actor: &Actor,
        target: Tracker,
        hashes: &[Hash],
        deadline: Instant,
    ) -> Option<Result<Reply, Failure>> {
        let unavailable = || Failure::Busy;
        let Ok(_slot) = self.slots.try_acquire() else {
            return Some(Err(unavailable()));
        };
        let mut endpoint = self.endpoints[&target].try_lock().ok()?;
        let now = Instant::now();
        if endpoint.next > now || hashes.len() > endpoint.limit {
            return None;
        }
        {
            let mut times = actor.sent.lock().await;
            times.retain(|(t, _)| now.duration_since(*t) < Duration::from_secs(60));
            // Each cold hash may be sent to six trackers. Small visible batches
            // share the same hash budget as two full six-endpoint screens.
            if times.len() >= 60 || times.iter().map(|(_, n)| n).sum::<usize>() + hashes.len() > 240
            {
                return Some(Err(Failure::Busy));
            }
            times.push_back((now, hashes.len()));
        }
        endpoint.next = now + Duration::from_secs(1);
        let result = timeout_at(deadline, async {
            #[cfg(test)]
            if let Some(mock) = &self.mock {
                tokio::task::yield_now().await;
                return mock(target.host, hashes);
            }
            match target.transport {
                Transport::Https => {
                    self.limits
                        .scrape(&self.route, target.host.as_ref(), hashes)
                        .await
                }
                Transport::Udp => {
                    self.limits
                        .scrape_udp(&self.route, target.host.as_ref(), target.port, hashes)
                        .await
                }
            }
        })
        .await
        .unwrap_or(Err(Failure::Timeout));
        let delay = match &result {
            Ok(reply) => {
                endpoint.failures = 0;
                reply.interval
            }
            Err(Failure::Limited(delay)) => *delay,
            Err(Failure::TooLong) => {
                endpoint.limit = (hashes.len() / 2).max(1);
                Duration::from_secs(30)
            }
            Err(_) => {
                endpoint.failures += 1;
                if endpoint.failures >= 3 {
                    endpoint.failures = 0;
                    Duration::from_secs(300)
                } else {
                    Duration::ZERO
                }
            }
        };
        let now = Instant::now();
        endpoint.next = endpoint.next.max(
            now.checked_add(delay)
                .unwrap_or(now + Duration::from_secs(315360000)),
        );
        Some(result)
    }
    fn cold<'a>(&self, work: &'a Work) -> Option<&'a Query> {
        let q = work.query.as_ref().ok()?;
        if !self.authorized(q) || self.has_seed(q) {
            return None;
        }
        let (keys, retry_at) = self.round(q);
        if retry_at.is_some_and(|at| at > now_ms())
            || !work.selected.iter().any(|key| keys.contains(key))
        {
            return None;
        }
        Some(q)
    }
    async fn run(&self, work: &mut [Work], deadline: Instant) {
        let Some(first) = work.iter().find_map(|w| self.cold(w)) else {
            return;
        };
        let actor = self.actors.get_with(first.keys[0].actor, || {
            Arc::new(Actor {
                active: Mutex::new(()),
                queue: Semaphore::new(16),
                sent: Mutex::default(),
            })
        });
        let Ok(_waiter) = actor.queue.try_acquire() else {
            self.skip(work, "budget_limited");
            return;
        };
        // A follower may receive the leader's observations while waiting.
        for w in &mut *work {
            w.joined = self.cold(w).is_some();
        }
        let Ok(_serial) = timeout_at(deadline, actor.active.lock()).await else {
            self.skip(work, "timeout");
            return;
        };
        if deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(500) {
            self.skip(work, "timeout");
            return;
        }
        // Coalesce hashes by endpoint. Prefer embedded trackers in mixed batches.
        let mut admitted = HashSet::new();
        let mut groups: Vec<Batch> = Vec::new();
        for w in &mut *work {
            if self.cold(w).is_none() {
                continue;
            }
            w.joined = true;
            let Ok(q) = &w.query else { continue };
            let hash = q.keys[0].hash;
            if admitted.len() >= MAX_HASHES && !admitted.contains(&hash) {
                w.skipped = Some("budget_limited");
                continue;
            }
            admitted.insert(hash);
            let (pending, _) = self.round(q);
            let embedded = &q.keys[..q.embedded];
            for (index, &key) in w.selected.iter().enumerate() {
                if !pending.contains(&key) {
                    continue;
                }
                if let Some(group) = groups
                    .iter_mut()
                    .find(|g| g.target == key.target && g.mode == key.mode)
                {
                    if !group.keys.contains(&key) {
                        group.keys.push(key);
                    }
                    group.embedded += usize::from(embedded.contains(&key));
                    group.primary += usize::from(index < PRIMARY_ENDPOINTS);
                } else {
                    groups.push(Batch {
                        target: key.target,
                        mode: key.mode,
                        keys: vec![key],
                        embedded: usize::from(embedded.contains(&key)),
                        primary: usize::from(index < PRIMARY_ENDPOINTS),
                    });
                }
            }
        }
        groups.sort_by_key(|g| std::cmp::Reverse((g.embedded, g.primary, g.keys.len())));
        let mut remaining = groups.split_off(groups.len().min(PRIMARY_ENDPOINTS));
        let first_deadline = if remaining.is_empty() {
            deadline
        } else {
            // Keep time for the fallback even if a primary is unresponsive.
            Instant::now()
                + deadline
                    .saturating_duration_since(Instant::now())
                    .mul_f32(0.55)
        };
        self.run_groups(&actor, &mut groups, work, first_deadline)
            .await;
        for group in &mut remaining {
            group.keys.retain(|key| {
                work.iter().any(|w| {
                    let Ok(q) = &w.query else { return false };
                    w.joined && self.authorized(q) && q.keys.contains(key) && !self.has_seed(q)
                })
            });
        }
        remaining.retain(|group| !group.keys.is_empty());
        let fallback =
            if deadline.saturating_duration_since(Instant::now()) >= Duration::from_millis(250) {
                remaining.len().min(MAX_ENDPOINTS - groups.len())
            } else {
                0
            };
        let omitted = remaining.split_off(fallback);
        for w in &mut *work {
            if let Ok(q) = &w.query
                && w.joined
                && !self.has_seed(q)
                && omitted
                    .iter()
                    .any(|group| group.keys.iter().any(|key| q.keys.contains(key)))
            {
                w.skipped = Some("budget_limited");
            }
        }
        self.run_groups(&actor, &mut remaining, work, deadline)
            .await;
    }
    fn has_seed(&self, q: &Query) -> bool {
        q.keys.iter().any(|key| {
            self.cached(key)
                .is_some_and(|o| o.counts.is_ok_and(|v| v.0 > 0))
        })
    }
    async fn run_groups(
        &self,
        actor: &Actor,
        groups: &mut [Batch],
        work: &mut [Work],
        deadline: Instant,
    ) {
        for group in &mut *groups {
            if let Ok(endpoint) = self.endpoints[&group.target].try_lock() {
                for w in &mut *work {
                    if w.joined
                        && w.query.as_ref().is_ok_and(|q| {
                            group
                                .keys
                                .iter()
                                .skip(endpoint.limit)
                                .any(|key| q.keys.contains(key))
                        })
                    {
                        w.skipped = Some("budget_limited");
                    }
                }
                group.keys.truncate(endpoint.limit);
            }
        }
        let mut requests = groups
            .iter()
            .map(|group| async move {
                let hashes: Vec<_> = group.keys.iter().map(|k| k.hash).collect();
                let result = self.dispatch(actor, group.target, &hashes, deadline).await;
                (group, result)
            })
            .collect::<FuturesUnordered<_>>();
        while let Some((group, result)) = requests.next().await {
            for key in &group.keys {
                let mut accepted = false;
                for w in &mut *work {
                    let Ok(q) = &w.query else { continue };
                    if w.joined && q.keys.contains(key) && self.authorized(q) {
                        if matches!(result, None | Some(Err(Failure::Busy))) {
                            w.skipped.get_or_insert("rate_limited");
                        }
                        accepted |= !matches!(result, Some(Err(Failure::Busy)));
                    }
                }
                if accepted {
                    let value = if let Some(result) = &result {
                        observation(result, &key.hash)
                    } else {
                        let at = now_ms();
                        Observation {
                            counts: Err(DEFERRED),
                            at,
                            end: at + 60_000,
                        }
                    };
                    self.observations.insert(*key, value);
                }
            }
        }
    }
    fn skip(&self, work: &mut [Work], reason: &'static str) {
        for w in work {
            if self.cold(w).is_some() {
                w.skipped = Some(reason)
            }
        }
    }
}
fn observation(result: &Result<Reply, Failure>, hash: &Hash) -> Observation {
    let at = now_ms();
    let report = match result {
        Ok(reply) => reply
            .files
            .get(hash)
            .ok_or("missing_key")
            .and_then(|&counts| {
                let ttl = Duration::from_secs(match counts {
                    (0, 0) => 120,
                    (0, _) => 300,
                    _ => 900,
                });
                let remaining = reply
                    .max_age
                    .unwrap_or(ttl)
                    .min(ttl)
                    .saturating_sub(reply.age);
                if remaining.as_millis() == 0 {
                    Err("stale_response")
                } else {
                    Ok((counts, remaining.as_millis()))
                }
            }),
        Err(f) => Err(match f {
            Failure::Stale => "stale_response",
            Failure::Limited(_) | Failure::Busy => "rate_limited",
            Failure::Timeout => "timeout",
            Failure::Unavailable => "tracker_unavailable",
            _ => "invalid_response",
        }),
    };
    match report {
        Ok((counts, ttl)) => Observation {
            counts: Ok(counts),
            at,
            end: at + ttl,
        },
        Err(e) => Observation {
            counts: Err(e),
            at,
            end: at + 30000,
        },
    }
}

fn is_ordered_subset(all: &[Target], supplied: &[Target]) -> bool {
    let mut all = all.iter();
    supplied
        .iter()
        .all(|target| all.any(|candidate| candidate == target))
}

pub(crate) async fn check(
    service: Option<&Magnets>,
    user: Option<&str>,
    proxy: &str,
    items: Vec<(usize, CheckItem)>,
    deadline: Instant,
) -> Vec<(usize, CheckResult)> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut work = items
        .iter()
        .map(|(_, item)| {
            let mut selected = Vec::new();
            let mut skipped = None;
            let query = service.ok_or("disabled").and_then(|s| {
                let q = s.prepare(user, item, proxy)?;
                let (keys, retry_at) = s.round(&q);
                let targets = if keys.is_empty() {
                    &q.keys[..q.keys.len().min(MAX_ENDPOINTS)]
                } else {
                    &keys
                };
                let supplied = item.activity_plan.as_ref().ok_or("policy_changed")?;
                if supplied != &q.plan(s, targets) {
                    // A concurrent request can advance the plan between status and check.
                    // Reuse the resulting observations without sending to unapproved targets.
                    if supplied.revision != format!("{}-{}", s.revision, q.keys[0].mode.name())
                        || supplied.route != s.route.name()
                        || !(s.has_seed(&q)
                            || keys.is_empty()
                            || retry_at.is_some()
                            || q.keys.iter().any(|key| s.observations.get(key).is_some()))
                        || supplied.targets.is_empty()
                        || supplied.targets.len() > MAX_ENDPOINTS
                        || !is_ordered_subset(&q.plan(s, &q.keys).targets, &supplied.targets)
                    {
                        return Err("policy_changed");
                    }
                    if !keys.is_empty() && retry_at.is_none() {
                        skipped = Some("budget_limited");
                    }
                } else {
                    selected = keys;
                }
                Ok(q)
            });
            Work {
                query,
                selected,
                skipped,
                joined: false,
            }
        })
        .collect::<Vec<_>>();
    if let Some(s) = service {
        s.run(&mut work, deadline).await
    }
    items
        .into_iter()
        .zip(work)
        .map(|((index, item), w)| {
            let (a, checked_at) = match (service, w.query) {
                (Some(s), Ok(q)) if s.authorized(&q) => s.aggregate(&q, w.skipped, true),
                (_, Err(reason)) => (unknown(reason), now_ms()),
                _ => (unknown("not_authorized"), now_ms()),
            };
            let validity = validity(&a);
            let result = CheckResult {
                disk_type: item.disk_type,
                url: item.url,
                normalized_url: String::new(),
                summary: match a.status {
                    "seeded" => format!(
                        "Tracker 报告 {} 个完整做种节点，实际可连接性未知",
                        a.seeders.unwrap_or_default()
                    ),
                    "peers_only" => "仅见未完成节点".into(),
                    "none_reported" => "暂未报告节点".into(),
                    _ => "暂无法确认磁力活跃度".into(),
                },
                state: if validity.status == LinkStatus::Valid {
                    "ok"
                } else {
                    "uncertain"
                },
                cache_hit: !w.joined && a.consulted > 0,
                checked_at,
                expires_at: a.expires_at.unwrap_or(checked_at),
                validity,
                activity: Some(a),
            };
            (index, result)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckRequest, Progress, SearchView, Service};
    use pansou_core::{Budget, Config, Link, Record, SearchRequest, ValidityMode};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ALICE: Option<&str> = Some("alice");
    const SOURCE: &str = "plugin:dygang";
    fn url(n: u8) -> String {
        format!("magnet:?xt=urn:btih:{}", hex::encode([n; 20]))
    }
    fn fixture(mock: Mock) -> Magnets {
        let mut m = Magnets::new(
            Arc::new(Limits::new(8, &Budget::from_env(1, false))),
            1 << 20,
            Route::from_config(&ProxyConfig::default()).unwrap(),
            &TRACKERS[..2],
        )
        .unwrap();
        m.mock = Some(mock);
        m
    }
    fn item(m: &Magnets, n: u8) -> CheckItem {
        item_for(m, n, ALICE)
    }
    fn item_for(m: &Magnets, n: u8, user: Option<&str>) -> CheckItem {
        let mut i = CheckItem {
            disk_type: "magnet".into(),
            url: url(n),
            source: SOURCE.into(),
            magnet_activity: Some(Mode::Public),
            ..Default::default()
        };
        i.activity_plan = status(Some(m), user, &i, "").activity_plan;
        i
    }
    fn batch(items: Vec<CheckItem>) -> CheckRequest {
        CheckRequest {
            items,
            view_token: String::new(),
            proxy: String::new(),
            proxy_url: String::new(),
        }
    }
    fn reply(files: impl IntoIterator<Item = (Hash, Counts)>) -> Reply {
        Reply {
            files: files.into_iter().collect(),
            age: Duration::ZERO,
            max_age: None,
            interval: Duration::ZERO,
        }
    }
    fn deadline() -> Instant {
        Instant::now() + Duration::from_millis(2500)
    }

    #[tokio::test]
    async fn same_api_keeps_order_isolates_actors_and_filters_both_views() -> anyhow::Result<()> {
        exercise_activity(None).await?;
        exercise_activity(ALICE).await
    }

    async fn exercise_activity(caller: Option<&str>) -> anyhow::Result<()> {
        let mut service = Service::with_plugins_and_proxy(
            Config {
                cache: None,
                ..Config::with_workers(1)
            },
            vec![],
            ProxyConfig::default(),
        )?;
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let mut m = fixture(Arc::new(move |host, hashes| {
            count.fetch_add(1, Ordering::Relaxed);
            assert!(["tracker.aburaya.live", "tracker.nekomi.cn"].contains(&host));
            assert_eq!(hashes, &[[1; 20]]);
            Ok(reply([([1; 20], (8, 3))]))
        }));
        if caller.is_none() {
            m.route = Route::from_config(&ProxyConfig::new(
                "socks5://127.0.0.1:1080".into(),
                String::new(),
            ))
            .unwrap();
        }
        assert!(item_for(&m, 1, caller).activity_plan.is_none());
        Arc::get_mut(&mut service).unwrap().check.magnets = Some(m);
        let m = service.check.magnets.as_ref().unwrap();
        let selected = || item_for(m, 1, caller);
        let view = |mode| SearchView {
            req: SearchRequest {
                kw: "demo".into(),
                res: "all".into(),
                validity: mode,
                ..Default::default()
            },
            plugins: vec![],
            tg: None,
            combination: None,
            plugin_progress: vec![Progress::cached(Arc::new(pansou_cache::Snapshot {
                records: vec![Record {
                    unique_id: "dygang-1".into(),
                    title: "Demo".into(),
                    datetime: "2026-12-28T00:00:00Z".into(),
                    links: vec![Link {
                        kind: "magnet".into(),
                        url: url(1),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }))],
            supplements: vec![],
        };
        let before = service
            .render_search_for(view(ValidityMode::ValidOrUnknown), caller)
            .await;
        assert_eq!(
            before.merged_by_type["magnet"][0]
                .activity
                .as_ref()
                .unwrap()
                .reason,
            Some("not_checked")
        );
        let cloud = CheckItem {
            url: "https://example.invalid/item".into(),
            disk_type: "other".into(),
            ..Default::default()
        };
        let first = batch(vec![selected(), cloud, selected()]);
        let status = service
            .check_status_for(batch(vec![selected()]), caller)
            .await?;
        let plan = status.results[0].activity_plan.as_ref().unwrap();
        assert_eq!(
            plan.route,
            if caller.is_none() {
                "socks5-v4"
            } else {
                "direct-v4"
            }
        );
        let mut altered = selected();
        altered.activity_plan.as_mut().unwrap().route = "other".into();
        let refused = service
            .check_links_for(batch(vec![altered, item_for(m, 2, caller)]), caller)
            .await?;
        assert_eq!(
            refused.results[0].activity.as_ref().unwrap().reason,
            Some("policy_changed")
        );
        assert_eq!(
            refused.results[1].activity.as_ref().unwrap().reason,
            Some("not_authorized")
        );
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        let response = service.check_links_for(first, caller).await?;
        assert_eq!(response.results[1].state, "unsupported");
        assert!(response.results[1].activity.is_none());
        for i in [0, 2] {
            let r = &response.results[i];
            assert_eq!(r.state, "ok");
            assert_eq!(r.validity.status, LinkStatus::Valid);
            assert_eq!(r.activity.as_ref().unwrap().grade, Some("B"));
            assert!((899000..=900000).contains(&(r.expires_at - r.checked_at)));
            assert!(!r.cache_hit);
        }
        let again = service
            .check_links_for(batch(vec![selected()]), caller)
            .await?;
        assert!(again.results[0].cache_hit);
        assert_eq!(again.results[0].checked_at, response.results[0].checked_at);
        assert_eq!(
            service
                .check_status_for(batch(vec![selected()]), caller)
                .await?
                .results[0]
                .status,
            LinkStatus::Valid
        );
        let after = service
            .render_search_for(view(ValidityMode::Valid), caller)
            .await;
        assert_eq!(after.total, 1);
        assert_eq!(after.result_validity[0][0].status, LinkStatus::Valid);
        assert_eq!(
            after.merged_by_type["magnet"][0]
                .activity
                .as_ref()
                .unwrap()
                .seeders,
            Some(8)
        );
        for user in [None, ALICE, Some("bob"), Some("anonymous")] {
            if user == caller {
                continue;
            }
            assert!(item_for(m, 1, user).activity_plan.is_none());
            assert_eq!(
                service
                    .render_search_for(view(ValidityMode::Valid), user)
                    .await
                    .total,
                0
            );
            assert!(item_for(m, 1, user).activity_plan.is_some());
            assert_eq!(
                service
                    .check_status_for(batch(vec![selected()]), user)
                    .await?
                    .results[0]
                    .status,
                LinkStatus::Unknown
            );
        }
        assert_eq!(hits.load(Ordering::Relaxed), 2);
        service.shutdown().await
    }

    #[tokio::test]
    async fn positive_report_wins_over_zero_partial_and_expiration() {
        let m = fixture(Arc::new(|host, hashes| {
            if host == "tracker.aburaya.live" {
                assert_eq!(hashes.len(), 5);
                Ok(reply([
                    ([1; 20], (51, 0)),
                    ([2; 20], (0, 5)),
                    ([3; 20], (0, 0)),
                    ([4; 20], (0, 4)),
                ]))
            } else {
                assert_eq!(hashes.len(), 5);
                assert!(hashes.contains(&[1; 20]));
                Ok(reply([
                    ([2; 20], (8, 1)),
                    ([3; 20], (0, 0)),
                    ([4; 20], (0, 7)),
                ]))
            }
        }));
        let rows = (1..=5)
            .map(|n| {
                m.search(ALICE, SOURCE, &url(n), "");
                (n as usize, item(&m, n))
            })
            .collect();
        let results = check(Some(&m), ALICE, "", rows, deadline()).await;
        for ((_, r), (status, grade, ttl)) in results.iter().zip([
            ("seeded", Some("S"), 900000),
            ("seeded", Some("B"), 900000),
            ("none_reported", Some("E"), 120000),
            ("peers_only", Some("D"), 300000),
            ("unknown", None, 30000),
        ]) {
            let a = r.activity.as_ref().unwrap();
            assert_eq!((a.status, a.grade), (status, grade));
            assert!(r.expires_at.saturating_sub(r.checked_at).abs_diff(ttl) < 500);
            assert_ne!(r.validity.status, LinkStatus::Invalid);
        }
        let positive = results[1].1.activity.as_ref().unwrap();
        assert_eq!((positive.seeders, positive.leechers), (Some(8), Some(1)));
        assert_eq!(results[1].1.validity.status, LinkStatus::Valid);
        let missing = results[4].1.activity.as_ref().unwrap();
        assert!(missing.partial);
        assert_eq!(missing.seeders, None);
        let k = m.prepare(ALICE, &item(&m, 1), "").unwrap().keys[0];
        let old = m.cached(&k).unwrap();
        m.observations.insert(
            k,
            Observation {
                end: now_ms(),
                ..old
            },
        );
        assert_eq!(
            status(Some(&m), ALICE, &item(&m, 1), "").status,
            LinkStatus::Unknown
        );
    }

    #[tokio::test]
    async fn no_permission_no_plan_no_disclosure() {
        let m = fixture(Arc::new(|_, _| panic!("unauthorized request")));
        m.search(ALICE, SOURCE, &url(1), "");
        let mut no_plan = item(&m, 1);
        no_plan.activity_plan = None;
        let mut changed = item(&m, 1);
        changed.activity_plan.as_mut().unwrap().targets.reverse();
        let mut restricted = item(&m, 1);
        restricted
            .url
            .push_str("&tr=https://track3r.site/announce?private=1");
        let mut source = item(&m, 1);
        source.source = "tg:dygang".into();
        let results = check(
            Some(&m),
            ALICE,
            "",
            vec![
                (0, no_plan),
                (1, changed),
                (2, restricted),
                (3, source),
                (4, item(&m, 2)),
            ],
            deadline(),
        )
        .await;
        for (index, result) in results {
            let a = result.activity.unwrap();
            assert_eq!(
                a.reason,
                Some(if index < 2 {
                    "policy_changed"
                } else {
                    "not_authorized"
                })
            );
            assert_eq!(a.consulted, 0);
        }
        assert!(
            status(Some(&m), ALICE, &item(&m, 1), "https://proxy.invalid")
                .activity_plan
                .is_none()
        );
        assert_eq!(
            m.search(ALICE, SOURCE, &url(1), "code").reason,
            Some("not_authorized")
        );
        m.grants.invalidate_all();
        assert!(item(&m, 1).activity_plan.is_none());
    }

    #[tokio::test]
    async fn coalesces_overlapping_requests_and_caps_unique_hashes() {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let m = fixture(Arc::new(move |_, hashes| {
            count.fetch_add(1, Ordering::Relaxed);
            assert_eq!(hashes.len(), 20);
            Ok(reply(hashes.iter().map(|&k| (k, (1, 0)))))
        }));
        for n in 0..21 {
            m.search(ALICE, SOURCE, &url(n), "");
        }
        let work = || (0..21).map(|n| (n as usize, item(&m, n))).collect();
        let (a, b) = tokio::join!(
            check(Some(&m), ALICE, "", work(), deadline()),
            check(Some(&m), ALICE, "", vec![(0, item(&m, 0))], deadline())
        );
        assert_eq!(hits.load(Ordering::Relaxed), 2);
        assert!(a[20].1.activity.as_ref().unwrap().budget_limited);
        assert_eq!(b[0].1.validity.status, LinkStatus::Valid);
        assert!(!b[0].1.cache_hit);
    }

    #[tokio::test]
    async fn cached_failures_and_zeroes_do_not_start_another_fallback() {
        let m = fixture(Arc::new(|_, _| panic!("warm hit attempted network")));
        for (n, counts) in [(1, Err("timeout")), (2, Ok((0, 0))), (3, Ok((0, 5)))] {
            m.search(ALICE, SOURCE, &url(n), "");
            let request = item(&m, n);
            let key = m.prepare(ALICE, &request, "").unwrap().keys[0];
            let at = now_ms() - 1000;
            m.observations.insert(
                key,
                Observation {
                    counts,
                    at,
                    end: at + 30000,
                },
            );
            let result = check(Some(&m), ALICE, "", vec![(0, request)], deadline())
                .await
                .pop()
                .unwrap()
                .1;
            assert!(result.cache_hit);
            assert_eq!(result.checked_at, at);
            let a = result.activity.unwrap();
            assert_eq!(a.consulted, 1);
            assert_eq!(a.observed_at, counts.ok().map(|_| at));
            assert_eq!(a.reason, counts.err());
        }
    }

    #[tokio::test]
    async fn grade_boundaries_and_upstream_lifetime() {
        let m = fixture(Arc::new(|_, _| panic!("status attempted network")));
        m.search(ALICE, SOURCE, &url(1), "");
        let i = item(&m, 1);
        let key = m.prepare(ALICE, &i, "").unwrap().keys[0];
        for (n, grade) in [
            (1, "C"),
            (2, "C"),
            (3, "B"),
            (9, "B"),
            (10, "A"),
            (49, "A"),
            (50, "S"),
        ] {
            let mut report = reply([(key.hash, (n, 0))]);
            report.max_age = Some(Duration::from_secs(60));
            report.age = Duration::from_secs(15);
            let value = observation(&Ok(report), &key.hash);
            assert_eq!(value.end - value.at, 45000);
            m.observations.insert(key, value);
            let current = status(Some(&m), ALICE, &i, "");
            assert_eq!(current.status, LinkStatus::Valid);
            assert_eq!(current.activity.unwrap().grade, Some(grade));
        }
        let mut old = reply([(key.hash, (500, 1))]);
        old.age = Duration::from_secs(900);
        m.observations.insert(key, observation(&Ok(old), &key.hash));
        let expired = status(Some(&m), ALICE, &i, "");
        assert_eq!(expired.status, LinkStatus::Unknown);
        assert_eq!(expired.activity.unwrap().reason, Some("stale_response"));
    }

    #[tokio::test]
    async fn all_search_sources_can_use_a_second_tracker_when_the_first_misses() {
        let mut m = Magnets::new(
            Arc::new(Limits::new(8, &Budget::from_env(1, false))),
            1 << 20,
            Route::from_config(&ProxyConfig::default()).unwrap(),
            &TRACKERS[..2],
        )
        .unwrap();
        m.mock = Some(Arc::new(|host, hashes| {
            assert_eq!(hashes.len(), 1);
            if host == "tracker.nekomi.cn" {
                Ok(reply([(hashes[0], (19, 4))]))
            } else {
                Ok(reply([]))
            }
        }));
        let mut batch = Vec::new();
        for source in [
            "plugin:clxiong",
            "plugin:gying",
            "plugin:xb6v",
            "plugin:nyaa",
            "tg:demo",
        ] {
            let mut row = item_for(&m, 4, None);
            row.source = source.into();
            assert!(status(Some(&m), None, &row, "").activity_plan.is_none());
            assert_eq!(
                m.search(None, source, &row.url, "").reason,
                Some("not_checked")
            );
            row.activity_plan = status(Some(&m), None, &row, "").activity_plan;
            batch.push((batch.len(), row));
        }
        for (_, r) in check(Some(&m), None, "", batch, deadline()).await {
            let a = r.activity.unwrap();
            assert_eq!((a.consulted, a.reports, a.seeders), (2, 1, Some(19)));
            assert_eq!(r.validity.status, LinkStatus::Valid);
            assert!(r.expires_at - r.checked_at > 890_000);
        }
    }
    #[tokio::test]
    async fn fallback_checks_more_trackers_only_for_hashes_without_seeders() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let mut m = Magnets::configured(
            Arc::new(Limits::new(16, &Budget::from_env(1, false))),
            1 << 20,
            &ProxyConfig::default(),
        )
        .unwrap();
        assert_eq!(
            m.approved
                .iter()
                .filter(|t| t.transport == Transport::Https)
                .count(),
            9
        );
        assert_eq!(
            m.approved
                .iter()
                .filter(|t| t.transport == Transport::Udp)
                .count(),
            19
        );
        m.mock = Some(Arc::new(move |host, hashes| {
            seen.lock()
                .unwrap()
                .push((host.to_owned(), hashes.to_vec()));
            match host {
                "tracker.opentrackr.org" => Ok(reply([([1; 20], (811, 190)), ([2; 20], (0, 0))])),
                "tracker.torrent.eu.org" => Ok(reply([([1; 20], (686, 166))])),
                "tracker.aburaya.live" => Err(Failure::Limited(Duration::from_secs(60))),
                "tracker.nekomi.cn" => Ok(reply([([2; 20], (7, 3))])),
                _ => Ok(reply([])),
            }
        }));
        let requests = (1..=2).map(|n| {
            let url = format!("{}&tr=udp://tracker.opentrackr.org:1337/announce&tr=udp://tracker.torrent.eu.org:451/announce", url(n));
            let mut row = CheckItem { disk_type: "magnet".into(), url, source: SOURCE.into(), magnet_activity: Some(Mode::Public), ..Default::default() };
            m.search(None, SOURCE, &row.url, "");
            row.activity_plan = status(Some(&m), None, &row, "").activity_plan;
            let targets = &row.activity_plan.as_ref().unwrap().targets;
            assert_eq!(targets.len(), MAX_ENDPOINTS);
            assert_eq!((targets[0].id.as_str(), targets[1].id.as_str()), ("opentrackr", "torrent-eu"));
            (usize::from(n), row)
        }).collect::<Vec<_>>();
        let results = check(
            Some(&m),
            None,
            "",
            requests
                .iter()
                .map(|(idx, row)| {
                    (
                        *idx,
                        CheckItem {
                            url: row.url.clone(),
                            source: row.source.clone(),
                            disk_type: row.disk_type.clone(),
                            magnet_activity: row.magnet_activity,
                            activity_plan: status(Some(&m), None, row, "").activity_plan,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            deadline(),
        )
        .await;
        let a = results[0].1.activity.as_ref().unwrap();
        assert_eq!((a.reports, a.consulted, a.seeders), (2, 2, Some(811)));
        assert!(a.tracker_reports.iter().all(|r| r.embedded));
        let b = results[1].1.activity.as_ref().unwrap();
        assert_eq!((b.reports, b.consulted, b.seeders), (2, 6, Some(7)));
        assert_eq!(results[1].1.validity.status, LinkStatus::Valid);
        assert_eq!(b.tracker_reports[1].reason, Some("missing_key"));
        assert_eq!(b.tracker_reports[2].reason, Some("rate_limited"));
        assert!(!b.tracker_reports[2].embedded);
        let mut row = requests.into_iter().next().unwrap().1;
        assert!(
            status(Some(&m), None, &row, "")
                .activity
                .unwrap()
                .tracker_reports
                .is_empty()
        );
        row.magnet_details = true;
        assert_eq!(
            status(Some(&m), None, &row, "")
                .activity
                .unwrap()
                .tracker_reports
                .len(),
            2
        );
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), MAX_ENDPOINTS);
        assert!(calls[..2].iter().all(|(_, hashes)| hashes.len() == 2));
        assert!(calls[2..].iter().all(|(_, hashes)| hashes == &[[2; 20]]));
    }
    #[tokio::test]
    async fn successive_requests_traverse_the_whole_pool_without_repeating_endpoints() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let mut m = Magnets::configured(
            Arc::new(Limits::new(16, &Budget::from_env(1, false))),
            1 << 20,
            &ProxyConfig::default(),
        )
        .unwrap();
        m.mock = Some(Arc::new(move |host, hashes| {
            seen.lock().unwrap().push(host.to_owned());
            match host {
                "tracker.aburaya.live" => Err(Failure::Timeout),
                "tracker.nekomi.cn" => Ok(reply([])),
                "tracker.opentrackr.org" => Err(Failure::Limited(Duration::from_secs(60))),
                "open.stealth.si" => Ok(reply([(hashes[0], (0, 5))])),
                _ => Ok(reply([(hashes[0], (0, 0))])),
            }
        }));
        m.search(ALICE, SOURCE, &url(1), "");
        let q = m.prepare(ALICE, &item(&m, 1), "").unwrap();
        let mut offset = 0;
        for group in TRACKERS.chunks(MAX_ENDPOINTS) {
            let i = item(&m, 1);
            let plan = i.activity_plan.as_ref().unwrap();
            assert!(
                plan.targets
                    .iter()
                    .map(|t| t.id.as_str())
                    .eq(group.iter().map(|t| t.id))
            );
            let r = check(Some(&m), ALICE, "", vec![(0, i)], deadline())
                .await
                .pop()
                .unwrap()
                .1;
            offset += group.len();
            assert_eq!(calls.lock().unwrap().len(), offset);
            assert_eq!(r.validity.status, LinkStatus::Unknown);
            assert_eq!(
                r.activity.as_ref().unwrap().retry_at.is_some(),
                offset < TRACKERS.len()
            );
            let before = calls.lock().unwrap().len();
            check(Some(&m), ALICE, "", vec![(0, item(&m, 1))], deadline()).await;
            assert_eq!(calls.lock().unwrap().len(), before);
            for key in &q.keys[..offset] {
                let mut old = m.observations.get(key).unwrap();
                old.at = now_ms() - RETRY_MS - 1;
                m.observations.insert(*key, old);
            }
        }
        let calls = calls.lock().unwrap();
        assert_eq!(calls.iter().collect::<HashSet<_>>().len(), TRACKERS.len());
    }

    #[tokio::test]
    async fn a_cooling_endpoint_does_not_keep_untried_endpoints_out_of_the_next_plan() {
        let m = fixture(Arc::new(|_, hashes| Ok(reply([(hashes[0], (0, 0))]))));
        m.search(ALICE, SOURCE, &url(1), "");
        let i = item(&m, 1);
        let q = m.prepare(ALICE, &i, "").unwrap();
        m.endpoints[&q.keys[0].target].lock().await.next = Instant::now() + Duration::from_secs(45);
        let a = check(Some(&m), ALICE, "", vec![(0, i)], deadline())
            .await
            .pop()
            .unwrap()
            .1
            .activity
            .unwrap();
        assert_eq!(a.consulted, 1);
        assert_eq!(a.tracker_reports[0].id, "nekomi");
        assert!(a.retry_at.unwrap() > now_ms() + RETRY_MS);
    }
    #[tokio::test]
    async fn a_full_actor_budget_schedules_continuation_instead_of_a_hot_retry() {
        let m = fixture(Arc::new(|_, _| {
            panic!("rate-limited work must not go upstream")
        }));
        m.search(ALICE, SOURCE, &url(1), "");
        let i = item(&m, 1);
        let q = m.prepare(ALICE, &i, "").unwrap();
        let now = now_ms();
        m.observations.insert(
            q.keys[0],
            Observation {
                counts: Ok((0, 0)),
                at: now - RETRY_MS - 1,
                end: now + 100_000,
            },
        );
        m.actors.insert(
            q.keys[0].actor,
            Arc::new(Actor {
                active: Mutex::new(()),
                queue: Semaphore::new(16),
                sent: Mutex::new(VecDeque::from([(Instant::now(), 240)])),
            }),
        );
        let r = check(Some(&m), ALICE, "", vec![(0, item(&m, 1))], deadline())
            .await
            .pop()
            .unwrap()
            .1;
        let a = r.activity.unwrap();
        assert_eq!(a.consulted, 1);
        assert_eq!(a.status, "none_reported");
        assert!(a.retry_at.unwrap() >= now + RETRY_MS);
    }
}
