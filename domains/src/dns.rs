//! Looks up the TXT record of a claim.

use std::net::{IpAddr, SocketAddr};

use hickory_resolver::config::{NameServerConfig, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::RData;
use hickory_resolver::{ResolverBuilder, TokioResolver};

use crate::config::config;

/// What the DNS says about a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// A TXT record has the value.
    Found,
    /// The name has no TXT record with the value.
    Missing,
    /// The DNS didn't answer. The claim keeps its status until a later check.
    Failed,
}

/// Whether the TXT record `name` has `value`. Answers are not cached, so a check always sees
/// the current record.
pub(crate) async fn lookup(name: &str, value: &str) -> Lookup {
    let answer = async { resolver()?.txt_lookup(name).await }.await;

    match answer {
        Ok(lookup) => {
            let found = lookup
                .answers()
                .iter()
                .any(|record| matches!(&record.data, RData::TXT(txt) if txt.txt_data.concat() == value.as_bytes()));
            if found { Lookup::Found } else { Lookup::Missing }
        }
        Err(error) if error.is_no_records_found() => Lookup::Missing,
        Err(error) => {
            tracing::warn!(%name, %error, "the TXT lookup of a domain claim failed");
            Lookup::Failed
        }
    }
}

fn resolver() -> Result<TokioResolver, hickory_resolver::net::NetError> {
    let servers = config().nameservers;
    let mut builder = if servers.is_empty() {
        system_resolver()?
    } else {
        let servers = servers.iter().filter_map(|server| nameserver(server)).collect();
        TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(servers),
            TokioRuntimeProvider::default(),
        )
    };
    builder.options_mut().cache_size = 0;
    builder.build()
}

#[cfg(any(unix, windows))]
fn system_resolver() -> Result<ResolverBuilder<TokioRuntimeProvider>, hickory_resolver::net::NetError> {
    TokioResolver::builder_tokio()
}

/// Targets without DNS settings of their own, such as WASIX in a browser, ask Cloudflare.
#[cfg(not(any(unix, windows)))]
fn system_resolver() -> Result<ResolverBuilder<TokioRuntimeProvider>, hickory_resolver::net::NetError> {
    let config = ResolverConfig::udp_and_tcp(&hickory_resolver::config::CLOUDFLARE);
    Ok(TokioResolver::builder_with_config(
        config,
        TokioRuntimeProvider::default(),
    ))
}

/// `1.1.1.1`, `127.0.0.1:5353`, or `[::1]:53`. The provider refuses to boot with any other text.
pub(crate) fn nameserver(text: &str) -> Option<NameServerConfig> {
    let address = text
        .parse::<SocketAddr>()
        .ok()
        .or_else(|| text.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, 53)))?;
    let mut server = NameServerConfig::udp_and_tcp(address.ip());
    for connection in &mut server.connections {
        connection.port = address.port();
    }
    Some(server)
}
