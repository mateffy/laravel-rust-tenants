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
    /// Whether each tenant gets a schema in one PostgreSQL database instead of a database of its
    /// own. `TENANCY_DATABASE_SERVER` then names that database:
    /// `postgres://user:pass@127.0.0.1:5432/yourapp`.
    #[env("TENANCY_POSTGRES_SCHEMAS", default = false)]
    pub postgres_schemas: bool,
    /// Prepended to the tenant id to name its database.
    #[env("TENANCY_DATABASE_PREFIX", default = "tenant_")]
    pub database_prefix: String,
    /// Pool size per tenant database.
    #[env("TENANCY_POOL_SIZE", default = 5)]
    pub pool_size: u32,
    /// The most tenant pools that stay open. Unused pools above this close, least recently used
    /// first. `0` means no limit.
    #[env("TENANCY_MAX_POOLS", default = 100)]
    pub max_pools: usize,
    /// How long an unused connection of a tenant pool stays open.
    #[env("TENANCY_POOL_IDLE_SECONDS", default = 300)]
    pub pool_idle_seconds: u64,
    /// Whether provisioning gives each tenant its own database user, with access to its own
    /// database only. PostgreSQL and MySQL only; SQLite has no users.
    #[env("TENANCY_DATABASE_USERS", default = false)]
    pub database_users: bool,
    /// The disk that holds the files of each tenant, in a directory of its own.
    #[env("TENANCY_DISK", default = "local")]
    pub disk: String,
    /// The directory on the disk that holds the tenant directories.
    #[env("TENANCY_DISK_PREFIX", default = "tenants")]
    pub disk_prefix: String,
    /// Hosts that serve the central app rather than a tenant.
    #[env("TENANCY_CENTRAL_DOMAINS", separator = ",")]
    pub central_domains: Vec<String>,
    /// The path that starts tenant URLs on the central domains, such as `/@` for
    /// `example.com/@acme/invoices`. Empty means tenants are identified by host only. Requires the
    /// global `tenancy::middleware::identify_by_path`.
    #[env("TENANCY_PATH_PREFIX", default = "")]
    pub path_prefix: String,
    /// How long a resolved `host → tenant id` stays cached.
    #[env("TENANCY_RESOLVER_TTL_SECONDS", default = 60)]
    pub resolver_ttl_seconds: u64,
}
