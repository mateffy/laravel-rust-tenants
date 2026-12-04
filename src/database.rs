//! Tenant databases: naming, creating, copying, and dropping them, and one lazily registered
//! connection per tenant.
//!
//! `TENANCY_DATABASE_SERVER` selects the [`Adapter`] by its scheme:
//!
//! | Scheme | Adapter | A tenant database is |
//! |---|---|---|
//! | `postgres://` | [`Adapter::Postgres`] | a database on that server |
//! | `mysql://`, `mariadb://` | [`Adapter::MySql`] | a database (schema) on that server |
//! | `sqlite://` | [`Adapter::Sqlite`] | a file in that directory |

use std::path::PathBuf;

use laravel::config::database::ConnectionConfig;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{self, AnyConnection};

use crate::registry::config;
use crate::{Error, Result, Tenant};

/// The connection that runs `CREATE DATABASE` and similar statements on server databases.
const ADMIN_CONNECTION: &str = "tenancy:admin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adapter {
    Postgres,
    /// MySQL and MariaDB.
    MySql,
    Sqlite,
}

impl Adapter {
    /// The adapter for a server URL, by its scheme.
    pub fn for_url(url: &str) -> Result<Self> {
        match url.split_once(':').map(|(scheme, _)| scheme) {
            Some("postgres" | "postgresql") => Ok(Self::Postgres),
            Some("mysql" | "mariadb") => Ok(Self::MySql),
            Some("sqlite") => Ok(Self::Sqlite),
            _ => Err(Error::Misconfigured(format!(
                "`TENANCY_DATABASE_SERVER` must start with postgres://, mysql://, mariadb://, or sqlite://, not `{url}`"
            ))),
        }
    }

    /// The adapter of the configured tenant database server.
    pub fn current() -> Result<Self> {
        Self::for_url(&config().database_server)
    }
}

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
    let url = match Adapter::current()? {
        // `mode=rw`: a query must not create a missing tenant file.
        Adapter::Sqlite => format!("{}?mode=rw", sqlite_url(&database_name)?),
        Adapter::Postgres | Adapter::MySql => server_url(Some(identifier(&database_name)?)),
    };
    let mut connection = ConnectionConfig::new(url);
    connection.max_connections = config.pool_size;
    db::manager().add_connection(name.clone(), connection);

    Ok(name)
}

/// Closes and unregisters the tenant's pool, for example before its database is dropped.
pub fn disconnect(tenant: &Tenant) {
    db::manager().remove_connection(&connection_name(tenant));
}

pub async fn exists(tenant: &Tenant) -> Result<bool> {
    let name = tenant.database_name();
    let found: Option<i64> = match Adapter::current()? {
        Adapter::Postgres => {
            db::query!(admin()?, "SELECT 1::bigint FROM pg_database WHERE datname = {name}")
                .scalar()
                .await?
        }
        Adapter::MySql => {
            db::query!(
                admin()?,
                "SELECT 1 FROM information_schema.schemata WHERE schema_name = {name}"
            )
            .scalar()
            .await?
        }
        Adapter::Sqlite => return Ok(sqlite_path(&name)?.exists()),
    };

    Ok(found.is_some())
}

pub async fn create(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    match Adapter::current()? {
        Adapter::Postgres => {
            run(format!("CREATE DATABASE \"{database}\" TEMPLATE template0")).await?;
        }
        Adapter::MySql => {
            run(format!(
                "CREATE DATABASE `{database}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
            ))
            .await?;
        }
        Adapter::Sqlite => {
            let path = sqlite_path(database)?;
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory)?;
            }
            // An empty file is an empty SQLite database.
            std::fs::File::create_new(&path)?;
        }
    }
    Ok(())
}

/// Creates the tenant's database as a copy of `source`'s.
///
/// - Postgres copies the database with `TEMPLATE`. It disconnects `source` first, because
///   Postgres can't copy a database with open connections.
/// - MySQL creates the database, then copies each table and its rows. It doesn't copy views,
///   triggers, or stored routines.
/// - SQLite writes a copy of the file with `VACUUM INTO`.
pub async fn create_from(tenant: &Tenant, source: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    let source_name = source.database_name();
    let template = identifier(&source_name)?;

    match Adapter::current()? {
        Adapter::Postgres => {
            disconnect(source);
            terminate_connections(source).await?;
            run(format!("CREATE DATABASE \"{database}\" TEMPLATE \"{template}\"")).await?;
        }
        Adapter::MySql => {
            create(tenant).await?;
            copy_mysql_tables(template, database).await?;
        }
        Adapter::Sqlite => {
            let path = sqlite_path(database)?;
            if path.exists() {
                return Err(Error::Misconfigured(format!("`{}` already exists", path.display())));
            }
            let path = path.to_string_lossy().replace('\'', "''");
            let source_connection = db::connection(&register(source)?)?;
            source_connection
                .query(AssertSqlSafe(format!("VACUUM INTO '{path}'")))
                .statement()
                .await?;
        }
    }
    Ok(())
}

pub async fn drop(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    disconnect(tenant);

    match Adapter::current()? {
        Adapter::Postgres => {
            terminate_connections(tenant).await?;
            run(format!("DROP DATABASE IF EXISTS \"{database}\"")).await?;
        }
        Adapter::MySql => {
            terminate_connections(tenant).await?;
            run(format!("DROP DATABASE IF EXISTS `{database}`")).await?;
        }
        Adapter::Sqlite => {
            let path = sqlite_path(database)?;
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let mut file = path.clone().into_os_string();
                file.push(suffix);
                match std::fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}

/// Ends other sessions on the tenant's server database.
async fn terminate_connections(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    match Adapter::current()? {
        Adapter::Postgres => {
            db::query!(
                admin()?,
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = {name} AND pid <> pg_backend_pid()"
            )
            .select()
            .await?;
        }
        Adapter::MySql => {
            let ids: Vec<i64> = db::query!(
                admin()?,
                "SELECT CAST(id AS SIGNED) AS id FROM information_schema.processlist \
                 WHERE db = {name} AND id <> CONNECTION_ID()"
            )
            .select()
            .await?
            .iter()
            .map(|row| row.try_get::<i64>("id"))
            .collect::<Result<_, _>>()?;
            for id in ids {
                // The session can end between the lookup and the `KILL`.
                let _ = run(format!("KILL {id}")).await;
            }
        }
        Adapter::Sqlite => {}
    }
    Ok(())
}

async fn copy_mysql_tables(source: &str, target: &str) -> Result<()> {
    let tables: Vec<String> = db::query!(
        admin()?,
        "SELECT table_name AS name FROM information_schema.tables \
         WHERE table_schema = {source} AND table_type = 'BASE TABLE'"
    )
    .select()
    .await?
    .iter()
    .map(|row| row.try_get::<String>("name"))
    .collect::<Result<_, _>>()?;

    // One transaction keeps one session, so the foreign key setting applies to every copy.
    let mut tx = admin()?.begin().await?;
    tx.query("SET FOREIGN_KEY_CHECKS = 0").statement().await?;
    let mut result = Ok(());
    for table in &tables {
        let table = table.replace('`', "``");
        let copy = async {
            tx.query(AssertSqlSafe(format!(
                "CREATE TABLE `{target}`.`{table}` LIKE `{source}`.`{table}`"
            )))
            .statement()
            .await?;
            tx.query(AssertSqlSafe(format!(
                "INSERT INTO `{target}`.`{table}` SELECT * FROM `{source}`.`{table}`"
            )))
            .statement()
            .await
        };
        if let Err(error) = copy.await {
            result = Err(error);
            break;
        }
    }
    tx.query("SET FOREIGN_KEY_CHECKS = 1").statement().await?;
    tx.commit().await?;
    Ok(result?)
}

/// The admin connection for server databases: the `postgres` maintenance database on Postgres,
/// and no database on MySQL.
fn admin() -> Result<AnyConnection> {
    if let Ok(connection) = db::connection(ADMIN_CONNECTION) {
        return Ok(connection);
    }

    let url = match Adapter::current()? {
        Adapter::Postgres => server_url(Some("postgres")),
        Adapter::MySql => server_url(None),
        Adapter::Sqlite => {
            return Err(Error::Misconfigured("SQLite has no admin connection".to_owned()));
        }
    };
    let mut connection = ConnectionConfig::new(url);
    connection.max_connections = 2;
    db::manager().add_connection(ADMIN_CONNECTION, connection);

    Ok(db::connection(ADMIN_CONNECTION)?)
}

async fn run(sql: String) -> Result<()> {
    admin()?.query(AssertSqlSafe(sql)).statement().await?;
    Ok(())
}

/// `TENANCY_DATABASE_SERVER` with `database` as its path. Query parameters, such as
/// `?sslmode=require`, stay at the end.
fn server_url(database: Option<&str>) -> String {
    let server = config().database_server;
    let (base, query) = match server.split_once('?') {
        Some((base, query)) => (base.trim_end_matches('/').to_owned(), format!("?{query}")),
        None => (server.trim_end_matches('/').to_owned(), String::new()),
    };
    match database {
        Some(database) => format!("{base}/{database}{query}"),
        None => format!("{base}{query}"),
    }
}

fn sqlite_url(database: &str) -> Result<String> {
    let database = identifier(database)?;
    let directory = config().database_server;
    let directory = directory.split('?').next().unwrap_or_default().trim_end_matches('/');
    Ok(format!("{directory}/{database}.sqlite"))
}

/// The file of a SQLite tenant database. A relative directory is relative to the application.
fn sqlite_path(database: &str) -> Result<PathBuf> {
    let url = sqlite_url(database)?;
    let path = PathBuf::from(url.trim_start_matches("sqlite:").trim_start_matches("//"));
    if path.is_absolute() {
        return Ok(path);
    }
    let base = laravel::config()
        .section::<laravel::config::app::App>()
        .base_path
        .clone();
    Ok(base.join(path))
}

/// Database names are interpolated into DDL and file names, so they may only contain `[a-z0-9_]`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scheme_selects_the_adapter() {
        assert_eq!(
            Adapter::for_url("postgres://localhost:5432").unwrap(),
            Adapter::Postgres
        );
        assert_eq!(Adapter::for_url("postgresql://localhost").unwrap(), Adapter::Postgres);
        assert_eq!(Adapter::for_url("mysql://root@localhost").unwrap(), Adapter::MySql);
        assert_eq!(Adapter::for_url("mariadb://root@localhost").unwrap(), Adapter::MySql);
        assert_eq!(Adapter::for_url("sqlite://storage/tenants").unwrap(), Adapter::Sqlite);
        assert!(Adapter::for_url("redis://localhost").is_err());
        assert!(Adapter::for_url("").is_err());
    }
}
