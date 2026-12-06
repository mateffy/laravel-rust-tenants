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
    /// Tells a tenant apart from a later tenant with the same id.
    created_at: Timestamp,
    /// The tenant's own database user and its encrypted password, if it has one.
    database_user: Option<String>,
    database_password: Option<String>,
    /// Tenant tokens issued before this moment (unix seconds) no longer work.
    tokens_valid_after: Option<i64>,
}

#[derive(db::FromRow)]
struct TenantRow {
    id: String,
    name: String,
    data: Value,
    status: String,
    database_name: String,
    created_at: Timestamp,
    database_user: Option<String>,
    database_password: Option<String>,
    tokens_valid_after: Option<i64>,
}

const COLUMNS: [&str; 9] = [
    "id",
    "name",
    "data",
    "status",
    "database_name",
    "created_at",
    "database_user",
    "database_password",
    "tokens_valid_after",
];

/// The central connection, by name. Central code uses this instead of the default connection.
pub fn central() -> Result<AnyConnection> {
    Ok(db::connection(&config().central_connection)?)
}

pub(crate) fn config() -> TenancyConfig {
    laravel::config().section::<TenancyConfig>().clone()
}

/// The database name a new tenant gets: the prefix and the id. The id is kept as it is, so two
/// ids never share a name.
fn database_name_for(id: &TenantId) -> String {
    format!("{}{id}", config().database_prefix)
}

/// Whether `domain` is one of `TENANCY_CENTRAL_DOMAINS`.
pub fn is_central(domain: &Domain) -> bool {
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
        let rows: Vec<TenantRow> = tenants().select(COLUMNS).get().await?;
        let mut all = rows.into_iter().map(Self::from_row).collect::<Result<Vec<_>>>()?;

        // The same order on every database: PostgreSQL's collation, for one, skips `-` and `_`.
        all.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(all)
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

    /// The tenant's own database user and its password, if it has one.
    pub(crate) fn credentials(&self) -> Result<Option<(&str, String)>> {
        match (&self.database_user, &self.database_password) {
            (Some(user), Some(password)) => Ok(Some((user, laravel::crypt::decrypt_string(password)?))),
            _ => Ok(None),
        }
    }

    /// The name of the tenant's own database user, if it has one.
    pub(crate) fn database_user(&self) -> Option<&str> {
        self.database_user.as_deref()
    }

    /// Stores the tenant's own database user. The password is encrypted with `APP_KEY`.
    pub(crate) async fn store_credentials(&mut self, user: &str, password: &str) -> Result<()> {
        let encrypted = laravel::crypt::encrypt_string(password)?;
        tenants()
            .filter(col("id").eq(self.id.as_str()))
            .update(values! {
                database_user: user,
                database_password: encrypted.as_str(),
                updated_at: Timestamp::now(),
            })
            .await?;
        self.database_user = Some(user.to_owned());
        self.database_password = Some(encrypted);
        Ok(())
    }

    /// Makes every tenant token issued until now stop working, such as webhook URLs that leaked.
    pub async fn revoke_tokens(&mut self) -> Result<()> {
        let now = laravel::now().timestamp().as_second();
        tenants()
            .filter(col("id").eq(self.id.as_str()))
            .update(values! { tokens_valid_after: now, updated_at: Timestamp::now() })
            .await?;
        self.tokens_valid_after = Some(now);
        Ok(())
    }

    /// Whether a tenant token issued at `issued` (unix seconds) belongs to this tenant entry and
    /// was not revoked. A token from the second of a revocation is revoked too.
    pub(crate) fn accepts_tokens_issued_at(&self, issued: i64) -> bool {
        issued >= self.created_at.as_second() && self.tokens_valid_after.is_none_or(|revoked| issued > revoked)
    }

    /// Whether `other` is the same registry entry, not a later tenant with the same id.
    pub(crate) fn is_same_entry(&self, other: &Self) -> bool {
        self.id == other.id && self.created_at == other.created_at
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
    /// name and data. A tenant in any other status, and every concurrent claim but one, gets
    /// `TenantExists`, so a retry can't roll back the winner's database.
    pub(crate) async fn claim_retry(id: &TenantId, name: &str, data: &Value) -> Result<Self> {
        let claimed = tenants()
            .filter(col("id").eq(id.as_str()) & col("status").eq(TenantStatus::Failed.as_str()))
            .update(values! {
                name: name,
                data: data.clone(),
                status: TenantStatus::Pending.as_str(),
                // The rollback of the failed attempt dropped its database user.
                database_user: None::<&str>,
                database_password: None::<&str>,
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
            created_at: row.created_at,
            database_user: row.database_user,
            database_password: row.database_password,
            tokens_valid_after: row.tokens_valid_after,
        })
    }
}
