//! Custom domains for [laravel-tenants](https://docs.rs/laravel-tenants): a tenant proves that it
//! owns a domain with a DNS TXT record, and only then does the domain identify the tenant.
//!
//! ```ignore
//! let claim = tenancy_domains::claim(&tenant, &Domain::parse("app.acme.com")?).await?;
//!
//! // Show the tenant the record to set:
//! claim.record_name();  // _laravel-tenants.app.acme.com
//! claim.record_value(); // laravel-tenants-verify=…
//! ```
//!
//! A scheduled task looks up the record of each claim. When it finds the record, it adds the
//! domain to the tenant with `Tenant::add_domain`. It checks verified domains again each day, and
//! removes a domain whose record stays away for the grace period. Start with
//! [`DomainsServiceProvider`], [`claim`], and [`Claim`].

mod claim;
mod config;
mod dns;
pub mod events;

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;

pub use claim::{Claim, ClaimStatus, check_due, claim};
pub use config::DomainsConfig;

laravel::db::migrations!(fn migrations = "database/migrations");

/// Registers the `tenant_domain_claims` table and the check that runs every minute. Register it
/// after `TenancyServiceProvider`.
#[derive(Debug, Default)]
pub struct DomainsServiceProvider;

impl ServiceProvider for DomainsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.migrations().add(migrations());
        app.schedule()
            .call(check_due_claims)
            .name("tenancy-domains:check")
            .every_minute();
    }

    fn boot(&self, app: &Container) -> impl Future<Output = laravel::Result<()>> + Send {
        let config = app.config().section::<DomainsConfig>();
        let problems: Vec<String> = config
            .nameservers
            .iter()
            .filter(|server| dns::nameserver(server).is_none())
            .map(|server| format!("`{server}` in TENANCY_DOMAINS_NAMESERVERS is not an IP address"))
            .collect();

        std::future::ready(if problems.is_empty() {
            Ok(())
        } else {
            Err(laravel::Error::msg(format!(
                "tenancy-domains is misconfigured:\n- {}",
                problems.join("\n- ")
            )))
        })
    }
}

async fn check_due_claims() -> laravel::Result<()> {
    check_due().await?;
    Ok(())
}
