//! Test setup, like the one of laravel-tenants. `TENANCY_TEST_DRIVER` selects the database:
//! `sqlite` (default), `postgres` (`TENANCY_TEST_POSTGRES`), or `mysql` (`TENANCY_TEST_MYSQL`).
//! DNS lookups go to the server in `dns`.

#![allow(dead_code, reason = "each test crate uses a different subset of these helpers")]

pub(crate) mod dns;

use std::sync::atomic::{AtomicU32, Ordering};

use laravel::config::database::{ConnectionConfig, Database};
use laravel::config::filesystems::{Filesystems, LocalDisk};
use laravel::db;
use laravel::foundation::ApplicationBuilder;
use laravel::testing::prelude::*;
use tenancy::provision::{self, NewTenant};
use tenancy::{Domain, NO_TENANT, TenancyServiceProvider, Tenant, TenantId};
use tenancy_domains::DomainsServiceProvider;

const CENTRAL_DATABASE: &str = "tenancy_domains_test_central";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestDriver {
    Postgres,
    /// PostgreSQL with a schema for each tenant, in the central database.
    PostgresSchemas,
    MySql,
    Sqlite,
}

fn driver() -> TestDriver {
    match std::env::var("TENANCY_TEST_DRIVER").as_deref() {
        Ok("postgres") => TestDriver::Postgres,
        Ok("postgres-schemas") => TestDriver::PostgresSchemas,
        Ok("mysql") => TestDriver::MySql,
        Ok("sqlite") | Err(_) => TestDriver::Sqlite,
        Ok(other) => panic!("unknown TENANCY_TEST_DRIVER `{other}`"),
    }
}

fn sqlite_directory() -> String {
    format!(
        "{}/laravel-tenants-domains/{}",
        env!("CARGO_TARGET_TMPDIR"),
        std::process::id()
    )
}

fn server() -> String {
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
        TestDriver::Sqlite => format!("sqlite://{}/{CENTRAL_DATABASE}.sqlite?mode=rwc", sqlite_directory()),
    }
}

laravel::db::migrations!(fn tenant_migrations = "tests/tenant_migrations");

pub(crate) fn configure() -> ApplicationBuilder {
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
            ("TENANCY_DATABASE_PREFIX", "tenancy_domains_test_".to_owned()),
            ("TENANCY_CENTRAL_DOMAINS", "central.test".to_owned()),
            ("TENANCY_RESOLVER_TTL_SECONDS", "0".to_owned()),
            ("TENANCY_DOMAINS_NAMESERVERS", dns::address()),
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
                central = central
                    .initialize("PRAGMA journal_mode = WAL")
                    .initialize("PRAGMA busy_timeout = 30000");
            }
            database.add_connection("central", central);
            match driver() {
                TestDriver::Postgres | TestDriver::PostgresSchemas => {
                    database.add_connection(
                        "maintenance",
                        ConnectionConfig::new(format!("{}/postgres", postgres_server())),
                    );
                }
                TestDriver::MySql => {
                    database.add_connection("maintenance", ConnectionConfig::new(server()));
                }
                TestDriver::Sqlite => {}
            }
            let filesystems = config.section_mut::<Filesystems>();
            filesystems.add_disk("local", LocalDisk::new(format!("{}/files", sqlite_directory())));
        })
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider::new(tenant_migrations()));
            providers.add(DomainsServiceProvider);
        })
}

pub(crate) fn create() -> Application {
    configure().create()
}

/// Creates and migrates the central test database once per test process.
pub(crate) async fn setup_central(app: &Application) {
    static READY: tokio::sync::Mutex<bool> = tokio::sync::Mutex::const_new(false);
    let mut ready = READY.lock().await;
    if *ready {
        return;
    }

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
        db::connection("maintenance")
            .unwrap()
            .query(db::sqlx::AssertSqlSafe(statement.clone()))
            .statement()
            .await
            .unwrap();
    }

    app.command("migrate --database=central --force")
        .await
        .assert_successful();
    *ready = true;
}

/// A tenant without domains, with a unique id so tests can run in parallel.
pub(crate) async fn tenant(app: &Application, label: &str) -> Tenant {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    setup_central(app).await;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let id = TenantId::new(format!("{label}-{}-{n}", std::process::id())).unwrap();
    provision::create(NewTenant::new(id, label)).await.unwrap()
}

/// A domain no other test uses, under `.test`.
pub(crate) fn domain(tenant: &Tenant) -> Domain {
    Domain::parse(&format!("app.{}.test", tenant.id)).unwrap()
}

/// Sets the TXT record that verifies `claim`.
pub(crate) fn publish(claim: &tenancy_domains::Claim) {
    dns::set(&claim.record_name(), dns::Answer::Txt(vec![claim.record_value()]));
}

pub(crate) async fn cleanup(tenant: Tenant) {
    provision::delete(tenant).await.unwrap();
}
