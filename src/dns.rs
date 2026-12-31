use std::io::{Error, ErrorKind, Result};
use std::net::{IpAddr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::config::LookupIpStrategy;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::net::TcpStream;

const ATTEMPT: Duration = Duration::from_secs(2);
const ATTEMPTS: usize = 3;

static RESOLVER: LazyLock<Option<TokioResolver>> = LazyLock::new(|| {
    let mut builder = TokioResolver::builder_tokio().ok()?;
    let options = builder.options_mut();
    options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
    options.timeout = ATTEMPT;
    options.attempts = ATTEMPTS;
    Some(builder.build())
});

pub async fn lookup(host: &str) -> Result<Vec<IpAddr>> {
    if let Ok(address) = host.trim_matches(['[', ']']).parse() {
        return Ok(vec![address]);
    }
    let mut found: Vec<IpAddr> = match RESOLVER.as_ref() {
        Some(resolver) => resolver.lookup_ip(host).await.map(|found| found.iter().collect()).unwrap_or_default(),
        None => Vec::new(),
    };
    if found.is_empty() {
        found = tokio::net::lookup_host((host, 0)).await?.map(|address| address.ip()).collect();
    }
    found.sort_by_key(IpAddr::is_ipv6);
    Ok(found)
}

pub async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let mut last = Error::new(ErrorKind::NotFound, format!("no address for {host}"));
    for address in lookup(host).await? {
        match TcpStream::connect((address, port)).await {
            Ok(stream) => return Ok(stream),
            Err(reason) => last = reason,
        }
    }
    Err(last)
}

pub struct Names;

impl Resolve for Names {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = lookup(name.as_str()).await?;
            Ok(Box::new(found.into_iter().map(|address| SocketAddr::new(address, 0))) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn addresses_and_local_names_need_no_server() -> Result<()> {
        assert_eq!(lookup("127.0.0.1").await?, [IpAddr::from([127, 0, 0, 1])]);
        assert_eq!(lookup("[::1]").await?, ["::1".parse::<IpAddr>().map_err(Error::other)?]);
        assert_eq!(lookup("localhost").await?.first(), Some(&IpAddr::from([127, 0, 0, 1])));
        assert!(lookup("no-such-name.invalid").await.is_err());
        Ok(())
    }
}
