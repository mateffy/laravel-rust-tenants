use laravel::config::cache::{Cache, StoreConfig};
use laravel::config::database::Database;
use laravel::config::queue::{ConnectionConfig as QueueConnection, FailedJobs, Queue};
use laravel::config::session::{Driver as SessionDriver, Session};
use laravel::config::workflow::{StoreConfig as WorkflowStore, Workflow};
use laravel::config::{Config, Env};
use laravel::console::{Console, command};
use laravel::container::{Container, Registrar};
use laravel::db::Migrations;
use laravel::foundation::ServiceProvider;

use crate::migrate::{TenantMigrations, migrate_many};
use crate::provision::{self, NewTenant};
use crate::{Domain, NO_TENANT, TenancyConfig, Tenant, TenantId};

/// Registers tenancy. `tenant_migrations` is the set every tenant database is migrated with,
/// usually `laravel::db::migrations!("database/tenant_migrations")`.
#[derive(Debug)]
pub struct TenancyServiceProvider {
    tenant_migrations: Migrations,
}

impl TenancyServiceProvider {
    /// A provider that migrates each tenant database with `tenant_migrations`.
    pub fn new(tenant_migrations: Migrations) -> Self {
        Self { tenant_migrations }
    }
}

impl ServiceProvider for TenancyServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        let migrations = TenantMigrations(self.tenant_migrations.clone());
        app.singleton(move |_| {
            let migrations = migrations.clone();
            async move { Ok(migrations) }
        });
        app.migrations().add(laravel::db::migrations!("database/migrations"));
        app.discover(env!("CARGO_CRATE_NAME"));
    }

    fn boot(&self, app: &Container) -> impl Future<Output = laravel::Result<()>> + Send {
        let problems = misconfigurations(app.config());
        std::future::ready(if problems.is_empty() {
            Ok(())
        } else {
            Err(laravel::Error::msg(format!(
                "tenancy is misconfigured:\n- {}",
                problems.join("\n- ")
            )))
        })
    }
}

/// Everything that would let tenant data reach the wrong database.
pub(crate) fn misconfigurations(config: &Config) -> Vec<String> {
    let tenancy = config.section::<TenancyConfig>();
    let database = config.section::<Database>();
    let central = &tenancy.central_connection;
    let mut problems = Vec::new();

    if database.default != NO_TENANT {
        problems.push(format!(
            "the default database connection is `{}`; set it to `tenancy::NO_TENANT` so unscoped queries fail",
            database.default
        ));
    }
    if let Err(error) = crate::database::Adapter::for_url(&tenancy.database_server) {
        problems.push(error.to_string());
    }
    if !database.connections.contains_key(central) {
        problems.push(format!("the central connection `{central}` is not configured"));
    }

    let mut require = |what: &str, connection: Option<&String>| {
        if connection.is_none() {
            problems.push(format!(
                "{what} has no explicit database connection; it would follow the tenant scope"
            ));
        }
    };

    let session = config.section::<Session>();
    if matches!(session.driver, SessionDriver::Database) {
        require("the database session store", session.connection.as_ref());
    }
    for (name, store) in &config.section::<Cache>().stores {
        if let StoreConfig::Database(store) = store {
            require(&format!("the `{name}` cache store"), store.connection.as_ref());
            require(
                &format!("the `{name}` cache store's locks"),
                store.lock_connection.as_ref(),
            );
        }
    }
    for (name, store) in &config.section::<Workflow>().stores {
        if let WorkflowStore::Database(store) = store {
            require(&format!("the `{name}` workflow store"), store.connection.as_ref());
        }
    }
    let queue = config.section::<Queue>();
    for (name, connection) in &queue.connections {
        if let QueueConnection::Database(connection) = connection {
            require(
                &format!("the `{name}` queue connection"),
                connection.connection.as_ref(),
            );
        }
    }
    if let FailedJobs::Database(failed) = &queue.failed {
        require("the failed jobs table", failed.connection.as_ref());
    }

    problems
}

/// List every tenant with its status and domains.
#[command("tenants:list")]
pub(crate) async fn list_tenants(console: &mut Console) -> laravel::Result<()> {
    for tenant in Tenant::all().await? {
        let domains: Vec<String> = tenant.domains().await?.into_iter().map(String::from).collect();
        console.line(format!(
            "{} [{}] {} ({})",
            tenant.id,
            tenant.status,
            tenant.name,
            domains.join(", ")
        ));
    }
    Ok(())
}

/// Run the tenant migrations on the given tenants, or on every ready tenant.
#[command("tenants:migrate")]
pub(crate) async fn migrate_tenants(
    /// Only these tenants.
    #[arg(long = "tenant")]
    tenants: Vec<String>,
    /// How many tenants migrate at once.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    console: &mut Console,
) -> laravel::Result<()> {
    let ids = tenants.into_iter().map(TenantId::new).collect::<Result<Vec<_>, _>>()?;
    let mut failed = 0;

    for (id, result) in migrate_many(&ids, concurrency).await? {
        match result {
            Ok(0) => console.line(format!("{id}: nothing to migrate")),
            Ok(ran) => console.line(format!("{id}: {ran} migration(s) ran")),
            Err(error) => {
                failed += 1;
                console.error(format!("{id}: {error}"));
            }
        }
    }

    if failed > 0 {
        return Err(laravel::Error::msg(format!("{failed} tenant(s) failed to migrate")));
    }
    Ok(())
}

/// Create a tenant with its database and domains.
#[command("tenants:create")]
pub(crate) async fn create_tenant(
    /// The tenant id, such as `acme`.
    id: String,
    /// The tenant's display name.
    name: String,
    /// Its domains; the first one is the primary domain.
    #[arg(long = "domain")]
    domains: Vec<String>,
    console: &mut Console,
) -> laravel::Result<()> {
    let mut new = NewTenant::new(TenantId::new(id)?, name);
    for domain in domains {
        new = new.domain(Domain::parse(&domain)?);
    }

    let tenant = provision::create(new).await?;
    console.success(format!("Tenant `{}` is ready.", tenant.id));
    Ok(())
}
