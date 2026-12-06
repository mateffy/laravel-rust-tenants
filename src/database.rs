//! Tenant databases: naming, creating, copying, and dropping them, and one lazily registered
//! connection per tenant.
//!
//! `TENANCY_DATABASE_SERVER` selects the [`Adapter`] by its scheme:
//!
//! | Scheme | Adapter | A tenant database is |
//! |---|---|---|
//! | `postgres://` | [`Adapter::Postgres`] | a database on that server |
//! | `postgres://…/yourapp` and `TENANCY_POSTGRES_SCHEMAS=true` | [`Adapter::PostgresSchemas`] | a schema in that database |
//! | `mysql://`, `mariadb://` | [`Adapter::MySql`] | a database (schema) on that server |
//! | `sqlite://` | [`Adapter::Sqlite`] | a file in that directory |

use std::path::{Path, PathBuf};

use laravel::config::database::ConnectionConfig;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{self, AnyConnection};

use crate::registry::config;
use crate::{Error, Result, TenancyConfig, Tenant};

/// The connection that runs `CREATE DATABASE` and similar statements on server databases.
const ADMIN_CONNECTION: &str = "tenancy:admin";

/// The kind of server that holds the tenant databases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adapter {
    /// PostgreSQL, with a database for each tenant.
    Postgres,
    /// PostgreSQL, with a schema for each tenant in one database. Opt in with
    /// `TENANCY_POSTGRES_SCHEMAS=true`.
    PostgresSchemas,
    /// MySQL and MariaDB.
    MySql,
    /// SQLite, with one file for each tenant.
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

    /// The adapter of a configuration: the scheme of `TENANCY_DATABASE_SERVER`, and
    /// `TENANCY_POSTGRES_SCHEMAS`.
    pub fn for_config(config: &TenancyConfig) -> Result<Self> {
        let server = &config.database_server;
        let adapter = Self::for_url(server)?;
        match (adapter, config.postgres_schemas, url_database(server)) {
            (Self::Postgres, true, Some(database)) => {
                identifier(database).map_err(|_| {
                    Error::Misconfigured(format!(
                        "the database `{database}` in `TENANCY_DATABASE_SERVER` may only contain `a-z`, `0-9`, `_`, and `-`"
                    ))
                })?;
                Ok(Self::PostgresSchemas)
            }
            (Self::Postgres, true, None) => Err(Error::Misconfigured(
                "with `TENANCY_POSTGRES_SCHEMAS=true`, `TENANCY_DATABASE_SERVER` must name the database that holds the tenant schemas: postgres://user:pass@host:5432/yourapp".to_owned(),
            )),
            (_, true, _) => Err(Error::Misconfigured(
                "`TENANCY_POSTGRES_SCHEMAS=true` requires a postgres:// `TENANCY_DATABASE_SERVER`".to_owned(),
            )),
            (Self::Postgres, false, Some(database)) => Err(Error::Misconfigured(format!(
                "`TENANCY_DATABASE_SERVER` names the database `{database}`. Remove it for a database for each tenant, or set `TENANCY_POSTGRES_SCHEMAS=true` for a schema for each tenant in that database"
            ))),
            (adapter, false, _) => Ok(adapter),
        }
    }

    /// The adapter of the configured tenant database server.
    pub fn current() -> Result<Self> {
        Self::for_config(&config())
    }
}

/// The database in the path of `url`, such as `yourapp` in `postgres://host:5432/yourapp`.
fn url_database(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let rest = rest.split_once('?').map_or(rest, |(base, _)| base);
    let (_, path) = rest.split_once('/')?;
    Some(path.trim_end_matches('/')).filter(|path| !path.is_empty())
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

    db::manager().add_connection(name.clone(), connection_config(tenant)?);
    Ok(name)
}

/// The connection to `tenant`'s database. Each new physical connection first makes sure that it
/// is in that database, and fails if it is not. So a wrong server URL, a proxy, or a pooler that
/// routes to a different database can't serve tenant queries.
pub fn connection_config(tenant: &Tenant) -> Result<ConnectionConfig> {
    let adapter = Adapter::current()?;
    let database_name = tenant.database_name();
    let database = identifier(&database_name)?;
    let url = match adapter {
        // `mode=rw`: a query must not create a missing tenant file.
        Adapter::Sqlite => format!("sqlite://{}?mode=rw", sqlite_path(database)?.display()),
        Adapter::Postgres | Adapter::MySql | Adapter::PostgresSchemas => {
            // The schemas live in the database of the server URL.
            let url = server_url((adapter != Adapter::PostgresSchemas).then_some(database));
            match tenant.credentials()? {
                Some((user, password)) => with_credentials(&url, user, &password),
                None => url,
            }
        }
    };
    let mut connection = ConnectionConfig::new(url);
    if adapter == Adapter::PostgresSchemas {
        // The search path holds only the tenant schema: an unqualified name never reaches
        // `public`, where the central tables can be. The application name lets `drop` find the
        // sessions of the schema.
        connection = connection
            .initialize(AssertSqlSafe(format!("SET search_path TO \"{database}\"")))
            .initialize(AssertSqlSafe(format!(
                "SET application_name TO '{}'",
                session_name(database)
            )));
    }
    let config = config();
    let server_database = url_database(&config.database_server).unwrap_or_default();
    let mut connection = connection.initialize(AssertSqlSafe(database_guard(adapter, database, server_database)));
    connection.max_connections = config.pool_size;
    connection.idle_timeout = Some(std::time::Duration::from_secs(config.pool_idle_seconds).into());
    Ok(connection)
}

/// SQL that fails unless the connection is in `database`: for [`Adapter::PostgresSchemas`], the
/// schema `database` in the database `server_database`. Both are safe identifiers, so they can be
/// put in the SQL as literals.
fn database_guard(adapter: Adapter, database: &str, server_database: &str) -> String {
    match adapter {
        // `current_schema()` is the first schema of the search path that exists and that the user
        // may use, or null.
        Adapter::PostgresSchemas => format!(
            "DO $$ BEGIN IF current_database() <> '{server_database}' OR current_schema() IS DISTINCT FROM '{database}' THEN \
             RAISE EXCEPTION 'tenancy: connected to %.%, not {server_database}.{database}', \
             current_database(), coalesce(current_schema(), '(no schema)'); END IF; END $$"
        ),
        Adapter::Postgres => format!(
            "DO $$ BEGIN IF current_database() <> '{database}' THEN \
             RAISE EXCEPTION 'tenancy: connected to %, not {database}', current_database(); END IF; END $$"
        ),
        // MySQL can't raise an error outside stored programs. A subquery with two rows can't be a
        // value, so the `ELSE` branch fails.
        Adapter::MySql => {
            format!("SELECT CASE WHEN DATABASE() = '{database}' THEN 1 ELSE (SELECT 1 UNION ALL SELECT 2) END")
        }
        // SQLite can't raise an error outside triggers. `abs` of the smallest integer overflows.
        Adapter::Sqlite => format!(
            "SELECT CASE WHEN (SELECT substr(file, -length('/{database}.sqlite')) FROM pragma_database_list \
             WHERE name = 'main') = '/{database}.sqlite' THEN 1 ELSE abs(-9223372036854775808) END"
        ),
    }
}

/// The application name of the sessions of a tenant schema. PostgreSQL keeps 63 bytes of it.
fn session_name(schema: &str) -> String {
    let mut name = format!("tenancy:{schema}");
    name.truncate(63);
    name
}

/// Closes and unregisters the tenant's pool, for example before its database is dropped.
pub fn disconnect(tenant: &Tenant) {
    let name = connection_name(tenant);
    crate::context::forget(&name);
    crate::pools::forget(&name);
    db::manager().remove_connection(&name);
}

/// Whether the database of `tenant` exists.
pub async fn exists(tenant: &Tenant) -> Result<bool> {
    let name = tenant.database_name();
    let found: Option<i64> = match Adapter::current()? {
        Adapter::Postgres => {
            db::query!(admin()?, "SELECT 1::bigint FROM pg_database WHERE datname = {name}")
                .scalar()
                .await?
        }
        Adapter::PostgresSchemas => {
            db::query!(admin()?, "SELECT 1::bigint FROM pg_namespace WHERE nspname = {name}")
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

/// Creates the empty database of `tenant`.
pub async fn create(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    match Adapter::current()? {
        Adapter::Postgres => {
            run(format!("CREATE DATABASE \"{database}\" TEMPLATE template0")).await?;
        }
        Adapter::PostgresSchemas => run(format!("CREATE SCHEMA \"{database}\"")).await?,
        Adapter::MySql => {
            run(format!(
                "CREATE DATABASE `{database}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
            ))
            .await?;
        }
        Adapter::Sqlite => {
            let path = sqlite_path(database)?;
            std::fs::create_dir_all(sqlite_directory(&config().database_server, &base_path()))?;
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
/// - Postgres schemas are copied object by object, in one transaction: sequences, tables, rows,
///   defaults, constraints, indexes, and foreign keys. A source schema with other objects, such
///   as views, routines, types, or triggers, is refused, and no schema is created.
/// - MySQL creates the database, then copies each table and its rows. It doesn't copy views,
///   triggers, stored routines, or foreign keys. When the copy fails, the new database stays;
///   `provision::create` drops it.
/// - SQLite writes a copy of the file with `VACUUM INTO`, which fails if the file exists.
pub async fn create_from(tenant: &Tenant, source: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    let source_name = source.database_name();
    let template = identifier(&source_name)?;
    if !exists(source).await? {
        return Err(Error::Misconfigured(format!(
            "the database `{source_name}` of tenant `{}` doesn't exist",
            source.id
        )));
    }

    match Adapter::current()? {
        Adapter::Postgres => {
            disconnect(source);
            terminate_postgres_sessions(&source_name).await?;
            run(format!("CREATE DATABASE \"{database}\" TEMPLATE \"{template}\"")).await?;
        }
        Adapter::PostgresSchemas => {
            let copy = include_str!("postgres_schema_copy.sql")
                .replace("{source}", template)
                .replace("{target}", database);
            let mut tx = admin()?.begin().await?;
            tx.query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .statement()
                .await?;
            tx.query(AssertSqlSafe(copy)).statement().await?;
            tx.commit().await?;
        }
        Adapter::MySql => {
            create(tenant).await?;
            copy_mysql_tables(template, database).await?;
        }
        Adapter::Sqlite => {
            let path = sqlite_path(database)?.to_string_lossy().replace('\'', "''");
            let source_connection = db::connection(&register(source)?)?;
            source_connection
                .query(AssertSqlSafe(format!("VACUUM INTO '{path}'")))
                .statement()
                .await?;
        }
    }
    Ok(())
}

/// Drops the database of `tenant`, after its connections close. A missing database is not an
/// error.
pub async fn drop(tenant: &Tenant) -> Result<()> {
    let name = tenant.database_name();
    let database = identifier(&name)?;
    disconnect(tenant);

    match Adapter::current()? {
        Adapter::Postgres => {
            // `FORCE` (Postgres 13+) ends open sessions in the same statement.
            run(format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)")).await?;
            if let Some(user) = tenant.database_user() {
                run(format!("DROP ROLE IF EXISTS \"{}\"", identifier(user)?)).await?;
            }
        }
        Adapter::PostgresSchemas => {
            terminate_schema_sessions(database).await?;
            run(format!("DROP SCHEMA IF EXISTS \"{database}\" CASCADE")).await?;
            if let Some(user) = tenant.database_user() {
                // `DROP OWNED` removes the rights that the role still holds, in case it has some.
                let user = identifier(user)?;
                run(format!(
                    "DO $$ BEGIN IF EXISTS (SELECT FROM pg_roles WHERE rolname = '{user}') THEN \
                     DROP OWNED BY \"{user}\"; DROP ROLE \"{user}\"; END IF; END $$"
                ))
                .await?;
            }
        }
        Adapter::MySql => {
            terminate_mysql_sessions(database).await?;
            run(format!("DROP DATABASE IF EXISTS `{database}`")).await?;
            if let Some(user) = tenant.database_user() {
                run(format!("DROP USER IF EXISTS '{}'@'%'", identifier(user)?)).await?;
            }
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

/// Gives `tenant` its own database user, which can use only the tenant's database, and stores it
/// in the registry. The tenant's connections then log in as that user. On PostgreSQL the user
/// also becomes the owner of the database and of everything in it. With a schema for each tenant,
/// the user owns the schema and everything in it instead, and the schema is its search path.
/// SQLite has no users, so there this does nothing.
///
/// Provisioning calls this when `TENANCY_DATABASE_USERS` is on. Call it for tenants that were
/// created before; `tenants:isolate` does that.
pub async fn isolate(tenant: &mut Tenant) -> Result<()> {
    let adapter = Adapter::current()?;
    if adapter == Adapter::Sqlite {
        return Ok(());
    }
    let name = tenant.database_name();
    let database = identifier(&name)?;
    // Letters and digits only, so they are safe in SQL literals and in URLs.
    let user = format!("tenancy_{}", laravel::str::random(20).to_lowercase());
    let password = laravel::str::random(40);

    match adapter {
        Adapter::Postgres => {
            run(format!("CREATE ROLE \"{user}\" LOGIN PASSWORD '{password}'")).await?;
            run(format!("REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC")).await?;
            run(format!("ALTER DATABASE \"{database}\" OWNER TO \"{user}\"")).await?;
            give_postgres_database_to(database, &user).await?;
        }
        Adapter::PostgresSchemas => {
            let server_database = url_database(&config().database_server).unwrap_or_default().to_owned();
            // The user connects with the `CONNECT` right of `PUBLIC`. A `GRANT` would race: two
            // grants on one database at the same time fail.
            run(format!("CREATE ROLE \"{user}\" LOGIN PASSWORD '{password}'")).await?;
            run(format!("REVOKE ALL ON SCHEMA \"{database}\" FROM PUBLIC")).await?;
            // Also for sessions that don't come from the tenant's pool, such as `psql`.
            run(format!(
                "ALTER ROLE \"{user}\" IN DATABASE \"{server_database}\" SET search_path TO \"{database}\""
            ))
            .await?;
            give_postgres_objects_to(&admin()?, &format!("n.nspname = '{database}'"), &user).await?;
        }
        Adapter::MySql | Adapter::Sqlite => {
            run(format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{password}'")).await?;
            run(format!("GRANT ALL PRIVILEGES ON `{database}`.* TO '{user}'@'%'")).await?;
        }
    }
    // Close the pool of the old user before the new one is stored.
    disconnect(tenant);
    tenant.store_credentials(&user, &password).await
}

/// Makes `user` the owner of everything in `database`, on a connection to it.
async fn give_postgres_database_to(database: &str, user: &str) -> Result<()> {
    let name = format!("tenancy:admin:{database}");
    let mut connection = ConnectionConfig::new(server_url(Some(database)));
    connection.max_connections = 1;
    db::manager().add_connection(name.clone(), connection);
    let result = give_postgres_objects_to(
        &db::connection(&name)?,
        "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'",
        user,
    )
    .await;
    db::manager().remove_connection(&name);
    result
}

/// Makes `user` the owner of the schemas that match the SQL condition `schemas` (on `n`, a row of
/// `pg_namespace`), and of their tables, views, sequences, and routines. The server user or the
/// user of a copied tenant owned them, and only an owner can change a table in a migration.
async fn give_postgres_objects_to(connection: &AnyConnection, schemas: &str, user: &str) -> Result<()> {
    connection
        .query(AssertSqlSafe(format!(
            "DO $$ DECLARE r record; BEGIN
               FOR r IN SELECT n.nspname FROM pg_namespace n WHERE {schemas} LOOP
                 EXECUTE format('ALTER SCHEMA %I OWNER TO %I', r.nspname, '{user}');
               END LOOP;
               FOR r IN SELECT c.oid::regclass AS object, c.relkind FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE {schemas}
                   AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d
                     WHERE d.objid = c.oid AND c.relkind = 'S' AND d.deptype IN ('a', 'i')) LOOP
                 EXECUTE format('ALTER %s %s OWNER TO %I',
                   CASE r.relkind WHEN 'S' THEN 'SEQUENCE' WHEN 'v' THEN 'VIEW'
                     WHEN 'm' THEN 'MATERIALIZED VIEW' WHEN 'f' THEN 'FOREIGN TABLE' ELSE 'TABLE' END,
                   r.object, '{user}');
               END LOOP;
               FOR r IN SELECT p.oid::regprocedure AS routine FROM pg_proc p
                 JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE {schemas} LOOP
                 EXECUTE format('ALTER ROUTINE %s OWNER TO %I', r.routine, '{user}');
               END LOOP;
             END $$"
        )))
        .statement()
        .await?;
    Ok(())
}

/// Ends other sessions on a Postgres database.
async fn terminate_postgres_sessions(name: &str) -> Result<()> {
    db::query!(
        admin()?,
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = {name} AND pid <> pg_backend_pid()"
    )
    .select()
    .await?;
    Ok(())
}

/// Ends the sessions of a tenant schema, which its pools in other processes keep open.
async fn terminate_schema_sessions(schema: &str) -> Result<()> {
    let session = session_name(schema);
    db::query!(
        admin()?,
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = current_database() AND application_name = {session} AND pid <> pg_backend_pid()"
    )
    .select()
    .await?;
    Ok(())
}

/// Ends other sessions on a MySQL database.
async fn terminate_mysql_sessions(name: &str) -> Result<()> {
    #[derive(db::FromRow)]
    struct Session {
        id: i64,
    }

    let sessions: Vec<Session> = db::query!(
        admin()?,
        "SELECT CAST(id AS SIGNED) AS id FROM information_schema.processlist \
         WHERE db = {name} AND id <> CONNECTION_ID()"
    )
    .select_as()
    .await?;
    for Session { id } in sessions {
        // The session can end between the lookup and the `KILL`.
        let _ = run(format!("KILL {id}")).await;
    }
    Ok(())
}

async fn copy_mysql_tables(source: &str, target: &str) -> Result<()> {
    #[derive(db::FromRow)]
    struct Table {
        name: String,
    }

    let tables: Vec<Table> = db::query!(
        admin()?,
        "SELECT table_name AS name FROM information_schema.tables \
         WHERE table_schema = {source} AND table_type = 'BASE TABLE'"
    )
    .select_as()
    .await?;

    // One transaction keeps one session, so the foreign key setting applies to every copy. If a
    // copy fails, the setting can stay off on that admin session. That is safe: the admin
    // connection only runs DDL, and the next copy turns it off again.
    let mut tx = admin()?.begin().await?;
    tx.query("SET FOREIGN_KEY_CHECKS = 0").statement().await?;
    for Table { name } in &tables {
        let table = name.replace('`', "``");
        tx.query(AssertSqlSafe(format!(
            "CREATE TABLE `{target}`.`{table}` LIKE `{source}`.`{table}`"
        )))
        .statement()
        .await?;
        tx.query(AssertSqlSafe(format!(
            "INSERT INTO `{target}`.`{table}` SELECT * FROM `{source}`.`{table}`"
        )))
        .statement()
        .await?;
    }
    tx.query("SET FOREIGN_KEY_CHECKS = 1").statement().await?;
    tx.commit().await?;
    Ok(())
}

/// The admin connection for server databases: the `postgres` maintenance database on Postgres,
/// the database of the tenant schemas with a schema for each tenant, and no database on MySQL.
fn admin() -> Result<AnyConnection> {
    if let Ok(connection) = db::connection(ADMIN_CONNECTION) {
        return Ok(connection);
    }

    // Only the Postgres and MySQL adapters call this.
    let database = (Adapter::current()? == Adapter::Postgres).then_some("postgres");
    let url = server_url(database);
    let mut connection = ConnectionConfig::new(url);
    connection.max_connections = 2;
    db::manager().add_connection(ADMIN_CONNECTION, connection);

    Ok(db::connection(ADMIN_CONNECTION)?)
}

async fn run(sql: String) -> Result<()> {
    admin()?.query(AssertSqlSafe(sql)).statement().await?;
    Ok(())
}

fn server_url(database: Option<&str>) -> String {
    with_database(&config().database_server, database)
}

/// `server` with `database` as its path. Query parameters, such as `?sslmode=require`, stay at
/// the end.
fn with_database(server: &str, database: Option<&str>) -> String {
    let (base, query) = server
        .split_once('?')
        .map_or((server, ""), |(base, query)| (base, query));
    let base = base.trim_end_matches('/');
    let path = database.map_or_else(String::new, |database| format!("/{database}"));
    let query = if query.is_empty() {
        String::new()
    } else {
        format!("?{query}")
    };

    format!("{base}{path}{query}")
}

/// `url` with `user` and `password` instead of its own credentials.
fn with_credentials(url: &str, user: &str, password: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{scheme}://{user}:{password}@{host}{tail}")
}

/// The file of a SQLite tenant database. A relative directory is relative to the application.
fn sqlite_path(database: &str) -> Result<PathBuf> {
    sqlite_file(&config().database_server, &base_path(), database)
}

/// The directory of the application, which relative SQLite directories start from.
fn base_path() -> PathBuf {
    laravel::config()
        .section::<laravel::config::app::App>()
        .base_path
        .clone()
}

fn sqlite_file(server: &str, base: &Path, database: &str) -> Result<PathBuf> {
    let database = identifier(database)?;
    Ok(sqlite_directory(server, base).join(format!("{database}.sqlite")))
}

/// The directory in `server`, such as `storage/tenants` in `sqlite://storage/tenants`.
fn sqlite_directory(server: &str, base: &Path) -> PathBuf {
    let directory = server.split('?').next().unwrap_or_default();
    let directory = Path::new(directory.trim_start_matches("sqlite:").trim_start_matches("//"));
    if directory.is_absolute() {
        directory.to_path_buf()
    } else {
        base.join(directory)
    }
}

/// Checks the database (or schema) name of a new tenant. PostgreSQL reserves some schema names.
pub(crate) fn check_name(name: &str) -> Result<&str> {
    let name = identifier(name)?;
    let reserved = name == "public" || name == "information_schema" || name.starts_with("pg_");
    if reserved && Adapter::current()? == Adapter::PostgresSchemas {
        return Err(Error::Misconfigured(format!(
            "`{name}` is a schema name that PostgreSQL reserves"
        )));
    }
    Ok(name)
}

/// Database names are interpolated into DDL, always quoted, and into file names. So they may only
/// contain `[a-z0-9_-]`, and they may not start with `-`.
pub(crate) fn identifier(name: &str) -> Result<&str> {
    let valid = (1..=63).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-');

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
        for (url, adapter) in [
            ("postgres://localhost:5432", Adapter::Postgres),
            ("postgresql://user:secret@db.internal", Adapter::Postgres),
            ("mysql://root@localhost", Adapter::MySql),
            ("mariadb://root@localhost:3306", Adapter::MySql),
            ("sqlite://storage/tenants", Adapter::Sqlite),
            ("sqlite:///var/lib/tenants", Adapter::Sqlite),
        ] {
            assert_eq!(Adapter::for_url(url).unwrap(), adapter, "{url}");
        }
    }

    #[test]
    fn unknown_schemes_are_misconfigurations() {
        for url in [
            "",
            "localhost",
            "redis://localhost",
            "Postgres://localhost",
            "sqlserver://x",
            " postgres://x",
        ] {
            let error = Adapter::for_url(url).unwrap_err();
            assert!(matches!(error, Error::Misconfigured(_)), "{url}");
            assert!(error.to_string().contains(&format!("not `{url}`")), "{error}");
        }
    }

    #[test]
    fn database_names_are_limited_to_safe_identifiers() {
        for name in [
            "t",
            "tenant_acme",
            "tenant_0",
            "tenant_acme-prod",
            "a-",
            &"a".repeat(63),
        ] {
            assert_eq!(identifier(name).unwrap(), name);
        }
        let long = "a".repeat(64);
        for name in [
            "",
            "Tenant",
            "-tenant",
            "tenant acme",
            "tenant;drop",
            "tenant`x",
            "tenant\"x",
            "tenant'x",
            "../tenant",
            "tenant/x",
            "tenant.x",
            "tenant\0",
            "ténant",
            &long,
        ] {
            assert!(matches!(identifier(name), Err(Error::Misconfigured(_))), "{name:?}");
        }
    }

    #[test]
    fn the_database_goes_into_the_path_and_the_query_stays_last() {
        for (server, database, expected) in [
            ("postgres://u:p@h:5432", Some("db"), "postgres://u:p@h:5432/db"),
            ("postgres://u:p@h:5432/", Some("db"), "postgres://u:p@h:5432/db"),
            (
                "postgres://h?sslmode=require",
                Some("db"),
                "postgres://h/db?sslmode=require",
            ),
            (
                "postgres://h/?sslmode=require&x=1",
                Some("db"),
                "postgres://h/db?sslmode=require&x=1",
            ),
            (
                "mysql://root:secret@127.0.0.1:3306",
                None,
                "mysql://root:secret@127.0.0.1:3306",
            ),
            ("mysql://h/?ssl-mode=required", None, "mysql://h?ssl-mode=required"),
            ("mysql://h?", Some("db"), "mysql://h/db"),
        ] {
            assert_eq!(with_database(server, database), expected, "{server}");
        }
    }

    #[test]
    fn tenant_credentials_replace_the_server_credentials() {
        for (url, expected) in [
            (
                "postgres://admin:secret@db:5432/tenant_a",
                "postgres://u:p@db:5432/tenant_a",
            ),
            (
                "postgres://admin@db/tenant_a?sslmode=require",
                "postgres://u:p@db/tenant_a?sslmode=require",
            ),
            ("mysql://db:3306/tenant_a", "mysql://u:p@db:3306/tenant_a"),
            ("mysql://a@b:c@db/tenant_a", "mysql://u:p@db/tenant_a"),
            ("postgres://db", "postgres://u:p@db"),
        ] {
            assert_eq!(with_credentials(url, "u", "p"), expected, "{url}");
        }
    }

    #[test]
    fn sqlite_files_live_in_the_server_directory() {
        let base = Path::new("/srv/app");
        for (server, expected) in [
            ("sqlite://storage/tenants", "/srv/app/storage/tenants/tenant_a.sqlite"),
            ("sqlite://storage/tenants/", "/srv/app/storage/tenants/tenant_a.sqlite"),
            ("sqlite:storage/tenants", "/srv/app/storage/tenants/tenant_a.sqlite"),
            ("sqlite:///var/tenants", "/var/tenants/tenant_a.sqlite"),
            ("sqlite:///var/tenants?mode=rwc", "/var/tenants/tenant_a.sqlite"),
        ] {
            assert_eq!(
                sqlite_file(server, base, "tenant_a").unwrap(),
                PathBuf::from(expected),
                "{server}"
            );
        }
    }

    #[test]
    fn sqlite_files_never_leave_the_directory() {
        let base = Path::new("/srv/app");
        for name in ["../central", "a/../../etc", "/etc/passwd", "a.sqlite", ""] {
            assert!(sqlite_file("sqlite://storage", base, name).is_err(), "{name}");
        }
    }
}
