//! The central `tenants` and `tenant_domains` tables.

use std::fmt;

use laravel::db::{self, AnyConnection, col, values};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Domain, Error, Result, TenancyConfig, TenantId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantStatus {
    /// Created in the registry; its database isn't provisioned yet.
    Pending,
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

#[derive(Debug, Clone, PartialEq)]
pub struct Tenant {
    pub id: TenantId,
    pub name: String,
    /// Application data; tenancy doesn't read it.
    pub data: Value,
    pub status: TenantStatus,
    /// Overrides the generated database name, as for tenants adopted from an existing database.
    database_name: Option<String>,
}

#[derive(db::FromRow)]
struct TenantRow {
    id: String,
    name: String,
    data: Value,
    status: String,
    database_name: Option<String>,
}

const COLUMNS: [&str; 5] = ["id", "name", "data", "status", "database_name"];

/// The central connection, by name. Central code uses this instead of the default connection.
pub fn central() -> Result<AnyConnection> {
    Ok(db::connection(&config().central_connection)?)
}

pub(crate) fn config() -> TenancyConfig {
    laravel::config().section::<TenancyConfig>().clone()
}

fn tenants() -> db::Builder {
    db::table("tenants").connection(config().central_connection)
}

fn domains() -> db::Builder {
    db::table("tenant_domains").connection(config().central_connection)
}

impl Tenant {
    pub async fn find(id: &TenantId) -> Result<Option<Self>> {
        let row: Option<TenantRow> = tenants()
            .select(COLUMNS)
            .filter(col("id").eq(id.as_str()))
            .first()
            .await?;

        row.map(Self::from_row).transpose()
    }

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

    pub async fn primary_domain(&self) -> Result<Option<Domain>> {
        Ok(self.domains().await?.into_iter().next())
    }

    /// Adds a domain. The first domain a tenant gets becomes its primary domain.
    pub async fn add_domain(&self, domain: &Domain) -> Result<()> {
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

        match inserted {
            Ok(_) => {}
            Err(error) if db::is_unique_violation(&error) => return Err(Error::DomainTaken(domain.clone())),
            Err(error) => return Err(error.into()),
        }
        crate::resolver::forget(domain);
        Ok(())
    }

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
        self.database_name
            .clone()
            .unwrap_or_else(|| format!("{}{}", config().database_prefix, self.id).replace('-', "_"))
    }

    pub(crate) fn ensure_ready(&self) -> Result<()> {
        match self.status {
            TenantStatus::Ready => Ok(()),
            status => Err(Error::NotReady(self.id.clone(), status)),
        }
    }

    pub(crate) async fn insert(id: &TenantId, name: &str, data: &Value, database_name: Option<&str>) -> Result<Self> {
        let now = Timestamp::now();
        let inserted = tenants()
            .insert(values! {
                id: id.as_str(),
                name: name,
                data: data.clone(),
                status: TenantStatus::Pending.as_str(),
                database_name: database_name,
                created_at: now,
                updated_at: now,
            })
            .await;

        match inserted {
            Ok(_) => Self::find_or_fail(id).await,
            Err(error) if db::is_unique_violation(&error) => Err(Error::TenantExists(id.clone())),
            Err(error) => Err(error.into()),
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
