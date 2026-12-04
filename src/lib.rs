//! Database-per-tenant multi-tenancy for Laravel Rust.
//!
//! Each tenant has its own database. The tenant is an immutable value scoped to a future, never
//! global state, and a query outside a tenant scope fails instead of reaching another database.
//!
//! ```ignore
//! tenancy::run(&tenant, async {
//!     Invoice::query().get().await // reads the tenant's database
//! })
//! .await?;
//! ```
//!
//! Start with [`TenancyServiceProvider`], the route middleware in [`middleware`], and [`run`].
//! The README describes the setup, and `CONCEPT.md` the design.

#[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
compile_error!("enable at least one database feature: `postgres`, `mysql`, or `sqlite`");

pub mod cache;
mod config;
pub mod console;
mod context;
pub mod database;
mod id;
pub mod jobs;
pub mod middleware;
pub mod migrate;
pub mod pools;
mod provider;
pub mod provision;
pub mod registry;
mod resolver;
pub mod storage;
pub mod tokens;
pub mod url;

pub use config::TenancyConfig;
pub use context::{TenantContext, central, current, run, spawn, try_current};
pub use id::{Domain, TenantId};
pub use provider::TenancyServiceProvider;
pub use registry::{Tenant, TenantStatus};

/// The default connection name tenancy applications must use. It is never registered, so a query
/// that runs outside a tenant scope fails instead of reaching some other database.
pub const NO_TENANT: &str = "tenancy:none";

/// Everything that can go wrong in this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The code runs outside a tenant scope, or inside [`central`].
    #[error("no tenant is active in this scope")]
    NoTenant,
    /// The text is not a lowercase slug of 1 to 63 characters.
    #[error("`{0}` is not a valid tenant id")]
    InvalidTenantId(String),
    /// The text is not a host name, with an optional port.
    #[error("`{0}` is not a valid domain")]
    InvalidDomain(String),
    /// No tenant in the registry has this id.
    #[error("tenant `{0}` does not exist")]
    UnknownTenant(TenantId),
    /// The tenant is still provisioning, or its provisioning failed.
    #[error("tenant `{0}` is not ready (status: {1})")]
    NotReady(TenantId, TenantStatus),
    /// A different tenant has this domain, or it is a central domain.
    #[error("domain `{0}` already belongs to a tenant")]
    DomainTaken(Domain),
    /// A tenant with this id exists.
    #[error("tenant `{0}` already exists")]
    TenantExists(TenantId),
    /// A different tenant has the database name that this id maps to.
    #[error("database `{0}` already belongs to a tenant")]
    DatabaseTaken(String),
    /// The configuration is not safe or not complete. The message names the problem.
    #[error("tenancy is misconfigured: {0}")]
    Misconfigured(String),
    /// A query failed.
    #[error(transparent)]
    Database(#[from] laravel::db::sqlx::Error),
    /// A tenant token that is not valid: tampered, expired, used, revoked, for a different purpose
    /// or tenant, or for a tenant that is not ready.
    #[error("the tenant token is not valid")]
    InvalidToken,
    /// A file path that could leave the tenant's directory.
    #[error("`{0}` is not a valid path in the tenant's directory")]
    InvalidPath(String),
    /// A SQLite tenant file could not be created or deleted.
    #[error("tenant database file: {0}")]
    Io(#[from] std::io::Error),
    /// A framework call failed.
    #[error("{0}")]
    Laravel(laravel::Error),
}

impl From<laravel::Error> for Error {
    fn from(error: laravel::Error) -> Self {
        Self::Laravel(error)
    }
}

/// The result type of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;
