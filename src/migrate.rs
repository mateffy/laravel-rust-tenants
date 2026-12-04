//! Tenant migrations and running work across many tenants.

use std::collections::HashSet;
use std::future::Future;

use futures::StreamExt;
use laravel::db::{self, Migrations};
use laravel_database::db::migrations::Migrator;

use crate::{Result, Tenant, TenantId, pools, run};

/// The migration set every tenant database gets, registered by `TenancyServiceProvider`.
#[derive(Clone, Debug)]
pub struct TenantMigrations(pub Migrations);

/// Runs the pending tenant migrations on `tenant`'s database and returns how many ran.
pub async fn migrate(tenant: &Tenant) -> Result<usize> {
    let migrations = laravel::container::resolve::<TenantMigrations>().await?;
    // Held until the migrations finish, so the pool can't close under them.
    let lease = pools::lease(tenant)?;
    let connection = db::connection(lease.connection())?;
    let migrator = Migrator {
        connection,
        migrations: &migrations.0,
    };

    Ok(migrator
        .migrate(|name| tracing::info!(tenant = %tenant.id, migration = name, "migrating"))
        .await?)
}

/// Runs `work` once per tenant, each inside its own tenant scope, at most `concurrency` at a time.
/// `work` itself is called inside the scope too, so code before its first `.await` also runs as
/// the tenant. A failing tenant doesn't stop the others; every tenant's result is returned, in
/// input order.
pub async fn for_each_tenant<F, Fut, T>(tenants: Vec<Tenant>, concurrency: usize, work: F) -> Vec<(TenantId, Result<T>)>
where
    F: Fn(Tenant) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let work = &work;
    futures::stream::iter(tenants)
        .map(|tenant| async move {
            let result = match run(&tenant, async { work(tenant.clone()).await }).await {
                Ok(result) => result,
                Err(error) => Err(error),
            };
            (tenant.id, result)
        })
        .buffered(concurrency.max(1))
        .collect()
        .await
}

/// Migrates `tenants`, or every ready tenant when `tenants` is empty. A tenant listed twice is
/// migrated once: two migrators on one database would race.
pub async fn migrate_many(tenants: &[TenantId], concurrency: usize) -> Result<Vec<(TenantId, Result<usize>)>> {
    let mut selected = Vec::new();
    if tenants.is_empty() {
        selected = Tenant::all().await?;
    } else {
        let mut seen = HashSet::new();
        for id in tenants.iter().filter(|id| seen.insert(*id)) {
            selected.push(Tenant::find_or_fail(id).await?);
        }
    }
    selected.retain(|tenant| tenant.ensure_ready().is_ok());

    Ok(futures::stream::iter(selected)
        .map(|tenant| async move {
            let result = migrate(&tenant).await;
            (tenant.id, result)
        })
        .buffered(concurrency.max(1))
        .collect()
        .await)
}
