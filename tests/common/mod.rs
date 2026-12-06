//! Test setup for every adapter. `TENANCY_TEST_DRIVER` selects the database:
//!
//! | Value | Server | Override the URL with |
//! |---|---|---|
//! | `sqlite` (default) | files in the Cargo target directory | — |
//! | `postgres` | `postgres://postgres@127.0.0.1:5432` | `TENANCY_TEST_POSTGRES` |
//! | `postgres-schemas` | the same server, with the tenant schemas in the central database | `TENANCY_TEST_POSTGRES` |
//! | `mysql` | `mysql://root:secret@127.0.0.1:33306` | `TENANCY_TEST_MYSQL` |

#![allow(dead_code, reason = "each test crate uses a different subset of these helpers")]

use std::sync::atomic::{AtomicU32, Ordering};

use laravel::config::database::{ConnectionConfig, Database};
use laravel::config::filesystems::{Filesystems, LocalDisk};
use laravel::db::{self, Driver, Migrations};
use laravel::foundation::ApplicationBuilder;
use laravel::testing::prelude::*;
use laravel_database::db::migrations::Migrator;
use tenancy::provision::{self, NewTenant};
use tenancy::{Domain, NO_TENANT, TenancyServiceProvider, Tenant, TenantId};

pub(crate) const CENTRAL_DATABASE: &str = "tenancy_test_central";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestDriver {
    Postgres,
    /// PostgreSQL with a schema for each tenant, in the central database.
    PostgresSchemas,
    MySql,
    Sqlite,
}

pub(crate) fn driver() -> TestDriver {
    match std::env::var("TENANCY_TEST_DRIVER").as_deref() {
        Ok("postgres") => TestDriver::Postgres,
        Ok("postgres-schemas") => TestDriver::PostgresSchemas,
        Ok("mysql") => TestDriver::MySql,
        Ok("sqlite") | Err(_) => TestDriver::Sqlite,
        Ok(other) => panic!("unknown TENANCY_TEST_DRIVER `{other}`"),
    }
}

/// The directory for SQLite files. Each test process gets its own.
pub(crate) fn sqlite_directory() -> String {
    format!("{}/laravel-tenants/{}", env!("CARGO_TARGET_TMPDIR"), std::process::id())
}

/// `TENANCY_DATABASE_SERVER` for the selected driver.
pub(crate) fn server() -> String {
    match driver() {
        TestDriver::Postgres => postgres_server(),
        TestDriver::PostgresSchemas => format!("{}/{CENTRAL_DATABASE}", postgres_server()),
        TestDriver::MySql => {
            std::env::var("TENANCY_TEST_MYSQL").unwrap_or_else(|_| "mysql://root:secret@127.0.0.1:33306".to_owned())
        }
        TestDriver::Sqlite => format!("sqlite://{}", sqlite_directory()),
    }
}

fn postgres_server() -> String {
    std::env::var("TENANCY_TEST_POSTGRES").unwrap_or_else(|_| "postgres://postgres@127.0.0.1:5432".to_owned())
}

fn central_url() -> String {
    match driver() {
        TestDriver::PostgresSchemas => server(),
        TestDriver::Postgres | TestDriver::MySql => format!("{}/{CENTRAL_DATABASE}", server()),
        TestDriver::Sqlite => {
            format!("sqlite://{}/{CENTRAL_DATABASE}.sqlite?mode=rwc", sqlite_directory())
        }
    }
}

/// A connection without a database, to create the central database.
fn maintenance_url() -> Option<String> {
    match driver() {
        TestDriver::Postgres | TestDriver::PostgresSchemas => Some(format!("{}/postgres", postgres_server())),
        TestDriver::MySql => Some(server()),
        TestDriver::Sqlite => None,
    }
}

laravel::db::migrations!(pub(crate) fn tenant_migrations = "tests/tenant_migrations");

// A tenant migration set whose second migration fails, so provisioning has to roll back.
laravel::db::migrations!(pub(crate) fn broken_migrations = "tests/broken_migrations");

laravel::db::migrations!(fn central_migrations = "database/migrations");

pub(crate) fn configure() -> ApplicationBuilder {
    configure_with_migrations(tenant_migrations())
}

/// The test application, with `migrations` as the tenant migrations.
pub(crate) fn configure_with_migrations(migrations: Migrations) -> ApplicationBuilder {
    if driver() == TestDriver::Sqlite {
        std::fs::create_dir_all(sqlite_directory()).unwrap();
    }

    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("TENANCY_DATABASE_SERVER", server()),
            (
                "TENANCY_POSTGRES_SCHEMAS",
                (driver() == TestDriver::PostgresSchemas).to_string(),
            ),
            ("TENANCY_DATABASE_PREFIX", "tenancy_test_".to_owned()),
            ("TENANCY_CENTRAL_DOMAINS", "central.test".to_owned()),
            ("TENANCY_RESOLVER_TTL_SECONDS", "0".to_owned()),
            ("DB_CACHE_CONNECTION", "central".to_owned()),
            ("DB_CACHE_LOCK_CONNECTION", "central".to_owned()),
            ("DB_QUEUE_CONNECTION", "central".to_owned()),
            ("DB_QUEUE_FAILED_CONNECTION", "central".to_owned()),
            ("SESSION_CONNECTION", "central".to_owned()),
            ("DB_WORKFLOW_CONNECTION", "central".to_owned()),
        ])
        .with_config(|config, _| {
            let database = config.section_mut::<Database>();
            NO_TENANT.clone_into(&mut database.default);
            let mut central = ConnectionConfig::new(central_url());
            if driver() == TestDriver::Sqlite {
                // Parallel tests share the central file. WAL lets reads run beside a write, and a
                // long busy timeout lets writes queue instead of failing on a slow CI runner.
                central = central
                    .initialize("PRAGMA journal_mode = WAL")
                    .initialize("PRAGMA busy_timeout = 30000");
            }
            database.add_connection("central", central);
            if let Some(url) = maintenance_url() {
                database.add_connection("maintenance", ConnectionConfig::new(url));
            }
            // Files go to the Cargo target directory, never into the crate.
            let filesystems = config.section_mut::<Filesystems>();
            filesystems.add_disk("local", LocalDisk::new(format!("{}/files", sqlite_directory())));
        })
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider::new(migrations));
        })
}

pub(crate) fn create() -> Application {
    configure().create()
}

/// Creates and migrates the central test database once per test process.
pub(crate) async fn setup_central() {
    static READY: tokio::sync::Mutex<bool> = tokio::sync::Mutex::const_new(false);
    let mut ready = READY.lock().await;
    if *ready {
        return;
    }

    // A fresh central database per test process, so the central migration runs every time.
    let fresh: &[String] = match driver() {
        TestDriver::Postgres | TestDriver::PostgresSchemas => &[
            format!("DROP DATABASE IF EXISTS \"{CENTRAL_DATABASE}\" WITH (FORCE)"),
            format!("CREATE DATABASE \"{CENTRAL_DATABASE}\""),
        ],
        TestDriver::MySql => &[
            format!("DROP DATABASE IF EXISTS `{CENTRAL_DATABASE}`"),
            format!("CREATE DATABASE `{CENTRAL_DATABASE}`"),
        ],
        TestDriver::Sqlite => &[],
    };
    for statement in fresh {
        let maintenance = db::connection("maintenance").unwrap();
        maintenance
            .query(db::sqlx::AssertSqlSafe(statement.clone()))
            .statement()
            .await
            .unwrap();
    }

    let migrations = central_migrations();
    let migrator = Migrator {
        connection: db::connection("central").unwrap(),
        migrations: &migrations,
    };
    migrator.migrate(|_| {}).await.unwrap();
    install_rejecting_triggers().await;
    *ready = true;
}

/// Makes the central database reject any tenant id or domain that starts with `reject-`, so
/// tests can make a registry write fail for a reason other than a unique index.
async fn install_rejecting_triggers() {
    let central = db::connection("central").unwrap();
    let statements: Vec<String> = match driver() {
        TestDriver::Sqlite => ["tenants", "tenant_domains"]
            .iter()
            .zip(["id", "domain"])
            .map(|(table, column)| {
                format!(
                    "CREATE TRIGGER IF NOT EXISTS reject_{table} BEFORE INSERT ON {table} \
                     WHEN NEW.{column} LIKE 'reject-%' BEGIN SELECT RAISE(ABORT, 'rejected by a test trigger'); END"
                )
            })
            .collect(),
        TestDriver::Postgres | TestDriver::PostgresSchemas => std::iter::once(
            "CREATE OR REPLACE FUNCTION tenancy_test_reject() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'rejected by a test trigger'; END $$"
                .to_owned(),
        )
        .chain(
            ["tenants", "tenant_domains"]
                .iter()
                .zip(["id", "domain"])
                .map(|(table, column)| {
                    format!(
                        "CREATE OR REPLACE TRIGGER reject_{table} BEFORE INSERT ON {table} FOR EACH ROW \
                 WHEN (NEW.{column} LIKE 'reject-%') EXECUTE FUNCTION tenancy_test_reject()"
                    )
                }),
        )
        .collect(),
        TestDriver::MySql => ["tenants", "tenant_domains"]
            .iter()
            .zip(["id", "domain"])
            .flat_map(|(table, column)| {
                [
                    format!("DROP TRIGGER IF EXISTS reject_{table}"),
                    format!(
                        "CREATE TRIGGER reject_{table} BEFORE INSERT ON {table} FOR EACH ROW \
                         BEGIN IF NEW.{column} LIKE 'reject-%' THEN \
                         SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'rejected by a test trigger'; END IF; END"
                    ),
                ]
            })
            .collect(),
    };
    for statement in statements {
        central
            .query(db::sqlx::AssertSqlSafe(statement))
            .unprepared()
            .await
            .unwrap();
    }
}

/// Runs SQL on the central connection, which can hold several statements.
pub(crate) async fn central_statement(sql: &str) {
    db::connection("central")
        .unwrap()
        .query(db::sqlx::AssertSqlSafe(sql.to_owned()))
        .unprepared()
        .await
        .unwrap();
}

/// A unique tenant id, so tests can run in parallel against one central database.
pub(crate) fn unique_id(label: &str) -> TenantId {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    TenantId::new(format!("{label}-{}-{nanos}-{n}", std::process::id())).unwrap()
}

/// Provisions a tenant with one domain, `<id>.test`.
pub(crate) async fn tenant(label: &str) -> Tenant {
    let id = unique_id(label);
    let domain = Domain::parse(&format!("{id}.test")).unwrap();
    provision::create(NewTenant::new(id, label).domain(domain))
        .await
        .unwrap()
}

pub(crate) async fn cleanup(tenants: impl IntoIterator<Item = Tenant>) {
    for tenant in tenants {
        provision::delete(tenant).await.unwrap();
    }
}

/// Provisions a tenant without domains.
pub(crate) async fn bare_tenant(label: &str) -> Tenant {
    provision::create(NewTenant::new(unique_id(label), label))
        .await
        .unwrap()
}

pub(crate) async fn insert_note(body: &str) -> laravel::Result<()> {
    db::table("notes").insert(db::values! { body: body }).await?;
    Ok(())
}

pub(crate) async fn note_count() -> laravel::Result<i64> {
    Ok(db::table("notes").count().await?.cast_signed())
}

pub(crate) async fn notes() -> laravel::Result<Vec<String>> {
    db::table("notes").order_by("id").pluck("body").await
}

/// Writes a row to the central `tenants` table directly, as a broken or tampered registry would.
pub(crate) async fn insert_tenant_row(id: &str, status: &str, database_name: &str) {
    db::table("tenants")
        .connection("central")
        .insert(db::values! {
            id: id,
            name: id,
            data: serde_json::json!({}),
            status: status,
            database_name: database_name,
            created_at: laravel::time::Timestamp::now(),
            updated_at: laravel::time::Timestamp::now(),
        })
        .await
        .unwrap();
}

pub(crate) async fn delete_tenant_row(id: &str) {
    use laravel::db::col;
    db::table("tenant_domains")
        .connection("central")
        .filter(col("tenant_id").eq(id))
        .delete()
        .await
        .unwrap();
    db::table("tenants")
        .connection("central")
        .filter(col("id").eq(id))
        .delete()
        .await
        .unwrap();
}

/// The name of the database that the default connection uses. For SQLite, the file name
/// without its extension. With a schema for each tenant, the schema.
pub(crate) async fn current_database() -> laravel::Result<String> {
    let connection = db::default_connection()?;
    let name: Option<String> = match connection.driver() {
        Driver::Postgres if driver() == TestDriver::PostgresSchemas => {
            connection.query("SELECT current_schema()::text").scalar().await?
        }
        Driver::Postgres => connection.query("SELECT current_database()").scalar().await?,
        Driver::MySql | Driver::MariaDb => connection.query("SELECT DATABASE()").scalar().await?,
        Driver::Sqlite => {
            let file: Option<String> = connection
                .query("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .scalar()
                .await?;
            file.and_then(|file| {
                std::path::Path::new(&file)
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
            })
        }
    };
    Ok(name.unwrap_or_default())
}
