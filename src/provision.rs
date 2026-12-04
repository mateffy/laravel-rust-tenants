//! Creating and deleting tenants.
//!
//! Creation is a small state machine: `pending` → database created → migrated → `ready`. When a
//! step fails, the database is dropped and the tenant marked `failed`, so a retry starts clean.

use serde_json::Value;

use crate::registry::TenantStatus;
use crate::{Domain, Error, Result, Tenant, TenantId, database, migrate};

pub struct NewTenant {
    pub id: TenantId,
    pub name: String,
    pub domains: Vec<Domain>,
    pub data: Value,
    /// Create the database as a copy of this tenant's instead of migrating an empty one.
    pub copy_of: Option<Tenant>,
}

impl NewTenant {
    pub fn new(id: TenantId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            domains: Vec::new(),
            data: Value::Object(Default::default()),
            copy_of: None,
        }
    }

    #[must_use]
    pub fn domain(mut self, domain: Domain) -> Self {
        self.domains.push(domain);
        self
    }
}

pub async fn create(new: NewTenant) -> Result<Tenant> {
    let mut tenant = match Tenant::find(&new.id).await? {
        Some(existing) if existing.status == TenantStatus::Failed => existing,
        Some(_) => return Err(Error::TenantExists(new.id)),
        None => Tenant::insert(&new.id, &new.name, &new.data, None).await?,
    };

    if let Err(error) = provision(&tenant, &new).await {
        tracing::error!(tenant = %tenant.id, %error, "provisioning failed, rolling back");
        database::drop(&tenant).await?;
        tenant.set_status(TenantStatus::Failed).await?;
        return Err(error);
    }

    tenant.set_status(TenantStatus::Ready).await?;
    for domain in &new.domains {
        tenant.add_domain(domain).await?;
    }
    Ok(tenant)
}

async fn provision(tenant: &Tenant, new: &NewTenant) -> Result<()> {
    if database::exists(tenant).await? {
        return Err(Error::Misconfigured(format!(
            "database `{}` already exists; refusing to adopt it",
            tenant.database_name()
        )));
    }

    match &new.copy_of {
        Some(source) => database::create_from(tenant, source).await?,
        None => database::create(tenant).await?,
    }
    migrate::migrate(tenant).await?;
    Ok(())
}

/// Deletes the tenant's database and its registry entry.
pub async fn delete(tenant: Tenant) -> Result<()> {
    database::drop(&tenant).await?;
    tenant.delete_record().await
}
