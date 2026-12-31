use super::{Error, ProxyConfig};
use reqwest::ClientBuilder;
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use url::{Host, Url};

fn public_ip(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !matches!(a, 0 | 224..=255)
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                )
        }
        IpAddr::V6(ip) => {
            // Global unicast, excluding special-purpose, transition and documentation prefixes.
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

pub(super) fn public_addresses(addresses: &[SocketAddr]) -> bool {
    !addresses.is_empty() && addresses.iter().all(|address| public_ip(address.ip()))
}

impl ProxyConfig {
    /// Validate a caller-supplied proxy without doing I/O on status lookups.
    pub fn parse_override(raw: &str) -> Result<Url, Error> {
        let mut url = Url::parse(raw).map_err(|_| Error::Address)?;
        if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") || url.port() == Some(0)
        {
            return Err(Error::Address);
        }
        // URL treats SOCKS hosts as opaque. Use the same canonical host for all
        // four schemes when validating, looking up and configuring the proxy.
        let raw_host = url.host_str().ok_or(Error::Address)?;
        let host = Host::parse(raw_host).map_err(|_| Error::Address)?;
        let allowed = match &host {
            Host::Ipv4(ip) => public_ip((*ip).into()),
            Host::Ipv6(ip) => public_ip((*ip).into()),
            Host::Domain(domain) => {
                let name = domain.trim_end_matches('.');
                !name.is_empty() && name != "localhost" && !name.ends_with(".localhost")
            }
        };
        if !allowed {
            return Err(Error::Address);
        }
        let canonical = host.to_string();
        if raw_host != canonical {
            url.set_host(Some(&canonical)).map_err(|_| Error::Address)?;
        }
        Ok(url)
    }

    pub async fn apply_for_check(
        &self,
        mut builder: ClientBuilder,
        raw: &str,
    ) -> Result<ClientBuilder, Error> {
        if raw.is_empty() {
            // Deployment settings may legitimately refer to a local proxy.
            return Ok(self.apply(builder, "")?);
        }
        let url = Self::parse_override(raw)?;
        if let Some(Host::Domain(host)) = url.host()
            && host.parse::<IpAddr>().is_err()
        {
            let addresses =
                tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host, 0)))
                    .await
                    .map_err(|_| Error::Timeout)?
                    .map_err(|_| Error::Address)?
                    .collect::<Vec<_>>();
            if !public_addresses(&addresses) {
                return Err(Error::Address);
            }
            // Preserve the hostname for TLS while pinning all connections to
            // this exact set of approved addresses for the client's lifetime.
            builder = builder.resolve_to_addrs(host, &addresses);
        }
        Ok(self.apply(builder, url.as_str())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_proxies_require_public_addresses() {
        for raw in [
            "http://localhost:8080",
            "https://localhost.:443",
            "socks5://127.0.0.1:1080",
            "socks5h://[::1]",
            "http://[::ffff:192.168.1.10]",
            "https://[fc00::1]",
            "http://169.254.169.254",
            "http://0.0.0.0",
            "http://[::]",
            "http://[fe80::1]",
            "http://10.0.0.42",
            "https://172.16.1.1",
            "http://100.64.1.1",
            "http://224.0.0.1",
            "http://255.255.255.255",
            "http://[ff02::1]",
            "http://example.com:0",
            "file:///tmp",
        ] {
            assert!(ProxyConfig::parse_override(raw).is_err(), "{raw}");
        }
        for raw in [
            "http://8.8.8.8",
            "https://[2606:4700:4700::1111]",
            "socks5://user:pass@example.org:1080",
            "socks5h://1.1.1.1:1080",
        ] {
            assert!(ProxyConfig::parse_override(raw).is_ok(), "{raw}");
        }
    }

    #[test]
    fn proxy_dns_requires_every_answer_to_be_public() {
        let public = SocketAddr::from(([1, 1, 1, 1], 0));
        let local = SocketAddr::from(([127, 0, 0, 1], 0));
        assert!(!public_addresses(&[]));
        assert!(!public_addresses(&[public, local]));
        assert!(public_addresses(&[public]));
    }
}
