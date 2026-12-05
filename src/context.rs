use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};

use laravel::db;

use crate::{Domain, Error, NO_TENANT, Result, Tenant, TenantId, pools};

tokio::task_local! {
    static CURRENT: Option<Arc<TenantContext>>;
}

/// The context of each entered tenant, by connection name. The framework copies the default
/// connection into the tasks it spawns (`laravel::task::spawn`, `spawn_blocking`), but not this
/// crate's task-local. This map lets the tenant follow its connection there.
static BY_CONNECTION: LazyLock<Mutex<HashMap<String, Arc<TenantContext>>>> = LazyLock::new(Default::default);

/// How a request named its tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    /// The host of the request is a domain of the tenant.
    Domain(Domain),
    /// The path of the request starts with the tenant prefix and the tenant id, on this central
    /// domain.
    Path(Domain),
}

/// The tenant a scope runs for. Immutable: entering another tenant creates a new, nested scope.
#[derive(Debug)]
pub struct TenantContext {
    tenant: Tenant,
    connection: String,
    entry: Option<Entry>,
    /// Keeps the pool open while the scope, or a task spawned with `tenancy::spawn`, runs.
    _lease: Option<pools::Lease>,
}

impl TenantContext {
    /// The tenant, as the registry held it when the scope started.
    pub fn tenant(&self) -> &Tenant {
        &self.tenant
    }

    /// The id of the tenant.
    pub fn id(&self) -> &TenantId {
        &self.tenant.id
    }

    /// The name of this tenant's database connection.
    pub fn connection(&self) -> &str {
        &self.connection
    }

    /// The tenant domain the current request arrived on, if the scope was entered by host
    /// identification. `None` for path identification, where the host is a central domain.
    pub fn domain(&self) -> Option<&Domain> {
        match &self.entry {
            Some(Entry::Domain(domain)) => Some(domain),
            _ => None,
        }
    }

    /// How the current request named the tenant, if the scope was entered by identification.
    pub(crate) fn entry(&self) -> Option<&Entry> {
        self.entry.as_ref()
    }
}

/// The active tenant, or `Error::NoTenant` outside a tenant scope and inside `central`.
pub fn current() -> Result<Arc<TenantContext>> {
    try_current().ok_or(Error::NoTenant)
}

/// The active tenant, or `None`. Inside `run`, `central`, or a request scope, that scope decides.
/// Elsewhere the default database connection decides, so the tenant and the database never
/// disagree.
pub fn try_current() -> Option<Arc<TenantContext>> {
    CURRENT.try_with(Clone::clone).unwrap_or_else(|_| by_connection())
}

fn by_connection() -> Option<Arc<TenantContext>> {
    laravel::context::Context::current()?;
    let name = db::manager().default_connection_name();
    BY_CONNECTION.lock().expect("tenant contexts").get(&name).cloned()
}

/// Forgets the tenant of a connection that is removed.
pub(crate) fn forget(connection: &str) {
    BY_CONNECTION.lock().expect("tenant contexts").remove(connection);
}

/// Runs `future` as `tenant`: tenant helpers see it, and every query on the default connection,
/// including models, goes to the tenant's database. The scope ends with the future, also when it
/// fails, panics, or is dropped.
pub async fn run<F: Future>(tenant: &Tenant, future: F) -> Result<F::Output> {
    let context = enter(tenant, None)?;

    Ok(scope(Some(context), future).await)
}

/// Runs `future` with no tenant. Tenant helpers and unqualified queries fail inside it; use the
/// central connection by name. The surrounding tenant scope, its connection and any open
/// transaction are untouched and come back when `future` finishes.
pub async fn central<F: Future>(future: F) -> F::Output {
    scope(None, future).await
}

/// Spawns `future` as a task that keeps both the application context and the tenant scope.
/// Plain `tokio::spawn` loses the tenant, so tenant code must use this.
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let tenant = try_current();
    laravel::task::spawn(scope(tenant, future))
}

pub(crate) fn enter(tenant: &Tenant, entry: Option<Entry>) -> Result<Arc<TenantContext>> {
    tenant.ensure_ready()?;
    let lease = pools::lease(tenant)?;
    let connection = lease.connection().to_owned();
    let context = |entry, lease| {
        Arc::new(TenantContext {
            tenant: tenant.clone(),
            connection: connection.clone(),
            entry,
            _lease: lease,
        })
    };
    // Framework spawns find the tenant here. They hold no lease, so their pool can close.
    BY_CONNECTION
        .lock()
        .expect("tenant contexts")
        .insert(connection.clone(), context(None, None));

    Ok(context(entry, Some(lease)))
}

pub(crate) fn scope<F: Future>(context: Option<Arc<TenantContext>>, future: F) -> impl Future<Output = F::Output> {
    let connection = context
        .as_ref()
        .map_or_else(|| NO_TENANT.to_owned(), |context| context.connection.clone());

    // Boxed so nesting scopes (tenant → central → tenant) keeps stack frames small.
    Box::pin(CURRENT.scope(context, db::using_connection(connection, future)))
}
