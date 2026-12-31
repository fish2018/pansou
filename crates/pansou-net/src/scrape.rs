//! Bounded HTTPS and UDP scrape. The caller selects a deployment-approved
//! endpoint, never a user URL.
use super::{Client, Limits, ProxyConfig, header, proxy::public_addresses, retry_delay};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};
use url::Url;

pub type Hash = [u8; 20];
pub type Counts = (u32, u32);
pub struct Reply {
    pub files: BTreeMap<Hash, Counts>,
    pub age: Duration,
    pub max_age: Option<Duration>,
    pub interval: Duration,
}

#[derive(Debug)]
pub enum Failure {
    Limited(Duration),
    Timeout,
    Busy,
    TooLong,
    Unavailable,
    Invalid,
    Stale,
}

fn request_url(host: &str, hashes: &[Hash]) -> Option<Url> {
    if !(1..=20).contains(&hashes.len())
        || host.len() > 253
        || !host.contains('.')
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
    {
        return None;
    }
    let mut url = Url::parse(&format!("https://{host}/scrape")).ok()?;
    if url.domain() != Some(host) {
        return None;
    }
    let mut query = String::new();
    for hash in hashes.iter().collect::<BTreeSet<_>>() {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str("info_hash=");
        for &byte in hash {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                query.push(byte as char)
            } else {
                write!(query, "%{byte:02X}").ok()?;
            }
        }
    }
    url.set_query(Some(&query));
    (url.as_str().len() <= 2048).then_some(url)
}

fn freshness(
    headers: &header::HeaderMap,
    elapsed: Duration,
) -> Result<(Duration, Option<Duration>), Failure> {
    let unique = |name: header::HeaderName| {
        let mut values = headers.get_all(name).iter();
        let first = values
            .next()
            .map(|v| v.to_str().map_err(|_| Failure::Stale))
            .transpose()?;
        if values.next().is_some() {
            return Err(Failure::Stale);
        }
        Ok(first)
    };
    let age = unique(header::AGE)?
        .unwrap_or("0")
        .parse::<u64>()
        .map_err(|_| Failure::Stale)?;
    let mut age = Duration::from_secs(age).saturating_add(elapsed);
    if let Some(date) = unique(header::DATE)? {
        let date = httpdate::parse_http_date(date).map_err(|_| Failure::Stale)?;
        let now = SystemTime::now();
        if date.duration_since(now).is_ok_and(|d| d.as_secs() > 60) {
            return Err(Failure::Stale);
        }
        age = age.max(now.duration_since(date).unwrap_or_default());
    }
    let mut max_age = None;
    for value in headers.get_all(header::CACHE_CONTROL) {
        for directive in value.to_str().map_err(|_| Failure::Stale)?.split(',') {
            let directive = directive.trim().to_ascii_lowercase();
            if matches!(directive.as_str(), "no-store" | "no-cache") {
                return Err(Failure::Stale);
            }
            if let Some(seconds) = directive.strip_prefix("max-age=") {
                let limit = Duration::from_secs(
                    seconds
                        .trim_matches('"')
                        .parse()
                        .map_err(|_| Failure::Stale)?,
                );
                max_age = Some(limit.min(max_age.unwrap_or(limit)));
            }
        }
    }
    Ok((age, max_age))
}

/// The advertised route must match every connection. Only socks5 (local DNS)
/// preserves the verified address. Never use system fallbacks or per-host bypasses.
pub struct Route {
    http_proxy: Option<reqwest::Proxy>,
    socks5: Option<Url>,
}

impl Route {
    pub fn from_config(config: &ProxyConfig) -> Option<Self> {
        let Some(address) = config.address("") else {
            return Some(Self {
                http_proxy: None,
                socks5: None,
            });
        };
        let url = Url::parse(address).ok()?;
        if url.scheme() != "socks5" || url.host().is_none() || url.port() == Some(0) {
            return None;
        }
        Some(Self {
            http_proxy: Some(reqwest::Proxy::all(url.clone()).ok()?),
            socks5: Some(url),
        })
    }

    pub fn name(&self) -> &'static str {
        if self.http_proxy.is_some() {
            "socks5-v4"
        } else {
            "direct-v4"
        }
    }

    fn client(&self, domain: &str, address: std::net::SocketAddr) -> Result<Client, Failure> {
        let mut builder = Client::builder().no_proxy();
        if let Some(proxy) = &self.http_proxy {
            builder = builder.proxy(proxy.clone());
        }
        builder
            .https_only(true)
            .resolve(domain, address)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .map_err(|_| Failure::Unavailable)
    }
}

impl Limits {
    pub fn supports_scrape(&self) -> bool {
        self.check_slots.is_some()
    }

    /// The service wraps DNS, permit acquisition, transfer and parsing in one deadline.
    pub async fn scrape(
        &self,
        route: &Route,
        domain: &str,
        hashes: &[Hash],
    ) -> Result<Reply, Failure> {
        let url = request_url(domain, hashes).ok_or(Failure::Invalid)?;
        let _slot = self
            .check_slots
            .as_ref()
            .ok_or(Failure::Unavailable)?
            .try_acquire()
            .map_err(|_| Failure::Unavailable)?;
        let host = self.host(&url).await.map_err(|_| Failure::Unavailable)?;
        let attempt = self
            .attempt(&host, 32 << 10)
            .await
            .map_err(|_| Failure::Unavailable)?;
        let addresses = tokio::net::lookup_host((domain, 443))
            .await
            .map_err(|_| Failure::Unavailable)?
            .collect::<Vec<_>>();
        if !public_addresses(&addresses) {
            return Err(Failure::Unavailable);
        }
        let address = addresses
            .into_iter()
            .find(|a| a.is_ipv4())
            .ok_or(Failure::Unavailable)?;
        let client = route.client(domain, address)?;
        let start = std::time::Instant::now();
        #[expect(
            clippy::disallowed_methods,
            reason = "single pinned HTTPS request under host, global and check permits with bounded response reader"
        )]
        let response = client
            .get(url)
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::CACHE_CONTROL, "no-cache, no-store")
            .send()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let headers = response.headers();
        match response.status().as_u16() {
            429 | 503 => {
                host.observe_limit(headers);
                let wait = headers
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| retry_delay(s, SystemTime::now()))
                    .unwrap_or(Duration::from_secs(300));
                return Err(Failure::Limited(wait));
            }
            414 => return Err(Failure::TooLong),
            200 if headers
                .get_all(header::CONTENT_ENCODING)
                .iter()
                .all(|v| v == "identity") => {}
            _ => return Err(Failure::Invalid),
        }
        let (age, max_age) = freshness(headers, start.elapsed())?;
        let reading = std::time::Instant::now();
        let body = attempt.read(response).await.map_err(|_| Failure::Invalid)?;
        let (files, interval) = parse(&body.bytes, hashes).ok_or(Failure::Invalid)?;
        Ok(Reply {
            files,
            age: age.saturating_add(reading.elapsed()),
            max_age,
            interval,
        })
    }

    /// Query a BEP 15 tracker using connect + scrape. When the deployment has
    /// a SOCKS5 proxy, UDP ASSOCIATE keeps the request on the same route as
    /// HTTPS. No announce or peer connection is performed.
    pub async fn scrape_udp(
        &self,
        route: &Route,
        host: &str,
        port: u16,
        hashes: &[Hash],
    ) -> Result<Reply, Failure> {
        if !(1..=20).contains(&hashes.len())
            || host.len() > 253
            || !host.contains('.')
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
            || port == 0
        {
            return Err(Failure::Invalid);
        }
        let _slot = self
            .check_slots
            .as_ref()
            .ok_or(Failure::Unavailable)?
            .try_acquire()
            .map_err(|_| Failure::Busy)?;
        let _attempt = self.global.try_acquire().map_err(|_| Failure::Busy)?;
        self.started.fetch_add(1, Ordering::Relaxed);

        let addresses = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| Failure::Unavailable)?
            .collect::<Vec<_>>();
        if !public_addresses(&addresses) {
            return Err(Failure::Unavailable);
        }
        let target = addresses
            .into_iter()
            .find_map(|address| match address {
                SocketAddr::V4(v4) => Some(v4),
                SocketAddr::V6(_) => None,
            })
            .ok_or(Failure::Unavailable)?;
        let files = if let Some(proxy) = &route.socks5 {
            udp_via_socks5(proxy, target, hashes).await?
        } else {
            let socket = UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|_| Failure::Unavailable)?;
            udp_exchange(&socket, target.into(), None, hashes).await?
        };
        Ok(Reply {
            files,
            age: Duration::ZERO,
            max_age: None,
            interval: Duration::ZERO,
        })
    }
}

static UDP_TRANSACTION: AtomicU32 = AtomicU32::new(1);

fn next_transaction() -> u32 {
    UDP_TRANSACTION.fetch_add(1, Ordering::Relaxed)
        ^ (SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos())
}

fn udp_connect_packet(transaction: u32) -> [u8; 16] {
    let mut packet = [0; 16];
    packet[..8].copy_from_slice(&0x41727101980u64.to_be_bytes());
    packet[8..12].copy_from_slice(&0u32.to_be_bytes());
    packet[12..].copy_from_slice(&transaction.to_be_bytes());
    packet
}

fn udp_scrape_packet(connection: u64, transaction: u32, hashes: &[Hash]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(16 + hashes.len() * 20);
    packet.extend_from_slice(&connection.to_be_bytes());
    packet.extend_from_slice(&2u32.to_be_bytes());
    packet.extend_from_slice(&transaction.to_be_bytes());
    for hash in hashes {
        packet.extend_from_slice(hash);
    }
    packet
}

fn parse_udp_connect(packet: &[u8], transaction: u32) -> Option<u64> {
    if packet.len() != 16
        || packet[..4] != 0u32.to_be_bytes()
        || packet[4..8] != transaction.to_be_bytes()
    {
        return None;
    }
    Some(u64::from_be_bytes(packet[8..16].try_into().ok()?))
}

fn parse_udp_scrape(
    packet: &[u8],
    transaction: u32,
    hashes: &[Hash],
) -> Option<BTreeMap<Hash, Counts>> {
    let expected = 8usize.checked_add(hashes.len().checked_mul(12)?)?;
    if packet.len() != expected
        || packet[..4] != 2u32.to_be_bytes()
        || packet[4..8] != transaction.to_be_bytes()
    {
        return None;
    }
    let mut files = BTreeMap::new();
    for (index, hash) in hashes.iter().enumerate() {
        let start = 8 + index * 12;
        let end = start.checked_add(12)?;
        let seeders = u32::from_be_bytes(packet[start..start + 4].try_into().ok()?);
        let leechers = u32::from_be_bytes(packet[start + 8..end].try_into().ok()?);
        if seeders > i32::MAX as u32 || leechers > i32::MAX as u32 {
            return None;
        }
        files.insert(*hash, (seeders, leechers));
    }
    Some(files)
}

async fn udp_exchange(
    socket: &UdpSocket,
    relay: SocketAddr,
    socks_target: Option<std::net::SocketAddrV4>,
    hashes: &[Hash],
) -> Result<BTreeMap<Hash, Counts>, Failure> {
    socket
        .connect(relay)
        .await
        .map_err(|_| Failure::Unavailable)?;
    let mut buffer = [0u8; 4096];
    let transaction = next_transaction();
    let length = udp_request(
        socket,
        socks_target,
        &udp_connect_packet(transaction),
        &mut buffer,
    )
    .await?;
    let connection = parse_udp_connect(udp_payload(socks_target, &buffer[..length])?, transaction)
        .ok_or(Failure::Invalid)?;
    let transaction = next_transaction();
    let length = udp_request(
        socket,
        socks_target,
        &udp_scrape_packet(connection, transaction, hashes),
        &mut buffer,
    )
    .await?;
    parse_udp_scrape(
        udp_payload(socks_target, &buffer[..length])?,
        transaction,
        hashes,
    )
    .ok_or(Failure::Invalid)
}

fn socks5_udp_header(target: std::net::SocketAddrV4) -> [u8; 10] {
    let [a, b, c, d] = target.ip().octets();
    let [hi, lo] = target.port().to_be_bytes();
    [0, 0, 0, 1, a, b, c, d, hi, lo]
}

async fn udp_request(
    socket: &UdpSocket,
    target: Option<std::net::SocketAddrV4>,
    packet: &[u8],
    buffer: &mut [u8],
) -> Result<usize, Failure> {
    if let Some(target) = target {
        let mut wrapper = Vec::with_capacity(10 + packet.len());
        wrapper.extend_from_slice(&socks5_udp_header(target));
        wrapper.extend_from_slice(packet);
        socket
            .send(&wrapper)
            .await
            .map_err(|_| Failure::Unavailable)?;
    } else {
        socket
            .send(packet)
            .await
            .map_err(|_| Failure::Unavailable)?;
    }
    socket.recv(buffer).await.map_err(|_| Failure::Unavailable)
}

fn udp_payload(target: Option<std::net::SocketAddrV4>, packet: &[u8]) -> Result<&[u8], Failure> {
    if let Some(target) = target {
        packet
            .strip_prefix(&socks5_udp_header(target))
            .ok_or(Failure::Invalid)
    } else {
        Ok(packet)
    }
}

async fn udp_via_socks5(
    proxy: &Url,
    target: std::net::SocketAddrV4,
    hashes: &[Hash],
) -> Result<BTreeMap<Hash, Counts>, Failure> {
    let proxy_host = proxy.host_str().ok_or(Failure::Unavailable)?;
    let proxy_port = proxy.port_or_known_default().ok_or(Failure::Unavailable)?;
    let proxy_address = tokio::net::lookup_host((proxy_host, proxy_port))
        .await
        .map_err(|_| Failure::Unavailable)?
        .find(|address| address.is_ipv4())
        .ok_or(Failure::Unavailable)?;
    let mut control = TcpStream::connect(proxy_address)
        .await
        .map_err(|_| Failure::Unavailable)?;
    control
        .write_all(&[5, 1, 0])
        .await
        .map_err(|_| Failure::Unavailable)?;
    let mut method = [0; 2];
    control
        .read_exact(&mut method)
        .await
        .map_err(|_| Failure::Unavailable)?;
    if method != [5, 0] {
        return Err(Failure::Unavailable);
    }
    control
        .write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|_| Failure::Unavailable)?;
    let mut response = [0; 4];
    control
        .read_exact(&mut response)
        .await
        .map_err(|_| Failure::Unavailable)?;
    if response[0] != 5 || response[1] != 0 || response[2] != 0 {
        return Err(Failure::Unavailable);
    }
    let (bound_ip, bound_port) =
        read_socks5_address(&mut control, response[3], proxy_address.ip()).await?;
    let relay = SocketAddr::new(
        if bound_ip.is_unspecified() {
            proxy_address.ip()
        } else {
            bound_ip
        },
        bound_port,
    );
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|_| Failure::Unavailable)?;
    // Keep the control stream alive for the complete UDP association.
    let result = udp_exchange(&socket, relay, Some(target), hashes).await;
    drop(control);
    result
}

async fn read_socks5_address(
    stream: &mut TcpStream,
    atyp: u8,
    fallback: IpAddr,
) -> Result<(IpAddr, u16), Failure> {
    let address = match atyp {
        1 => {
            let mut bytes = [0; 4];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|_| Failure::Unavailable)?;
            IpAddr::from(bytes)
        }
        3 => {
            let mut length = [0; 1];
            stream
                .read_exact(&mut length)
                .await
                .map_err(|_| Failure::Unavailable)?;
            let mut bytes = vec![0; length[0] as usize];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|_| Failure::Unavailable)?;
            fallback
        }
        4 => {
            let mut bytes = [0; 16];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|_| Failure::Unavailable)?;
            IpAddr::from(bytes)
        }
        _ => return Err(Failure::Invalid),
    };
    let mut port = [0; 2];
    stream
        .read_exact(&mut port)
        .await
        .map_err(|_| Failure::Unavailable)?;
    Ok((address, u16::from_be_bytes(port)))
}

// Parse borrowed binary keys. Enforce a small total node budget in addition to the wire limit.
#[derive(Debug)]
enum Value<'a> {
    Number(i64),
    Dict(BTreeMap<&'a [u8], Value<'a>>),
    Other,
}
impl<'a> Value<'a> {
    fn dict(&self) -> Option<&BTreeMap<&'a [u8], Self>> {
        if let Self::Dict(d) = self {
            Some(d)
        } else {
            None
        }
    }
    fn count(&self) -> Option<u32> {
        if let Self::Number(n @ 0..=2147483647) = self {
            Some(*n as u32)
        } else {
            None
        }
    }
}
struct Decoder<'a> {
    input: &'a [u8],
    left: usize,
}
impl<'a> Decoder<'a> {
    fn number(&mut self, end: u8) -> Option<i64> {
        let pos = self.input.iter().take(21).position(|&b| b == end)?;
        let raw = std::str::from_utf8(&self.input[..pos]).ok()?;
        if raw.starts_with('+') || raw.starts_with("-0") || raw.len() > 1 && raw.starts_with('0') {
            return None;
        }
        self.input = &self.input[pos + 1..];
        raw.parse().ok()
    }
    fn string(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.number(b':')?).ok()?;
        let (value, rest) = self.input.split_at_checked(n)?;
        self.input = rest;
        Some(value)
    }
    fn value(&mut self, depth: usize) -> Option<Value<'a>> {
        if depth > 8 || self.left == 0 {
            return None;
        }
        self.left -= 1;
        match *self.input.first()? {
            b'i' => {
                self.input = &self.input[1..];
                Some(Value::Number(self.number(b'e')?))
            }
            tag @ (b'd' | b'l') => {
                self.input = &self.input[1..];
                let mut dict = BTreeMap::new();
                while *self.input.first()? != b'e' {
                    if tag == b'd' {
                        let key = self.string()?;
                        if dict.insert(key, self.value(depth + 1)?).is_some() {
                            return None;
                        }
                    } else {
                        self.value(depth + 1)?;
                    }
                }
                self.input = &self.input[1..];
                Some(if tag == b'd' {
                    Value::Dict(dict)
                } else {
                    Value::Other
                })
            }
            b'0'..=b'9' => {
                self.string()?;
                Some(Value::Other)
            }
            _ => None,
        }
    }
}
fn parse(body: &[u8], hashes: &[Hash]) -> Option<(BTreeMap<Hash, Counts>, Duration)> {
    let mut decoder = Decoder {
        input: body,
        left: 384,
    };
    let value = decoder.value(1)?;
    let root = value.dict()?;
    if !decoder.input.is_empty()
        || root.contains_key(b"failure reason".as_slice())
        || root.contains_key(b"failure_reason".as_slice())
    {
        return None;
    }
    let files = root.get(b"files".as_slice())?.dict()?;
    let interval = root
        .get(b"flags".as_slice())
        .and_then(Value::dict)
        .and_then(|v| v.get(b"min_request_interval".as_slice()))
        .and_then(Value::count)
        .unwrap_or(0);
    let counts = hashes
        .iter()
        .filter_map(|hash| {
            let stat = files.get(hash.as_slice())?.dict()?;
            Some((
                *hash,
                (
                    stat.get(b"complete".as_slice())?.count()?,
                    stat.get(b"incomplete".as_slice())?.count()?,
                ),
            ))
        })
        .collect();
    Some((counts, Duration::from_secs(interval.into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scrape_uses_only_routes_with_local_dns() {
        assert_eq!(
            Route::from_config(&ProxyConfig::default()).unwrap().name(),
            "direct-v4"
        );
        for invalid in [
            "socks5h://localhost:1080",
            "http://localhost:8080",
            "https://localhost:8443",
            "socks5://localhost:0",
            "invalid",
        ] {
            assert!(Route::from_config(&ProxyConfig::new(invalid.into(), String::new())).is_none());
        }
    }

    #[tokio::test]
    async fn socks5_receives_the_pinned_ipv4_even_with_bypass_rules() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = ProxyConfig::new(
            format!("socks5://{}", listener.local_addr().unwrap()),
            "*".into(),
        );
        let route = Route::from_config(&proxy).unwrap();
        assert_eq!(route.name(), "socks5-v4");
        let client = route
            .client("tracker.invalid", "192.0.2.1:443".parse().unwrap())
            .unwrap();
        let proxy = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut hello = [0; 3];
            stream.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 1, 0]);
            stream.write_all(&[5, 0]).await.unwrap();
            let mut connect = [0; 10];
            stream.read_exact(&mut connect).await.unwrap();
            assert_eq!(connect, [5, 1, 0, 1, 192, 0, 2, 1, 1, 187]);
            // End the fake tunnel here, before TLS or any scrape traffic.
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "loopback SOCKS handshake fixture only"
        )]
        let request = client.get("https://tracker.invalid/").send();
        tokio::time::timeout(Duration::from_secs(3), async {
            let (result, ()) = tokio::join!(request, proxy);
            assert!(result.is_err());
        })
        .await
        .unwrap();
    }

    #[test]
    fn only_binary_bounded_scrapes() {
        let host = "example.org";
        assert!(request_url(host, &[]).is_none());
        assert!(request_url(host, &[[0; 20]; 21]).is_none());
        assert!(request_url("example.org/path", &[[0; 20]]).is_none());
        let mut key = [255; 20];
        key[..5].copy_from_slice(b"\0 +%&");
        let url = request_url(host, &[key, key, [1; 20]]).unwrap();
        assert_eq!(url.query().unwrap().matches("info_hash=").count(), 2);
        assert!(url.as_str().contains("%00%20%2B%25%26%FF"));
    }
    #[test]
    fn header_age_and_stricter_lifetime_are_respected() {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AGE, header::HeaderValue::from_static("12"));
        headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("public, max-age=40, MAX-AGE=30"),
        );
        assert_eq!(
            freshness(&headers, Duration::from_secs(2)).unwrap(),
            (Duration::from_secs(14), Some(Duration::from_secs(30)))
        );
        let old = httpdate::fmt_http_date(SystemTime::now() - Duration::from_secs(60));
        headers.insert(header::DATE, old.parse().unwrap());
        assert!(freshness(&headers, Duration::ZERO).unwrap().0.as_secs() >= 60);
        headers.append(header::AGE, header::HeaderValue::from_static("0"));
        assert!(matches!(
            freshness(&headers, Duration::ZERO),
            Err(Failure::Stale)
        ));
        headers.remove(header::AGE);
        for directive in ["no-store", "no-cache", "max-age=bad"] {
            headers.insert(header::CACHE_CONTROL, directive.parse().unwrap());
            assert!(matches!(
                freshness(&headers, Duration::ZERO),
                Err(Failure::Stale)
            ));
        }
    }

    #[test]
    fn reject_duplicate_binary_keys_even_when_counts_match() {
        let key = [0xff; 20];
        let mut data = b"d5:filesd".to_vec();
        for _ in 0..2 {
            data.extend(b"20:");
            data.extend(key);
            data.extend(b"d8:completei7e10:incompletei1ee");
        }
        data.extend(b"ee");
        assert!(parse(&data, &[key]).is_none());
    }

    #[test]
    fn zero_is_distinct_from_missing_and_invalid() {
        let key = [0xff; 20];
        let other = [0; 20];
        let mut data = b"d5:filesd20:".to_vec();
        data.extend(key);
        data.extend(b"d8:completei0e10:incompletei0ee20:");
        data.extend(other);
        data.extend(b"d8:completei-1e10:incompletei2eee5:flagsd20:min_request_intervali90eee");
        let (files, wait) = parse(&data, &[other, [1; 20], key]).unwrap();
        assert_eq!(wait.as_secs(), 90);
        assert_eq!(files, BTreeMap::from([(key, (0, 0))]));
        data.push(b'e');
        assert!(parse(&data, &[key]).is_none());
        for invalid in [
            "d5:filesde5:filesdee",
            "d5:filesde14:failure reason0:e",
            "d5:filesde14:failure_reason0:e",
            "d5:filesd20:",
            "d5:filesde1:allllllllleeeeeeeeee",
        ] {
            assert!(parse(invalid.as_bytes(), &[key]).is_none())
        }
    }

    #[test]
    fn udp_responses_match_exact_transaction_and_hash_count() {
        let hashes = [[1; 20], [2; 20]];
        let transaction = 0x0102_0304;
        let mut packet = Vec::from([0, 0, 0, 2, 1, 2, 3, 4]);
        packet.extend_from_slice(&7u32.to_be_bytes());
        packet.extend_from_slice(&0u32.to_be_bytes());
        packet.extend_from_slice(&99u32.to_be_bytes());
        packet.extend_from_slice(&3u32.to_be_bytes());
        packet.extend_from_slice(&5u32.to_be_bytes());
        packet.extend_from_slice(&11u32.to_be_bytes());
        assert_eq!(
            parse_udp_scrape(&packet, transaction, &hashes),
            Some(BTreeMap::from([(hashes[0], (7, 99)), (hashes[1], (3, 11))]))
        );
        assert!(parse_udp_scrape(&packet[..packet.len() - 1], transaction, &hashes).is_none());
        packet.push(0);
        assert!(parse_udp_scrape(&packet, transaction, &hashes).is_none());
        assert!(parse_udp_scrape(&packet[..packet.len() - 1], transaction + 1, &hashes).is_none());
    }

    #[tokio::test]
    async fn socks5_udp_association_uses_pinned_endpoint_and_scrape_only() {
        let control = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let proxy = Url::parse(&format!("socks5://{}", control.local_addr().unwrap())).unwrap();
        let target = "192.0.2.1:1337".parse().unwrap();
        let hash = [17; 20];
        let fixture = async {
            let (mut tcp, _) = control.accept().await.unwrap();
            let mut hello = [0; 3];
            tcp.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 1, 0]);
            tcp.write_all(&[5, 0]).await.unwrap();
            let mut command = [0; 10];
            tcp.read_exact(&mut command).await.unwrap();
            assert_eq!(command, [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
            let [hi, lo] = relay.local_addr().unwrap().port().to_be_bytes();
            tcp.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, hi, lo])
                .await
                .unwrap();
            let header = socks5_udp_header(target);
            let mut buffer = [0; 128];
            let (n, peer) = relay.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..10], &header);
            assert_eq!(&buffer[10..22], &udp_connect_packet(0)[..12]);
            assert_eq!(n, 26);
            let mut response = header.to_vec();
            response.extend_from_slice(&0u32.to_be_bytes());
            response.extend_from_slice(&buffer[22..26]);
            response.extend_from_slice(&7u64.to_be_bytes());
            relay.send_to(&response, peer).await.unwrap();
            let (n, sender) = relay.recv_from(&mut buffer).await.unwrap();
            assert_eq!(sender, peer);
            assert_eq!(&buffer[..10], &header);
            assert_eq!(&buffer[10..22], &udp_scrape_packet(7, 0, &[hash])[..12]);
            assert_eq!(&buffer[26..n], &hash);
            response.truncate(10);
            response.extend_from_slice(&2u32.to_be_bytes());
            response.extend_from_slice(&buffer[22..26]);
            for count in [811u32, 90, 190] {
                response.extend_from_slice(&count.to_be_bytes());
            }
            relay.send_to(&response, peer).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            let hashes = [hash];
            let (result, ()) = tokio::join!(udp_via_socks5(&proxy, target, &hashes), fixture);
            assert_eq!(result.unwrap(), BTreeMap::from([(hash, (811, 190))]));
        })
        .await
        .unwrap();
    }

    #[test]
    fn udp_connect_response_is_fixed_length() {
        let transaction = 0x1122_3344;
        let mut packet = Vec::from([0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44]);
        packet.extend_from_slice(&7u64.to_be_bytes());
        assert_eq!(parse_udp_connect(&packet, transaction), Some(7));
        packet.push(0);
        assert!(parse_udp_connect(&packet, transaction).is_none());
    }
}
