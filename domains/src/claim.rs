//! The `tenant_domain_claims` table and the life cycle of a claim:
//!
//! ```text
//! pending ──record found──▶ verified ──record gone──▶ failing ──grace period over──▶ lost
//!    │                         ▲                         │
//!    └──time limit──▶ expired  └──────record back────────┘
//! ```

use std::fmt;

use laravel::db::{self, col, values};
use laravel::time::Timestamp;
use tenancy::registry::is_central;
use tenancy::{Domain, Error, Result, TenancyConfig, Tenant, TenantId};

use crate::config::config;
use crate::dns::{self, Lookup};
use crate::events::{ClaimExpired, DomainFailing, DomainLost, DomainRecovered, DomainVerified};

const HOUR: i64 = 3600;

/// Where a claim is in its life cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimStatus {
    /// Waiting for the TXT record. The domain does not identify the tenant yet.
    Pending,
    /// The record was found, or the claim was approved. The domain identifies the tenant.
    Verified,
    /// The record is gone. The domain still identifies the tenant until the grace period ends.
    Failing,
    /// The record was not set in time. [`claim`] again to restart.
    Expired,
    /// The record stayed away for the grace period, and the domain was removed from the tenant.
    /// [`claim`] again to restart.
    Lost,
}

impl ClaimStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Verified => "verified",
            Self::Failing => "failing",
            Self::Expired => "expired",
            Self::Lost => "lost",
        }
    }

    fn parse(status: &str) -> Self {
        match status {
            "verified" => Self::Verified,
            "failing" => Self::Failing,
            "expired" => Self::Expired,
            "lost" => Self::Lost,
            _ => Self::Pending,
        }
    }
}

impl fmt::Display for ClaimStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A tenant's claim to a domain.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    /// The id in `tenant_domain_claims`.
    pub id: i64,
    /// The tenant that claims the domain.
    pub tenant_id: TenantId,
    /// The claimed domain.
    pub domain: Domain,
    /// Where the claim is in its life cycle.
    pub status: ClaimStatus,
    token: String,
    claimed_at: i64,
    verified_at: Option<i64>,
    failing_since: Option<i64>,
    checked_at: Option<i64>,
    next_check_at: Option<i64>,
}

#[derive(db::FromRow)]
struct ClaimRow {
    id: i64,
    tenant_id: String,
    domain: String,
    token: String,
    status: String,
    claimed_at: i64,
    verified_at: Option<i64>,
    failing_since: Option<i64>,
    checked_at: Option<i64>,
    next_check_at: Option<i64>,
}

const COLUMNS: [&str; 10] = [
    "id",
    "tenant_id",
    "domain",
    "token",
    "status",
    "claimed_at",
    "verified_at",
    "failing_since",
    "checked_at",
    "next_check_at",
];

/// Claims `domain` for `tenant`. The domain identifies the tenant only after the tenant sets the
/// TXT record of [`Claim::record_name`] to [`Claim::record_value`], and a check finds it.
///
/// A claim that exists is returned as it is; an expired or lost claim starts again, with the same
/// record. Two tenants may claim one domain: the record decides. Central domains can't be claimed.
pub async fn claim(tenant: &Tenant, domain: &Domain) -> Result<Claim> {
    if is_central(domain) {
        return Err(Error::DomainTaken(domain.clone()));
    }

    if let Some(mut claim) = Claim::find_for(&tenant.id, domain).await? {
        if matches!(claim.status, ClaimStatus::Expired | ClaimStatus::Lost) {
            let now = now();
            claim.status = ClaimStatus::Pending;
            claim.claimed_at = now;
            claim.verified_at = None;
            claim.failing_since = None;
            claim.next_check_at = Some(now);
            claim.save().await?;
        }
        return Ok(claim);
    }

    let now = now();
    let stamp = Timestamp::now();
    let token = laravel::str::random(32);
    let id = claims()
        .insert_get_id(
            values! {
                tenant_id: tenant.id.as_str(),
                domain: domain.as_str(),
                token: token.as_str(),
                status: ClaimStatus::Pending.as_str(),
                claimed_at: now,
                next_check_at: now,
                created_at: stamp,
                updated_at: stamp,
            },
            "id",
        )
        .await?;

    Ok(Claim {
        id,
        tenant_id: tenant.id.clone(),
        domain: domain.clone(),
        status: ClaimStatus::Pending,
        token,
        claimed_at: now,
        verified_at: None,
        failing_since: None,
        checked_at: None,
        next_check_at: Some(now),
    })
}

/// Checks every claim whose next check is due, and returns how many it checked. The provider
/// schedules this every minute. It is safe to run on several servers at once: each claim is
/// checked by one of them.
pub async fn check_due() -> Result<usize> {
    let now = now();
    let due: Vec<ClaimRow> = claims()
        .select(COLUMNS)
        .filter(col("next_check_at").le(now))
        .order_by("next_check_at")
        .limit(100)
        .get()
        .await?;

    let mut checked = 0;
    for row in due {
        let claim = Claim::from_row(row)?;
        if claim.lease(now).await? {
            checked += 1;
            let domain = claim.domain.clone();
            if let Err(error) = claim.check().await {
                tracing::error!(%domain, %error, "checking a domain claim failed");
            }
        }
    }
    Ok(checked)
}

impl Claim {
    /// The claim with this id, or `None`.
    pub async fn find(id: i64) -> Result<Option<Self>> {
        let row: Option<ClaimRow> = claims().select(COLUMNS).filter(col("id").eq(id)).first().await?;

        row.map(Self::from_row).transpose()
    }

    /// The claims of a tenant, by domain.
    pub async fn for_tenant(tenant: &Tenant) -> Result<Vec<Self>> {
        let rows: Vec<ClaimRow> = claims()
            .select(COLUMNS)
            .filter(col("tenant_id").eq(tenant.id.as_str()))
            .order_by("domain")
            .get()
            .await?;

        rows.into_iter().map(Self::from_row).collect()
    }

    /// The name of the TXT record to set: `_laravel-tenants.app.acme.com`.
    pub fn record_name(&self) -> String {
        format!("{}.{}", config().record, self.domain.host())
    }

    /// The value of the TXT record to set.
    pub fn record_value(&self) -> String {
        format!("laravel-tenants-verify={}", self.token)
    }

    /// When the claim was made, or made again.
    pub fn claimed_at(&self) -> Timestamp {
        timestamp(self.claimed_at)
    }

    /// When the record was found, or the claim approved.
    pub fn verified_at(&self) -> Option<Timestamp> {
        self.verified_at.map(timestamp)
    }

    /// Since when the record of a verified domain is gone.
    pub fn failing_since(&self) -> Option<Timestamp> {
        self.failing_since.map(timestamp)
    }

    /// When the record was last looked up.
    pub fn checked_at(&self) -> Option<Timestamp> {
        self.checked_at.map(timestamp)
    }

    /// When the record is looked up next. `None` for claims that are not checked again.
    pub fn next_check_at(&self) -> Option<Timestamp> {
        self.next_check_at.map(timestamp)
    }

    /// When a pending claim expires, or `None` for other claims.
    pub fn expires_at(&self) -> Option<Timestamp> {
        (self.status == ClaimStatus::Pending).then(|| timestamp(self.claimed_at + config().pending_hours * HOUR))
    }

    /// When a failing domain is removed, or `None` for other claims.
    pub fn removed_at(&self) -> Option<Timestamp> {
        self.failing_since
            .map(|since| timestamp(since + config().grace_hours * HOUR))
    }

    /// Looks up the record now and moves the claim on, such as for a "Check again" button.
    /// Expired and lost claims stay as they are.
    pub async fn check(mut self) -> Result<Self> {
        if matches!(self.status, ClaimStatus::Expired | ClaimStatus::Lost) {
            return Ok(self);
        }
        let lookup = dns::lookup(&format!("{}.", self.record_name()), &self.record_value()).await;
        let now = now();
        let settings = config();
        self.checked_at = Some(now);

        match (self.status, lookup) {
            (ClaimStatus::Pending, Lookup::Found) => {
                if !self.add_to_tenant().await? {
                    self.next_check_at = Some(now + pending_delay(now - self.claimed_at));
                    self.save().await?;
                    return Ok(self);
                }
                self.status = ClaimStatus::Verified;
                self.verified_at = Some(now);
                self.next_check_at = Some(now + settings.recheck_hours * HOUR);
                self.save().await?;
                DomainVerified { claim: self.clone() }.dispatch().await?;
            }
            (ClaimStatus::Pending, _) if now >= self.claimed_at + settings.pending_hours * HOUR => {
                self.status = ClaimStatus::Expired;
                self.next_check_at = None;
                self.save().await?;
                ClaimExpired { claim: self.clone() }.dispatch().await?;
            }
            (ClaimStatus::Pending, _) => {
                self.next_check_at = Some(now + pending_delay(now - self.claimed_at));
                self.save().await?;
            }
            (ClaimStatus::Verified, Lookup::Found) => {
                self.next_check_at = Some(now + settings.recheck_hours * HOUR);
                self.save().await?;
            }
            (_, Lookup::Found) => {
                self.status = ClaimStatus::Verified;
                self.failing_since = None;
                self.next_check_at = Some(now + settings.recheck_hours * HOUR);
                self.save().await?;
                DomainRecovered { claim: self.clone() }.dispatch().await?;
            }
            (ClaimStatus::Verified, Lookup::Missing) => {
                self.status = ClaimStatus::Failing;
                self.failing_since = Some(now);
                self.next_check_at = Some(now + HOUR);
                self.save().await?;
                DomainFailing { claim: self.clone() }.dispatch().await?;
            }
            (_, Lookup::Missing) if now >= self.failing_since.unwrap_or(now) + settings.grace_hours * HOUR => {
                Tenant::find_or_fail(&self.tenant_id)
                    .await?
                    .remove_domain(&self.domain)
                    .await?;
                self.status = ClaimStatus::Lost;
                self.next_check_at = None;
                self.save().await?;
                DomainLost { claim: self.clone() }.dispatch().await?;
            }
            (_, Lookup::Missing | Lookup::Failed) => {
                self.next_check_at = Some(now + HOUR);
                self.save().await?;
            }
        }
        Ok(self)
    }

    /// Verifies the claim without a DNS record, such as when support checked the domain by hand.
    /// An approved domain is not checked again. Fails with `DomainTaken` if a different tenant
    /// has the domain.
    pub async fn approve(mut self) -> Result<Self> {
        if !self.add_to_tenant().await? {
            return Err(Error::DomainTaken(self.domain));
        }
        let now = now();
        self.status = ClaimStatus::Verified;
        self.verified_at = Some(now);
        self.failing_since = None;
        self.next_check_at = None;
        self.save().await?;
        DomainVerified { claim: self.clone() }.dispatch().await?;
        Ok(self)
    }

    /// Deletes the claim. A verified or failing domain no longer identifies the tenant.
    pub async fn cancel(self) -> Result<()> {
        if matches!(self.status, ClaimStatus::Verified | ClaimStatus::Failing) {
            Tenant::find_or_fail(&self.tenant_id)
                .await?
                .remove_domain(&self.domain)
                .await?;
        }
        claims().filter(col("id").eq(self.id)).delete().await?;
        Ok(())
    }

    /// Adds the domain to the tenant. `false` when a different tenant has it.
    async fn add_to_tenant(&self) -> Result<bool> {
        let tenant = Tenant::find_or_fail(&self.tenant_id).await?;
        match tenant.add_domain(&self.domain).await {
            Ok(()) => Ok(true),
            Err(Error::DomainTaken(_)) => Ok(tenant.domains().await?.contains(&self.domain)),
            Err(error) => Err(error),
        }
    }

    /// Moves the next check five minutes on, if no other runner did that first. A check that
    /// crashes is tried again then.
    async fn lease(&self, now: i64) -> Result<bool> {
        let updated = claims()
            .filter(col("id").eq(self.id) & col("next_check_at").eq(self.next_check_at))
            .update(values! { next_check_at: now + 300 })
            .await?;
        Ok(updated == 1)
    }

    async fn save(&self) -> Result<()> {
        claims()
            .filter(col("id").eq(self.id))
            .update(values! {
                status: self.status.as_str(),
                claimed_at: self.claimed_at,
                verified_at: self.verified_at,
                failing_since: self.failing_since,
                checked_at: self.checked_at,
                next_check_at: self.next_check_at,
                updated_at: Timestamp::now(),
            })
            .await?;
        Ok(())
    }

    async fn find_for(tenant: &TenantId, domain: &Domain) -> Result<Option<Self>> {
        let row: Option<ClaimRow> = claims()
            .select(COLUMNS)
            .filter(col("tenant_id").eq(tenant.as_str()) & col("domain").eq(domain.as_str()))
            .first()
            .await?;

        row.map(Self::from_row).transpose()
    }

    fn from_row(row: ClaimRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            tenant_id: TenantId::new(row.tenant_id)?,
            domain: Domain::parse(&row.domain)?,
            status: ClaimStatus::parse(&row.status),
            token: row.token,
            claimed_at: row.claimed_at,
            verified_at: row.verified_at,
            failing_since: row.failing_since,
            checked_at: row.checked_at,
            next_check_at: row.next_check_at,
        })
    }
}

/// The wait before the next check of a pending claim: every minute at first, then less often.
fn pending_delay(age: i64) -> i64 {
    if age < 600 {
        60
    } else if age < 3600 {
        300
    } else if age < 21_600 {
        900
    } else {
        HOUR
    }
}

fn claims() -> db::Builder {
    let central = laravel::config().section::<TenancyConfig>().central_connection.clone();
    db::table("tenant_domain_claims").connection(central)
}

fn now() -> i64 {
    laravel::now().timestamp().as_second()
}

fn timestamp(seconds: i64) -> Timestamp {
    Timestamp::from_second(seconds).unwrap_or(Timestamp::UNIX_EPOCH)
}
