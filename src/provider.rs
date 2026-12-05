use laravel::config::cache::{Cache, StoreConfig};
use laravel::config::database::Database;
use laravel::config::filesystems::Filesystems;
use laravel::config::queue::{ConnectionConfig as QueueConnection, FailedJobs, Queue};
use laravel::config::session::{Driver as SessionDriver, Session};
use laravel::config::workflow::{StoreConfig as WorkflowStore, Workflow};
use laravel::config::{Config, Env};
use laravel::console::{Console, command};
use laravel::container::{Container, Registrar};
use laravel::db::Migrations;
use laravel::foundation::ServiceProvider;
use laravel_console::console::{ConsoleInternals, escape_markup};

use crate::database::Adapter;
use crate::migrate::{TenantMigrations, migrate_many};
use crate::provision::{self, NewTenant};
use crate::{Domain, NO_TENANT, TenancyConfig, Tenant, TenantId, TenantStatus};

// The central tables: `tenants`, `tenant_domains`, and `tenant_token_uses`.
laravel::db::migrations!(fn central_migrations = "database/migrations");

/// Registers tenancy. `tenant_migrations` is the set every tenant database is migrated with,
/// usually declared with `laravel::db::migrations!(fn tenant_migrations = "database/tenant_migrations")`.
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
        app.migrations().add(central_migrations());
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
    if let Err(error) = Adapter::for_url(&tenancy.database_server) {
        problems.push(error.to_string());
    }
    if let Some(problem) = path_prefix_problem(&tenancy.path_prefix) {
        problems.push(problem);
    }
    let filesystems = config.section::<Filesystems>();
    if !filesystems.disks.contains_key(&tenancy.disk) {
        problems.push(format!(
            "the tenant disk `{}` (TENANCY_DISK) is not configured",
            tenancy.disk
        ));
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

/// Why `prefix` can't start tenant paths. A prefix must not end in a character of a tenant id:
/// with `/t`, the central page `/terms` would be the path of tenant `erms`.
fn path_prefix_problem(prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return None;
    }
    let last = prefix.chars().last().unwrap_or('/');
    let valid = prefix.starts_with('/')
        && prefix.len() > 1
        && !last.is_ascii_alphanumeric()
        && last != '-'
        && !prefix.contains(['?', '#', '%', '\\', ' '])
        && !prefix.chars().any(char::is_control)
        && !prefix.starts_with(crate::middleware::PATH_ROUTES);
    (!valid).then(|| {
        format!(
            "TENANCY_PATH_PREFIX `{prefix}` must start with `/`, end in a character that no tenant id has (such as `/` or `@`), and hold no `?`, `#`, `%`, `\\`, or spaces"
        )
    })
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

/// Run a command once for each ready tenant, with `--tenant <id>` added.
#[command("tenants:run")]
pub(crate) async fn run_for_tenants(
    /// Only these tenants.
    #[arg(long = "tenant")]
    tenants: Vec<String>,
    /// The command and its arguments, such as `reports:send --force`.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
    console: &mut Console,
) -> laravel::Result<()> {
    let invoke = laravel_console::console::Invoke::current();
    let mut failed = 0;
    for tenant in selected(tenants).await? {
        if tenant.status != TenantStatus::Ready {
            continue;
        }
        console.line(format!("{}:", tenant.id));
        let mut arguments: Vec<std::ffi::OsString> = vec!["--no-interaction".into()];
        arguments.extend(command.iter().map(Into::into));
        arguments.extend(["--tenant".into(), tenant.id.to_string().into()]);
        // Each run gets a console of its own, as the scheduler's do: the running command holds
        // this one.
        let mut output = Console::captured();
        let code = (invoke.0)(arguments, &mut output).await;
        let (stdout, stderr) = output.into_output();
        for line in stdout.lines() {
            console.line(escape_markup(line));
        }
        for line in stderr.lines() {
            console.error(escape_markup(line));
        }
        if code != 0 {
            failed += 1;
            console.error(format!("{}: exit code {code}", tenant.id));
        }
    }
    if failed > 0 {
        return Err(laravel::Error::msg(format!("{failed} tenant(s) failed")));
    }
    Ok(())
}

/// The tenants with these ids, or every tenant.
async fn selected(ids: Vec<String>) -> laravel::Result<Vec<Tenant>> {
    if ids.is_empty() {
        return Ok(Tenant::all().await?);
    }
    let mut selected = Vec::new();
    for id in ids {
        selected.push(Tenant::find_or_fail(&TenantId::new(id)?).await?);
    }
    Ok(selected)
}

/// Give tenants their own database user (PostgreSQL and MySQL).
#[command("tenants:isolate")]
pub(crate) async fn isolate_tenants(
    /// Only these tenants.
    #[arg(long = "tenant")]
    tenants: Vec<String>,
    console: &mut Console,
) -> laravel::Result<()> {
    if Adapter::current()? == Adapter::Sqlite {
        console.line("SQLite has no database users. Nothing to do.");
        return Ok(());
    }
    for mut tenant in selected(tenants).await? {
        if tenant.status != TenantStatus::Ready {
            console.line(format!("{}: not ready, skipped", tenant.id));
        } else if tenant.database_user().is_some() {
            console.line(format!("{}: already has its own user", tenant.id));
        } else {
            crate::database::isolate(&mut tenant).await?;
            console.line(format!("{}: now uses its own user", tenant.id));
        }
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
