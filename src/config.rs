use laravel::config::Section;

/// The `TENANCY_*` settings. `TenancyServiceProvider` reads them from the environment.
#[derive(Debug, Clone, Section)]
pub struct TenancyConfig {
    /// The connection that holds `tenants` and `tenant_domains`.
    #[env("TENANCY_CENTRAL_CONNECTION", default = "central")]
    pub central_connection: String,
    /// The server tenant databases live on, without a database name:
    /// `postgres://user:pass@127.0.0.1:5432`.
    #[env("TENANCY_DATABASE_SERVER")]
    pub database_server: String,
    /// Prepended to the tenant id to name its database.
    #[env("TENANCY_DATABASE_PREFIX", default = "tenant_")]
    pub database_prefix: String,
    /// Pool size per tenant database.
    #[env("TENANCY_POOL_SIZE", default = 5)]
    pub pool_size: u32,
    /// Hosts that serve the central app rather than a tenant.
    #[env("TENANCY_CENTRAL_DOMAINS", separator = ",")]
    pub central_domains: Vec<String>,
    /// How long a resolved `host → tenant id` stays cached.
    #[env("TENANCY_RESOLVER_TTL_SECONDS", default = 60)]
    pub resolver_ttl_seconds: u64,
}
