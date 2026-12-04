//! The central `tenants` and `tenant_domains` tables.

use std::fmt;

use laravel::db::{self, AnyConnection, col, values};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Domain, Error, Result, TenancyConfig, TenantId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Where a tenant is in its life cycle.
pub enum TenantStatus {
    /// Created in the registry; its database isn't provisioned yet.
    Pending,
    /// Provisioned. Only a ready tenant can be entered.
    Ready,
    /// Provisioning failed and was rolled back. `provision::create` may retry it.
    Failed,
}

impl TenantStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }

    fn parse(status: &str) -> Self {
        match status {
            "ready" => Self::Ready,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

impl fmt::Display for TenantStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A tenant, as the central registry stores it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tenant {
    /// The id, which also gives the database name.
    pub id: TenantId,
    /// The display name.
    pub name: String,
    /// Application data; tenancy doesn't read it.
    pub data: Value,
    /// The status in the life cycle.
    pub status: TenantStatus,
    /// Stored when the tenant is created, so a later `TENANCY_DATABASE_PREFIX` change doesn't move
    /// it, and the unique index stops two tenants from sharing one database.
    database_name: String,
}

#[derive(db::FromRow)]
struct TenantRow {
    id: String,
    name: String,
    data: Value,
    status: String,
    database_name: String,
}

const COLUMNS: [&str; 5] = ["id", "name", "data", "status", "database_name"];

/// The central connection, by name. Central code uses this instead of the default connection.
pub fn central() -> Result<AnyConnection> {
    Ok(db::connection(&config().central_connection)?)
}

pub(crate) fn config() -> TenancyConfig {
    laravel::config().section::<TenancyConfig>().clone()
}

/// The database name a new tenant gets: the prefix and the id, with `-` changed to `_`.
fn database_name_for(id: &TenantId) -> String {
    format!("{}{id}", config().database_prefix).replace('-', "_")
}

/// Whether `domain` is one of `TENANCY_CENTRAL_DOMAINS`.
pub(crate) fn is_central(domain: &Domain) -> bool {
    config()
        .central_domains
        .iter()
        .filter_map(|central| Domain::parse(central).ok())
        .any(|central| &central == domain)
}

fn tenants() -> db::Builder {
    db::table("tenants").connection(config().central_connection)
}

fn domains() -> db::Builder {
    db::table("tenant_domains").connection(config().central_connection)
}

impl Tenant {
    /// The tenant with this id, or `None`.
    pub async fn find(id: &TenantId) -> Result<Option<Self>> {
        let row: Option<TenantRow> = tenants()
            .select(COLUMNS)
            .filter(col("id").eq(id.as_str()))
            .first()
            .await?;

        row.map(Self::from_row).transpose()
    }

    /// The tenant with this id, or `Err(UnknownTenant)`.
    pub async fn find_or_fail(id: &TenantId) -> Result<Self> {
        Self::find(id).await?.ok_or_else(|| Error::UnknownTenant(id.clone()))
    }

    /// Every tenant, ordered by id.
    pub async fn all() -> Result<Vec<Self>> {
        let rows: Vec<TenantRow> = tenants().select(COLUMNS).order_by("id").get().await?;

        rows.into_iter().map(Self::from_row).collect()
    }

    pub(crate) async fn id_for_domain(domain: &Domain) -> Result<Option<TenantId>> {
        let id: Option<String> = domains()
            .filter(col("domain").eq(domain.as_str()))
            .value("tenant_id")
            .await?;

        id.map(TenantId::new).transpose()
    }

    /// The tenant's domains, primary first.
    pub async fn domains(&self) -> Result<Vec<Domain>> {
        let names: Vec<String> = domains()
            .filter(col("tenant_id").eq(self.id.as_str()))
            .order_by(col("is_primary").desc())
            .order_by("created_at")
            .order_by("domain")
            .pluck("domain")
            .await?;

        names.iter().map(|name| Domain::parse(name)).collect()
    }

    /// The first domain of [`Tenant::domains`], or `None` when the tenant has no domains.
    pub async fn primary_domain(&self) -> Result<Option<Domain>> {
        Ok(self.domains().await?.into_iter().next())
    }

    /// Adds a domain. The first domain a tenant gets becomes its primary domain. Central domains
    /// can't be added.
    pub async fn add_domain(&self, domain: &Domain) -> Result<()> {
        if is_central(domain) {
            return Err(Error::DomainTaken(domain.clone()));
        }
        let is_primary = !domains().filter(col("tenant_id").eq(self.id.as_str())).exists().await?;
        let now = Timestamp::now();

        let inserted = domains()
            .insert(values! {
                domain: domain.as_str(),
                tenant_id: self.id.as_str(),
                is_primary: is_primary,
                created_at: now,
                updated_at: now,
            })
            .await;

        inserted.map_err(|error| {
            if db::is_unique_violation(&error) {
                Error::DomainTaken(domain.clone())
            } else {
                error.into()
            }
        })?;
        crate::resolver::forget(domain);
        Ok(())
    }

    /// Removes a domain of this tenant. A domain of a different tenant stays.
    pub async fn remove_domain(&self, domain: &Domain) -> Result<()> {
        domains()
            .filter(col("domain").eq(domain.as_str()) & col("tenant_id").eq(self.id.as_str()))
            .delete()
            .await?;
        crate::resolver::forget(domain);
        Ok(())
    }

    /// The name of the tenant's database.
    pub fn database_name(&self) -> String {
        self.database_name.clone()
    }

    pub(crate) fn ensure_ready(&self) -> Result<()> {
        match self.status {
            TenantStatus::Ready => Ok(()),
            status => Err(Error::NotReady(self.id.clone(), status)),
        }
    }

    pub(crate) async fn insert(id: &TenantId, name: &str, data: &Value) -> Result<Self> {
        let database_name = database_name_for(id);
        crate::database::identifier(&database_name)?;
        let now = Timestamp::now();
        let inserted = tenants()
            .insert(values! {
                id: id.as_str(),
                name: name,
                data: data.clone(),
                status: TenantStatus::Pending.as_str(),
                database_name: database_name.as_str(),
                created_at: now,
                updated_at: now,
            })
            .await;

        let Err(error) = inserted else {
            return Self::find_or_fail(id).await;
        };
        if !db::is_unique_violation(&error) {
            return Err(error.into());
        }
        // The id is taken, or another id has the same database name: `a-b` and `a_b` both get
        // `tenant_a_b`.
        match Self::find(id).await? {
            Some(_) => Err(Error::TenantExists(id.clone())),
            None => Err(Error::DatabaseTaken(database_name)),
        }
    }

    /// Claims a `failed` tenant for another provisioning attempt: it becomes `pending` with the new
    /// name and data. Of concurrent claims, only one succeeds; the others get `TenantExists`, so
    /// they can't roll back the winner's database.
    pub(crate) async fn claim_retry(id: &TenantId, name: &str, data: &Value) -> Result<Self> {
        let claimed = tenants()
            .filter(col("id").eq(id.as_str()) & col("status").eq(TenantStatus::Failed.as_str()))
            .update(values! {
                name: name,
                data: data.clone(),
                status: TenantStatus::Pending.as_str(),
                updated_at: Timestamp::now(),
            })
            .await?;

        match claimed {
            0 => Err(Error::TenantExists(id.clone())),
            _ => Self::find_or_fail(id).await,
        }
    }

    pub(crate) async fn set_status(&mut self, status: TenantStatus) -> Result<()> {
        tenants()
            .filter(col("id").eq(self.id.as_str()))
            .update(values! { status: status.as_str(), updated_at: Timestamp::now() })
            .await?;
        self.status = status;
        Ok(())
    }

    /// Removes the tenant and its domains from the registry. Doesn't touch its database.
    pub(crate) async fn delete_record(&self) -> Result<()> {
        for domain in self.domains().await? {
            crate::resolver::forget(&domain);
        }
        // Not left to `ON DELETE CASCADE`: SQLite enforces foreign keys only when they are on.
        domains().filter(col("tenant_id").eq(self.id.as_str())).delete().await?;
        tenants().filter(col("id").eq(self.id.as_str())).delete().await?;
        Ok(())
    }

    fn from_row(row: TenantRow) -> Result<Self> {
        Ok(Self {
            id: TenantId::new(row.id)?,
            name: row.name,
            data: row.data,
            status: TenantStatus::parse(&row.status),
            database_name: row.database_name,
        })
    }
}
