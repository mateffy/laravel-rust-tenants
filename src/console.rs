//! Commands for each tenant.
//!
//! `tenants:run <command>` runs a command once for each ready tenant, in the same process, and
//! adds `--tenant <id>` to it. A tenant command takes that option and runs its work with
//! [`run_for`]:
//!
//! ```ignore
//! /// Send the reports of one tenant.
//! #[command("reports:send")]
//! pub async fn send_reports(#[arg(long)] tenant: String, console: &mut Console) -> laravel::Result<()> {
//!     let sent = tenancy::console::run_for(&tenant, reports::send_due()).await??;
//!     console.success(format!("{sent} report(s) sent"));
//!     Ok(())
//! }
//! ```
//!
//! [`each_tenant`] schedules such a command for every tenant.

use std::future::Future;

use laravel::schedule::{Schedule, Task};

use crate::{Result, Tenant, TenantId, run};

/// Runs `work` as the tenant with the id `tenant`, such as the `--tenant` option of a command.
pub async fn run_for<F: Future>(tenant: &str, work: F) -> Result<F::Output> {
    let tenant = Tenant::find_or_fail(&TenantId::new(tenant)?).await?;
    run(&tenant, work).await
}

/// Schedules `command` once for each ready tenant, as `tenants:run <command>`. Chain the
/// frequency: `tenancy::console::each_tenant(schedule, "reports:send").daily()`.
pub fn each_tenant<'a>(schedule: &'a mut Schedule, command: &str) -> &'a mut Task {
    schedule.command(format!("tenants:run {command}"))
}
