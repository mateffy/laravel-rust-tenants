use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Error;

/// A tenant's id: a lowercase slug such as `dev` or `acme-prod`.
///
/// Ids end up in database names and cache keys, so this type is the only way one reaches SQL.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TenantId(String);

impl TenantId {
    /// Validates `id`: 1 to 63 characters of `a-z`, `0-9`, `-`, and `_`, starting with a letter or
    /// digit.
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

    /// The id as text.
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

/// A normalized host, optionally with a port: `acme.example.com` or `host.docker.internal:8080`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Domain(String);

impl Domain {
    /// Lowercases the host and strips a scheme, path, query, fragment, one trailing dot, and the
    /// ports 80 and 443. Names are ASCII: use the punycode form (`xn--...`) of other names. IPv4
    /// addresses are names too; IPv6 addresses are not supported.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let invalid = || Error::InvalidDomain(input.to_owned());
        let host = input.trim();
        let host = host.split_once("://").map_or(host, |(_, rest)| rest);
        let host = host.split(['/', '?', '#']).next().unwrap_or_default();
        let host = host.to_ascii_lowercase();

        let (name, port) = match host.rsplit_once(':') {
            Some((name, port)) => (name, Some(port.parse::<u16>().map_err(|_| invalid())?)),
            None => (host.as_str(), None),
        };
        let name = name.strip_suffix('.').unwrap_or(name);

        let valid_name = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    && !label.starts_with('-')
                    && !label.ends_with('-')
            });
        if !valid_name {
            return Err(invalid());
        }
        Ok(Self(match port {
            None | Some(80 | 443) => name.to_owned(),
            Some(port) => format!("{name}:{port}"),
        }))
    }

    /// The normalized host as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name without its port: `notes.acme.test` for `notes.acme.test:8000`.
    pub fn host(&self) -> &str {
        self.0.split_once(':').map_or(&self.0, |(host, _)| host)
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

    fn domain(input: &str) -> String {
        Domain::parse(input).expect(input).to_string()
    }

    fn rejects(input: &str) {
        assert!(
            matches!(Domain::parse(input), Err(Error::InvalidDomain(raw)) if raw == input),
            "`{input}` should be rejected"
        );
    }

    #[test]
    fn the_host_is_the_name_without_its_port() {
        for (input, host) in [
            ("notes.acme.test:8000", "notes.acme.test"),
            ("https://notes.acme.test:443/x", "notes.acme.test"),
            ("acme.test", "acme.test"),
        ] {
            assert_eq!(Domain::parse(input).unwrap().host(), host, "{input}");
        }
    }

    #[test]
    fn tenant_ids_are_lowercase_slugs() {
        for id in [
            "a",
            "0",
            "dev",
            "acme-prod",
            "acme_prod_2",
            "9lives",
            "a-",
            "a_",
            "a--b",
            &"a".repeat(63),
        ] {
            assert_eq!(TenantId::new(id).unwrap().as_str(), id);
        }
    }

    #[test]
    fn tenant_ids_reject_everything_that_could_reach_sql_or_a_path() {
        let long = "a".repeat(64);
        for id in [
            "",
            "Dev",
            "dEv",
            "-dev",
            "_dev",
            " dev",
            "dev ",
            "a b",
            "a.b",
            "a/b",
            "../a",
            "a\\b",
            "a:b",
            "a;b",
            "a'b",
            "a\"b",
            "a`b",
            "a\0b",
            "a\nb",
            "ä",
            "dev\u{200b}",
            "x\"; DROP DATABASE",
            &long,
        ] {
            assert!(
                matches!(TenantId::new(id), Err(Error::InvalidTenantId(raw)) if raw == id),
                "{id:?} should be rejected"
            );
        }
    }

    #[test]
    fn tenant_ids_convert_and_deserialize_only_when_valid() {
        let id: TenantId = "acme".parse().unwrap();
        assert_eq!(id.to_string(), "acme");
        assert_eq!(String::from(id.clone()), "acme");
        assert_eq!(TenantId::try_from("acme".to_owned()).unwrap(), id);
        assert!("Acme".parse::<TenantId>().is_err());

        assert_eq!(serde_json::to_string(&id).unwrap(), "\"acme\"");
        assert_eq!(serde_json::from_str::<TenantId>("\"acme\"").unwrap(), id);
        // A tampered job payload can't carry an unsafe id.
        assert!(serde_json::from_str::<TenantId>("\"acme; DROP\"").is_err());
        assert!(serde_json::from_str::<TenantId>("\"\"").is_err());
    }

    #[test]
    fn domains_keep_names_subdomains_and_ip_addresses() {
        assert_eq!(domain("acme.test"), "acme.test");
        assert_eq!(domain("app.eu.acme.example.co.uk"), "app.eu.acme.example.co.uk");
        assert_eq!(domain("localhost"), "localhost");
        assert_eq!(domain("127.0.0.1"), "127.0.0.1");
        assert_eq!(domain("10.0.0.12"), "10.0.0.12");
        assert_eq!(domain("a--b.test"), "a--b.test");
        assert_eq!(domain("xn--cme-8cd.test"), "xn--cme-8cd.test");
        assert_eq!(domain("1.test"), "1.test");
    }

    #[test]
    fn domains_are_normalized_to_one_spelling() {
        for spelling in [
            "acme.test",
            "ACME.TEST",
            "Acme.Test",
            "  acme.test\t",
            "acme.test.",
            "acme.test:80",
            "acme.test:443",
            "acme.test:080",
            "acme.test.:443",
            "http://acme.test",
            "https://acme.test/",
            "https://Acme.Test:443/path/to?query=1#fragment",
            "acme.test/../other.test",
            "acme.test?x=evil.test",
            "acme.test#evil.test",
        ] {
            assert_eq!(domain(spelling), "acme.test", "{spelling}");
        }
    }

    #[test]
    fn domains_keep_other_ports() {
        assert_eq!(domain("acme.test:8080"), "acme.test:8080");
        assert_eq!(domain("ACME.test.:8080"), "acme.test:8080");
        assert_eq!(domain("acme.test:08080"), "acme.test:8080");
        assert_eq!(domain("http://acme.test:8443/x"), "acme.test:8443");
        assert_eq!(domain("localhost:3000"), "localhost:3000");
        assert_eq!(domain("127.0.0.1:8000"), "127.0.0.1:8000");
        assert_eq!(domain("host.docker.internal:65535"), "host.docker.internal:65535");
        assert_eq!(domain("acme.test:0"), "acme.test:0");
        assert_ne!(domain("acme.test:8080"), domain("acme.test:8081"));
    }

    #[test]
    fn domains_reject_malformed_hosts() {
        for input in [
            "",
            " ",
            ".",
            "..",
            "https://",
            "acme..test",
            "acme.test..",
            ".acme.test",
            "-acme.test",
            "acme-.test",
            "acme.-test",
            "acme_test.com",
            "_dmarc.acme.test",
            "*.acme.test",
            "acme test",
            "acme.test,evil.test",
            "acme.test;evil.test",
            "acme.test\0",
            "acme.test\r\nx-evil: 1",
            "аcme.test", // Cyrillic `а`
            "acme.tëst",
            "user@acme.test",
            "user:pass@acme.test",
            "acme.test:",
            "acme.test:-1",
            "acme.test:65536",
            "acme.test:99999",
            "acme.test:80a",
            "acme.test:8080:80",
            "[::1]",
            "[::1]:8080",
            "::1",
            "mailto:acme.test",
        ] {
            rejects(input);
        }
    }

    #[test]
    fn domains_enforce_dns_length_limits() {
        let label = "a".repeat(63);
        assert_eq!(domain(&format!("{label}.test")), format!("{label}.test"));
        rejects(&format!("{label}a.test"));

        // Three 63-byte labels and a 61-byte one, joined by dots: 253 bytes.
        let longest = format!("{label}.{label}.{label}.{}", "a".repeat(61));
        assert_eq!(longest.len(), 253);
        assert_eq!(domain(&longest), longest);
        rejects(&format!("{longest}a"));
    }

    #[test]
    fn domains_convert_and_deserialize_only_when_valid() {
        let parsed = Domain::parse("Acme.Test").unwrap();
        assert_eq!(parsed.as_str(), "acme.test");
        assert_eq!(String::from(parsed.clone()), "acme.test");
        assert_eq!(Domain::try_from("acme.test:443".to_owned()).unwrap(), parsed);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), "\"acme.test\"");
        assert_eq!(serde_json::from_str::<Domain>("\"ACME.test\"").unwrap(), parsed);
        assert!(serde_json::from_str::<Domain>("\"acme..test\"").is_err());
    }
}
