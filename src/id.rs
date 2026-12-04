use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Error;

/// A tenant's id: a lowercase slug such as `dev` or `scholl-prod`.
///
/// Ids end up in database names and cache keys, so this type is the only way one reaches SQL.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TenantId(String);

impl TenantId {
    pub fn new(id: impl Into<String>) -> Result<Self, Error> {
        let id = id.into();
        let valid = (1..=63).contains(&id.len())
            && id.as_bytes()[0].is_ascii_alphanumeric()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-');

        if valid {
            Ok(Self(id))
        } else {
            Err(Error::InvalidTenantId(id))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for TenantId {
    type Err = Error;

    fn from_str(id: &str) -> Result<Self, Error> {
        Self::new(id)
    }
}

impl TryFrom<String> for TenantId {
    type Error = Error;

    fn try_from(id: String) -> Result<Self, Error> {
        Self::new(id)
    }
}

impl From<TenantId> for String {
    fn from(id: TenantId) -> Self {
        id.0
    }
}

/// A normalized host, optionally with a port: `acme.immocore.de` or `host.docker.internal:8080`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Domain(String);

impl Domain {
    /// Lowercases the host and strips a scheme, path, trailing dot, and default ports.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let host = input.trim();
        let host = host.split_once("://").map_or(host, |(_, rest)| rest);
        let host = host.split(['/', '?', '#']).next().unwrap_or_default();
        let host = host.to_ascii_lowercase();
        let host = host
            .strip_suffix(":80")
            .or_else(|| host.strip_suffix(":443"))
            .unwrap_or(&host);
        let host = host.trim_end_matches('.');

        let (name, port) = match host.rsplit_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        };

        let valid_name = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    && !label.starts_with('-')
                    && !label.ends_with('-')
            });
        let valid_port = port.is_none_or(|port| port.parse::<u16>().is_ok());

        if valid_name && valid_port {
            Ok(Self(host.to_owned()))
        } else {
            Err(Error::InvalidDomain(input.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Domain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Domain {
    type Error = Error;

    fn try_from(domain: String) -> Result<Self, Error> {
        Self::parse(&domain)
    }
}

impl From<Domain> for String {
    fn from(domain: Domain) -> Self {
        domain.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_ids_are_slugs() {
        assert!(TenantId::new("dev").is_ok());
        assert!(TenantId::new("scholl-prod_2").is_ok());
        for bad in ["", "Dev", "-dev", "a b", "x\"; DROP DATABASE", &"a".repeat(64)] {
            assert!(TenantId::new(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn domains_are_normalized() {
        assert_eq!(
            Domain::parse("https://Acme.Example.com/path").unwrap().as_str(),
            "acme.example.com"
        );
        assert_eq!(Domain::parse("acme.test:443").unwrap().as_str(), "acme.test");
        assert_eq!(
            Domain::parse("host.docker.internal:8080").unwrap().as_str(),
            "host.docker.internal:8080"
        );
        assert_eq!(Domain::parse("acme.test.").unwrap().as_str(), "acme.test");
        for bad in ["", "acme..test", "-acme.test", "acme.test:99999", "acme_test.com"] {
            assert!(Domain::parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
