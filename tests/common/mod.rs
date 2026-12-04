//! Test setup for every adapter. `TENANCY_TEST_DRIVER` selects the database:
//!
//! | Value | Server | Override the URL with |
//! |---|---|---|
//! | `sqlite` (default) | files in the Cargo target directory | — |
//! | `postgres` | `postgres://postgres@127.0.0.1:5432` | `TENANCY_TEST_POSTGRES` |
//! | `mysql` | `mysql://root:secret@127.0.0.1:33306` | `TENANCY_TEST_MYSQL` |

#![allow(dead_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use laravel::config::database::{ConnectionConfig, Database};
use laravel::db::{self, Driver, Migrations};
use laravel::foundation::ApplicationBuilder;
use laravel::testing::prelude::*;
use laravel_database::db::migrations::Migrator;
use tenancy::provision::{self, NewTenant};
use tenancy::{Domain, NO_TENANT, TenancyServiceProvider, Tenant, TenantId};

pub const CENTRAL_DATABASE: &str = "tenancy_test_central";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestDriver {
    Postgres,
    MySql,
    Sqlite,
}

pub fn driver() -> TestDriver {
    match std::env::var("TENANCY_TEST_DRIVER").as_deref() {
        Ok("postgres") => TestDriver::Postgres,
        Ok("mysql") => TestDriver::MySql,
        Ok("sqlite") | Err(_) => TestDriver::Sqlite,
        Ok(other) => panic!("unknown TENANCY_TEST_DRIVER `{other}`"),
    }
}

/// The directory for SQLite files. Each test process gets its own.
fn sqlite_directory() -> String {
    format!("{}/laravel-tenants/{}", env!("CARGO_TARGET_TMPDIR"), std::process::id())
}

/// `TENANCY_DATABASE_SERVER` for the selected driver.
pub fn server() -> String {
    match driver() {
        TestDriver::Postgres => {
            std::env::var("TENANCY_TEST_POSTGRES").unwrap_or_else(|_| "postgres://postgres@127.0.0.1:5432".to_owned())
        }
        TestDriver::MySql => {
            std::env::var("TENANCY_TEST_MYSQL").unwrap_or_else(|_| "mysql://root:secret@127.0.0.1:33306".to_owned())
        }
        TestDriver::Sqlite => format!("sqlite://{}", sqlite_directory()),
    }
}

fn central_url() -> String {
    match driver() {
        TestDriver::Postgres | TestDriver::MySql => format!("{}/{CENTRAL_DATABASE}", server()),
        TestDriver::Sqlite => {
            format!("sqlite://{}/{CENTRAL_DATABASE}.sqlite?mode=rwc", sqlite_directory())
        }
    }
}

/// A connection without a database, to create the central database.
fn maintenance_url() -> Option<String> {
    match driver() {
        TestDriver::Postgres => Some(format!("{}/postgres", server())),
        TestDriver::MySql => Some(server()),
        TestDriver::Sqlite => None,
    }
}

pub fn tenant_migrations() -> Migrations {
    laravel::db::migrations!("tests/tenant_migrations")
}

pub fn configure() -> ApplicationBuilder {
    if driver() == TestDriver::Sqlite {
        std::fs::create_dir_all(sqlite_directory()).unwrap();
    }

    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("TENANCY_DATABASE_SERVER", server()),
            ("TENANCY_DATABASE_PREFIX", "tenancy_test_".to_owned()),
            ("TENANCY_CENTRAL_DOMAINS", "central.test".to_owned()),
            ("TENANCY_RESOLVER_TTL_SECONDS", "0".to_owned()),
            ("DB_CACHE_CONNECTION", "central".to_owned()),
            ("DB_CACHE_LOCK_CONNECTION", "central".to_owned()),
            ("DB_QUEUE_CONNECTION", "central".to_owned()),
            ("DB_QUEUE_FAILED_CONNECTION", "central".to_owned()),
            ("SESSION_CONNECTION", "central".to_owned()),
        ])
        .with_config(|config, _| {
            let database = config.section_mut::<Database>();
            database.default = NO_TENANT.to_owned();
            database.add_connection("central", ConnectionConfig::new(central_url()));
            if let Some(url) = maintenance_url() {
                database.add_connection("maintenance", ConnectionConfig::new(url));
            }
        })
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider::new(tenant_migrations()));
        })
}

pub fn create() -> Application {
    configure().create()
}

/// Creates and migrates the central test database once per test process.
pub async fn setup_central() {
    static READY: tokio::sync::Mutex<bool> = tokio::sync::Mutex::const_new(false);
    let mut ready = READY.lock().await;
    if *ready {
        return;
    }

    match driver() {
        TestDriver::Postgres => {
            let maintenance = db::connection("maintenance").unwrap();
            let exists: Option<i32> = db::query!(
                maintenance,
                "SELECT 1 FROM pg_database WHERE datname = {CENTRAL_DATABASE}"
            )
            .scalar()
            .await
            .unwrap();
            if exists.is_none() {
                maintenance
                    .query(db::sqlx::AssertSqlSafe(format!(
                        "CREATE DATABASE \"{CENTRAL_DATABASE}\""
                    )))
                    .statement()
                    .await
                    .unwrap();
            }
        }
        TestDriver::MySql => {
            db::connection("maintenance")
                .unwrap()
                .query(db::sqlx::AssertSqlSafe(format!(
                    "CREATE DATABASE IF NOT EXISTS `{CENTRAL_DATABASE}`"
                )))
                .statement()
                .await
                .unwrap();
        }
        TestDriver::Sqlite => {}
    }

    let migrations = laravel::db::migrations!("database/migrations");
    let migrator = Migrator {
        connection: db::connection("central").unwrap(),
        migrations: &migrations,
    };
    migrator.migrate(|_| {}).await.unwrap();
    *ready = true;
}

/// A unique tenant id, so tests can run in parallel against one central database.
pub fn unique_id(label: &str) -> TenantId {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    TenantId::new(format!("{label}-{}-{nanos}-{n}", std::process::id())).unwrap()
}

/// Provisions a tenant with one domain, `<id>.test`.
pub async fn tenant(label: &str) -> Tenant {
    let id = unique_id(label);
    let domain = Domain::parse(&format!("{id}.test")).unwrap();
    provision::create(NewTenant::new(id, label).domain(domain))
        .await
        .unwrap()
}

pub async fn cleanup(tenants: impl IntoIterator<Item = Tenant>) {
    for tenant in tenants {
        provision::delete(tenant).await.unwrap();
    }
}

/// The name of the database that the default connection uses. For SQLite, the file name
/// without its extension.
pub async fn current_database() -> laravel::Result<String> {
    let connection = db::default_connection()?;
    let name: Option<String> = match connection.driver() {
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
