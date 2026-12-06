use laravel::config::Section;

/// The `TENANCY_DOMAINS_*` settings. `DomainsServiceProvider` reads them from the environment.
#[derive(Debug, Clone, Section)]
pub struct DomainsConfig {
    /// The label in front of the domain that holds the TXT record:
    /// `_laravel-tenants.app.acme.com`.
    #[env("TENANCY_DOMAINS_RECORD", default = "_laravel-tenants")]
    pub record: String,
    /// The DNS servers to ask, such as `1.1.1.1,8.8.8.8` or `127.0.0.1:5353`. Empty means the
    /// servers of the operating system.
    #[env("TENANCY_DOMAINS_NAMESERVERS", separator = ",")]
    pub nameservers: Vec<String>,
    /// How long a tenant has to set the record before the claim expires.
    #[env("TENANCY_DOMAINS_PENDING_HOURS", default = 72)]
    pub pending_hours: i64,
    /// How often the record of a verified domain is checked again.
    #[env("TENANCY_DOMAINS_RECHECK_HOURS", default = 24)]
    pub recheck_hours: i64,
    /// How long a verified domain keeps working after its record disappears.
    #[env("TENANCY_DOMAINS_GRACE_HOURS", default = 168)]
    pub grace_hours: i64,
}

pub(crate) fn config() -> DomainsConfig {
    laravel::config().section::<DomainsConfig>().clone()
}
