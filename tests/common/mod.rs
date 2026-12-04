#![allow(dead_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use laravel::config::database::{ConnectionConfig, Database};
use laravel::db::{self, Migrations};
use laravel::foundation::ApplicationBuilder;
use laravel::testing::prelude::*;
use laravel_database::db::migrations::Migrator;
use tenancy::provision::{self, NewTenant};
use tenancy::{Domain, NO_TENANT, TenancyServiceProvider, Tenant, TenantId};

pub const CENTRAL_DATABASE: &str = "tenancy_test_central";

pub fn server() -> String {
    std::env::var("TENANCY_TEST_SERVER").unwrap_or_else(|_| "postgres://postgres@127.0.0.1:5432".to_owned())
}

pub fn tenant_migrations() -> Migrations {
    laravel::db::migrations!("tests/tenant_migrations")
}

pub fn configure() -> ApplicationBuilder {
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
            database.add_connection(
                "central",
                ConnectionConfig::new(format!("{}/{CENTRAL_DATABASE}", server())),
            );
            database.add_connection("maintenance", ConnectionConfig::new(format!("{}/postgres", server())));
        })
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider::new(tenant_migrations()));
        })
}

pub fn create() -> Application {
    configure().create()
}

/// Creates and migrates the central test database once; concurrent tests wait on an advisory lock.
pub async fn setup_central() {
    let maintenance = db::connection_for::<laravel::db::sqlx::Postgres>("maintenance").unwrap();
    let mut lock = maintenance.acquire().await.unwrap();
    laravel::db::sqlx::query("SELECT pg_advisory_lock(424242)")
        .execute(&mut *lock)
        .await
        .unwrap();

    let exists: Option<i32> = maintenance
        .query("SELECT 1 FROM pg_database WHERE datname = $1")
        .bind(CENTRAL_DATABASE)
        .scalar()
        .await
        .unwrap();
    if exists.is_none() {
        maintenance
            .query(laravel::db::sqlx::AssertSqlSafe(format!(
                "CREATE DATABASE \"{CENTRAL_DATABASE}\""
            )))
            .statement()
            .await
            .unwrap();
    }

    let migrations = laravel::db::migrations!("database/migrations");
    let migrator = Migrator {
        connection: db::connection("central").unwrap(),
        migrations: &migrations,
    };
    migrator.migrate(|_| {}).await.unwrap();

    laravel::db::sqlx::query("SELECT pg_advisory_unlock(424242)")
        .execute(&mut *lock)
        .await
        .unwrap();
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

/// The database the default connection currently points at.
pub async fn current_database() -> laravel::Result<String> {
    let name: Option<String> = db::default_connection()?
        .query("SELECT current_database()")
        .scalar()
        .await?;
    Ok(name.unwrap_or_default())
}
