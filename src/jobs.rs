//! Tenant jobs carry their tenant as a typed field and run inside its scope:
//!
//! ```ignore
//! #[derive(Queueable)]
//! pub struct SyncPortal { pub tenant: TenantId }
//!
//! #[job]
//! impl SyncPortal {
//!     fn middleware(&self) -> impl IntoMiddleware {
//!         tenancy::jobs::scoped(self.tenant.clone())
//!     }
//!     async fn handle(self) -> laravel::Result<()> { /* runs as the tenant */ Ok(()) }
//! }
//! ```
//!
//! The field is explicit on purpose: the scope never depends on what happened to be active when
//! the job was dispatched.

use laravel::queue::{Next, middleware};

use crate::{Tenant, TenantId, run};

/// Runs the job as `tenant`. The job fails if the tenant does not exist or is not ready.
#[middleware]
pub async fn scoped(next: Next, tenant: TenantId) -> laravel::Result<()> {
    let tenant = Tenant::find_or_fail(&tenant).await?;

    run(&tenant, next.run()).await?
}
