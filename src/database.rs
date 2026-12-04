//! Tenant databases on Postgres: naming, creation, and one lazily registered connection each.

use laravel::config::database::ConnectionConfig;
use laravel::db;
use laravel::db::sqlx::AssertSqlSafe;

use crate::registry::{central, config};
use crate::{Error, Result, Tenant};

/// The name of the connection that `tenant`'s scope makes the default.
pub fn connection_name(tenant: &Tenant) -> String {
    format!("tenant:{}", tenant.id)
}

/// Registers the tenant's connection once per application. The pool opens on the first query.
pub(crate) fn register(tenant: &Tenant) -> Result<String> {
    let name = connection_name(tenant);
    if db::connection(&name).is_ok() {
        return Ok(name);
    }

    let config = config();
    let database_name = tenant.database_name();
    let database = identifier(&database_name)?;
    let mut connection =
        ConnectionConfig::new(format!("{}/{}", config.database_server.trim_end_matches('/'), database));
    connection.max_connections = config.pool_size;
    db::manager().add_connection(name.clone(), connection);

    Ok(name)
}

/// Closes and unregisters the tenant's pool, for example after its database was dropped.
pub fn disconnect(tenant: &Tenant) {
    db::manager().remove_connection(&connection_name(tenant));
}

pub async fn exists(tenant: &Tenant) -> Result<bool> {
    let found: Option<i32> = central()?
        .query("SELECT 1 FROM pg_database WHERE datname = $1")
        .bind(tenant.database_name())
        .scalar()
        .await?;

    Ok(found.is_some())
}

pub async fn create(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    central()?
        .query(AssertSqlSafe(format!(
            "CREATE DATABASE \"{database}\" TEMPLATE template0"
        )))
        .statement()
        .await?;
    Ok(())
}

/// Creates the tenant's database as a copy of `source`'s. Disconnects `source` first, since
/// Postgres can't copy a database with open connections.
pub async fn create_from(tenant: &Tenant, source: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    let source_name = source.database_name();
    let template = identifier(&source_name)?;
    disconnect(source);
    terminate_connections(source).await?;
    central()?
        .query(AssertSqlSafe(format!(
            "CREATE DATABASE \"{database}\" TEMPLATE \"{template}\""
        )))
        .statement()
        .await?;
    Ok(())
}

pub async fn drop(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    disconnect(tenant);
    terminate_connections(tenant).await?;
    central()?
        .query(AssertSqlSafe(format!("DROP DATABASE IF EXISTS \"{database}\"")))
        .statement()
        .await?;
    Ok(())
}

async fn terminate_connections(tenant: &Tenant) -> Result<()> {
    central()?
        .query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()")
        .bind(tenant.database_name())
        .select()
        .await?;
    Ok(())
}

/// Database names are interpolated into DDL, so they may only contain `[a-z0-9_]`.
fn identifier(name: &str) -> Result<&str> {
    let valid = (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');

    if valid {
        Ok(name)
    } else {
        Err(Error::Misconfigured(format!("`{name}` is not a safe database name")))
    }
}
