//! Creating and deleting tenants.
//!
//! Creation is a small state machine: `pending` → database created → migrated → domains added →
//! `ready`. When a step fails, the tenant is marked `failed`, and the domains and database this
//! call added are removed, so a retry starts clean. A retry moves the `failed` tenant back to
//! `pending`, and only one concurrent retry can do that. A database that existed before is never
//! dropped.

use serde_json::Value;

use crate::registry::TenantStatus;
use crate::{Domain, Error, Result, Tenant, TenantId, database, migrate, storage};

/// The input of [`create`].
#[derive(Debug)]
pub struct NewTenant {
    /// The id of the new tenant. It also gives the database name.
    pub id: TenantId,
    /// The display name.
    pub name: String,
    /// The domains. The first one becomes the primary domain.
    pub domains: Vec<Domain>,
    /// Application data, stored as JSON. Tenancy does not read it.
    pub data: Value,
    /// Create the database as a copy of this tenant's instead of migrating an empty one.
    pub copy_of: Option<Tenant>,
}

impl NewTenant {
    /// A new tenant with no domains, empty data, and an empty database.
    pub fn new(id: TenantId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            domains: Vec::new(),
            data: Value::Object(serde_json::Map::default()),
            copy_of: None,
        }
    }

    /// Adds a domain.
    #[must_use]
    pub fn domain(mut self, domain: Domain) -> Self {
        self.domains.push(domain);
        self
    }
}

/// Creates the tenant, its database, and its domains, and returns the `ready` tenant. A tenant
/// whose earlier creation failed is created again, with the new name and data.
pub async fn create(new: NewTenant) -> Result<Tenant> {
    // Insert first: of concurrent creates, the registry's primary key lets exactly one win. A
    // tenant that exists can only be claimed again if its creation failed.
    let mut tenant = match Tenant::insert(&new.id, &new.name, &new.data).await {
        Err(Error::TenantExists(_)) => Tenant::claim_retry(&new.id, &new.name, &new.data).await?,
        inserted => inserted?,
    };

    if let Err(error) = provision(&mut tenant, &new).await {
        tracing::error!(tenant = %tenant.id, %error, "provisioning failed");
        tenant.set_status(TenantStatus::Failed).await?;
        return Err(error);
    }

    tenant.set_status(TenantStatus::Ready).await?;
    Ok(tenant)
}

async fn provision(tenant: &mut Tenant, new: &NewTenant) -> Result<()> {
    if database::exists(tenant).await? {
        return Err(Error::Misconfigured(format!(
            "database `{}` already exists; refusing to adopt it",
            tenant.database_name()
        )));
    }

    let result = async {
        match &new.copy_of {
            Some(source) => database::create_from(tenant, source).await?,
            None => database::create(tenant).await?,
        }
        if crate::registry::config().database_users {
            database::isolate(tenant).await?;
        }
        if let Some(source) = &new.copy_of {
            storage::disk_of(&source.id)?
                .copy_all_to(&storage::disk_of(&tenant.id)?)
                .await?;
        }
        migrate::migrate(tenant).await?;
        // Still `pending`, so a request on these domains gets 503 until the tenant is ready.
        for domain in &new.domains {
            tenant.add_domain(domain).await?;
        }
        Ok(())
    }
    .await;

    if result.is_err() {
        // Only this tenant's rows match, so a domain another tenant owns stays with it.
        for domain in &new.domains {
            tenant.remove_domain(domain).await?;
        }
        // The check above proved the database didn't exist, and database names are unique in the
        // registry, so whatever this call left under the name is its own. The same holds for the
        // tenant's directory: only a tenant with this id writes there.
        database::drop(tenant).await?;
        storage::disk_of(&tenant.id)?.delete_all().await?;
    }
    result
}

/// Deletes the tenant's database and its registry entry. A `failed` tenant owns no database:
/// either its own was dropped, or the database existed before and belongs to someone else. So
/// only its registry entry is deleted.
///
/// The registry decides, not `tenant`, which may be stale: a retry may have given a `failed`
/// value a database since, and a deleted tenant's database name may belong to another tenant now
/// (`a-b` and `a_b` share one). A tenant that is no longer in the registry is not touched.
pub async fn delete(tenant: Tenant) -> Result<()> {
    let Some(current) = Tenant::find(&tenant.id).await? else {
        return Ok(());
    };
    // A later tenant with the same id is a different tenant.
    if !current.is_same_entry(&tenant) {
        return Ok(());
    }
    let tenant = current;
    if tenant.status != TenantStatus::Failed {
        database::drop(&tenant).await?;
        storage::disk_of(&tenant.id)?.delete_all().await?;
    }
    tenant.delete_record().await
}
