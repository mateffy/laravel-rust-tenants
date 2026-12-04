//! Database-per-tenant multi-tenancy for Laravel Rust.
//!
//! The tenant is an immutable value scoped to a future, never global state. See `CONCEPT.md`.

#[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
compile_error!("enable at least one database feature: `postgres`, `mysql`, or `sqlite`");

pub mod cache;
mod config;
mod context;
pub mod database;
mod id;
pub mod jobs;
pub mod middleware;
pub mod migrate;
mod provider;
pub mod provision;
pub mod registry;
mod resolver;
pub mod url;

pub use config::TenancyConfig;
pub use context::{TenantContext, central, current, run, spawn, try_current};
pub use id::{Domain, TenantId};
pub use provider::TenancyServiceProvider;
pub use registry::{Tenant, TenantStatus};

/// The default connection name tenancy applications must use. It is never registered, so a query
/// that runs outside a tenant scope fails instead of reaching some other database.
pub const NO_TENANT: &str = "tenancy:none";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no tenant is active in this scope")]
    NoTenant,
    #[error("`{0}` is not a valid tenant id")]
    InvalidTenantId(String),
    #[error("`{0}` is not a valid domain")]
    InvalidDomain(String),
    #[error("tenant `{0}` does not exist")]
    UnknownTenant(TenantId),
    #[error("tenant `{0}` is not ready (status: {1})")]
    NotReady(TenantId, TenantStatus),
    #[error("domain `{0}` already belongs to a tenant")]
    DomainTaken(Domain),
    #[error("tenant `{0}` already exists")]
    TenantExists(TenantId),
    #[error("database `{0}` already belongs to a tenant")]
    DatabaseTaken(String),
    #[error("tenancy is misconfigured: {0}")]
    Misconfigured(String),
    #[error(transparent)]
    Database(#[from] laravel::db::sqlx::Error),
    #[error("tenant database file: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Laravel(laravel::Error),
}

impl From<laravel::Error> for Error {
    fn from(error: laravel::Error) -> Self {
        Self::Laravel(error)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
