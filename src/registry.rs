//! The central `tenants` and `tenant_domains` tables.

use std::fmt;

use laravel::db::sqlx::{Postgres, Row, postgres::PgRow};
use laravel::db::{self, Connection};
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

/// The central connection, by name. Central code uses this instead of the default connection.
pub fn central() -> Result<Connection<Postgres>> {
    Ok(db::connection_for::<Postgres>(&config().central_connection)?)
}

pub(crate) fn config() -> TenancyConfig {
    laravel::config().section::<TenancyConfig>().clone()
}

impl Tenant {
    pub async fn find(id: &TenantId) -> Result<Option<Self>> {
        let row = central()?
            .query("SELECT id, name, data, status, database_name FROM tenants WHERE id = $1")
            .bind(id.as_str())
            .select_one()
            .await?;

        row.map(|row| Self::from_row(&row)).transpose()
    }

    pub async fn find_or_fail(id: &TenantId) -> Result<Self> {
        Self::find(id).await?.ok_or_else(|| Error::UnknownTenant(id.clone()))
    }

    /// Every tenant, ordered by id.
    pub async fn all() -> Result<Vec<Self>> {
        let rows = central()?
            .query("SELECT id, name, data, status, database_name FROM tenants ORDER BY id")
            .select()
            .await?;

        rows.iter().map(Self::from_row).collect()
    }

    pub(crate) async fn id_for_domain(domain: &Domain) -> Result<Option<TenantId>> {
        let id: Option<String> = central()?
            .query("SELECT tenant_id FROM tenant_domains WHERE domain = $1")
            .bind(domain.as_str())
            .scalar()
            .await?;

        id.map(TenantId::new).transpose()
    }

    /// The tenant's domains, primary first.
    pub async fn domains(&self) -> Result<Vec<Domain>> {
        let rows = central()?
            .query(
                "SELECT domain FROM tenant_domains WHERE tenant_id = $1 \
                 ORDER BY is_primary DESC, created_at, domain",
            )
            .bind(self.id.as_str())
            .select()
            .await?;

        rows.iter()
            .map(|row| Domain::parse(&row.try_get::<String, _>("domain")?))
            .collect()
    }

    pub async fn primary_domain(&self) -> Result<Option<Domain>> {
        Ok(self.domains().await?.into_iter().next())
    }

    /// Adds a domain. The first domain a tenant gets becomes its primary domain.
    pub async fn add_domain(&self, domain: &Domain) -> Result<()> {
        let inserted = central()?
            .query(
                "INSERT INTO tenant_domains (domain, tenant_id, is_primary, created_at) \
                 VALUES ($1, $2, NOT EXISTS (SELECT 1 FROM tenant_domains WHERE tenant_id = $2), now()) \
                 ON CONFLICT (domain) DO NOTHING",
            )
            .bind(domain.as_str())
            .bind(self.id.as_str())
            .statement()
            .await?;

        if inserted.rows_affected() == 0 {
            return Err(Error::DomainTaken(domain.clone()));
        }
        crate::resolver::forget(domain);
        Ok(())
    }

    pub async fn remove_domain(&self, domain: &Domain) -> Result<()> {
        central()?
            .query("DELETE FROM tenant_domains WHERE domain = $1 AND tenant_id = $2")
            .bind(domain.as_str())
            .bind(self.id.as_str())
            .statement()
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
        let row = central()?
            .query(
                "INSERT INTO tenants (id, name, data, status, database_name, created_at, updated_at) \
                 VALUES ($1, $2, $3, 'pending', $4, now(), now()) ON CONFLICT (id) DO NOTHING \
                 RETURNING id, name, data, status, database_name",
            )
            .bind(id.as_str())
            .bind(name)
            .bind(data)
            .bind(database_name)
            .select_one()
            .await?;

        match row {
            Some(row) => Self::from_row(&row),
            None => Err(Error::TenantExists(id.clone())),
        }
    }

    pub(crate) async fn set_status(&mut self, status: TenantStatus) -> Result<()> {
        central()?
            .query("UPDATE tenants SET status = $1, updated_at = now() WHERE id = $2")
            .bind(status.as_str())
            .bind(self.id.as_str())
            .statement()
            .await?;
        self.status = status;
        Ok(())
    }

    /// Removes the tenant and its domains from the registry. Doesn't touch its database.
    pub(crate) async fn delete_record(&self) -> Result<()> {
        for domain in self.domains().await? {
            crate::resolver::forget(&domain);
        }
        central()?
            .query("DELETE FROM tenants WHERE id = $1")
            .bind(self.id.as_str())
            .statement()
            .await?;
        Ok(())
    }

    fn from_row(row: &PgRow) -> Result<Self> {
        Ok(Self {
            id: TenantId::new(row.try_get::<String, _>("id")?)?,
            name: row.try_get("name")?,
            data: row.try_get("data")?,
            status: TenantStatus::parse(&row.try_get::<String, _>("status")?),
            database_name: row.try_get("database_name")?,
        })
    }
}
