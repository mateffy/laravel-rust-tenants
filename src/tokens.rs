//! Tenant tokens: signed values that name one tenant and one purpose, for requests that reach a
//! central URL but belong to a tenant, and for handing a login from the central domain to a
//! tenant domain.
//!
//! | Use | Token |
//! |---|---|
//! | Webhooks (`/webhooks/stripe/{tenant_token}`) | `issue(&tenant, "webhook:stripe")`, long-lived, see [`signed_tenant`](crate::middleware::signed_tenant) |
//! | OAuth `state` on a central callback | `issue(..).expires_in(10.minutes())`, then [`redeem`] in the callback |
//! | Login handoff to the tenant domain | `issue(..).expires_in(1.minute()).once()`, then [`redeem_here`] on the tenant host |
//!
//! A token is encrypted and authenticated with `APP_KEY`, so it can't be read or changed. It is
//! valid only for its purpose and its tenant: only while the tenant is ready, only for the
//! tenant entry it was issued for (not a later tenant with the same id), and only if it was issued
//! after the tenant's last [`Tenant::revoke_tokens`](crate::Tenant::revoke_tokens). A single-use
//! token works one time; the central `tenant_token_uses` table remembers it until it expires.

use std::time::Duration;

use laravel::db::{self, col, values};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::registry::config;
use crate::{Error, Result, Tenant, TenantId, current};

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    tenant: TenantId,
    purpose: String,
    payload: Value,
    /// Unix seconds.
    issued: i64,
    expires: Option<i64>,
    /// The id of a single-use token.
    once: Option<String>,
}

/// A token to issue. Build it with [`issue`].
#[derive(Debug)]
#[must_use]
pub struct TokenBuilder {
    claims: Claims,
}

/// Starts a token for `tenant` and `purpose`, such as `"webhook:stripe"` or `"login"`.
pub fn issue(tenant: &Tenant, purpose: impl Into<String>) -> TokenBuilder {
    TokenBuilder {
        claims: Claims {
            tenant: tenant.id.clone(),
            purpose: purpose.into(),
            payload: Value::Null,
            issued: now(),
            expires: None,
            once: None,
        },
    }
}

impl TokenBuilder {
    /// Data that the token carries, such as a user id. It is encrypted.
    pub fn payload(mut self, payload: Value) -> Self {
        self.claims.payload = payload;
        self
    }

    /// The token stops working after `ttl`.
    pub fn expires_in(mut self, ttl: Duration) -> Self {
        let seconds = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX);
        self.claims.expires = Some(self.claims.issued.saturating_add(seconds));
        self
    }

    /// The token works one time. A single-use token must expire, so that the record of its use can
    /// be deleted.
    pub fn once(mut self) -> Self {
        self.claims.once = Some(laravel::str::random(32));
        self
    }

    /// The token, in a form that is safe in a URL path or query.
    pub fn to_token(self) -> Result<String> {
        if self.claims.once.is_some() && self.claims.expires.is_none() {
            return Err(Error::Misconfigured(
                "a single-use tenant token must expire: call `expires_in`".to_owned(),
            ));
        }
        let json = serde_json::to_string(&self.claims).map_err(laravel::Error::from)?;
        let encrypted = laravel::crypt::encrypt_string(&json)?;
        Ok(encrypted.replace('+', "-").replace('/', "_").replace('=', ""))
    }
}

/// A redeemed token.
#[derive(Debug)]
pub struct Redeemed {
    /// The tenant, as the registry holds it now.
    pub tenant: Tenant,
    /// The data that the token carries.
    pub payload: Value,
}

/// Checks `token` for `purpose`, and returns its tenant and payload. A single-use token is used
/// up. Every failure is the same `Error::InvalidToken`, so a caller learns nothing about why.
pub async fn redeem(token: &str, purpose: &str) -> Result<Redeemed> {
    redeem_claims(decode(token).ok_or(Error::InvalidToken)?, purpose).await
}

/// [`redeem`], for a token that must belong to the active tenant, such as a login handoff that
/// arrives on the tenant's host. A token of a different tenant is refused before it is used up,
/// so showing it on the wrong host can't destroy it.
pub async fn redeem_here(token: &str, purpose: &str) -> Result<Redeemed> {
    let here = current()?;
    let claims = decode(token).ok_or(Error::InvalidToken)?;
    if claims.tenant != *here.id() {
        return Err(Error::InvalidToken);
    }
    redeem_claims(claims, purpose).await
}

/// The current time of the application, in unix seconds. Tests can move it.
fn now() -> i64 {
    laravel::now().timestamp().as_second()
}

async fn redeem_claims(claims: Claims, purpose: &str) -> Result<Redeemed> {
    if claims.purpose != purpose || claims.expires.is_some_and(|expires| now() > expires) {
        return Err(Error::InvalidToken);
    }
    let tenant = Tenant::find(&claims.tenant).await?.ok_or(Error::InvalidToken)?;
    if !tenant.accepts_tokens_issued_at(claims.issued) {
        return Err(Error::InvalidToken);
    }
    tenant.ensure_ready().map_err(|_| Error::InvalidToken)?;
    if let (Some(id), Some(expires)) = (&claims.once, claims.expires) {
        use_once(id, &tenant.id, expires).await?;
    }
    Ok(Redeemed {
        tenant,
        payload: claims.payload,
    })
}

fn decode(token: &str) -> Option<Claims> {
    let mut encrypted = token.replace('-', "+").replace('_', "/");
    while !encrypted.len().is_multiple_of(4) {
        encrypted.push('=');
    }
    let json = laravel::crypt::decrypt_string(&encrypted).ok()?;
    serde_json::from_str(&json).ok()
}

/// Records a single-use token. The primary key makes a second use fail, also when two requests
/// redeem the token at the same time.
async fn use_once(id: &str, tenant: &TenantId, expires: i64) -> Result<()> {
    let uses = || db::table("tenant_token_uses").connection(config().central_connection);
    uses().filter(col("expires_at").lt(now())).delete().await?;

    let inserted = uses()
        .insert(values! {
            id: id,
            tenant_id: tenant.as_str(),
            expires_at: expires,
            created_at: Timestamp::now(),
        })
        .await;
    match inserted {
        Err(error) if db::is_unique_violation(&error) => Err(Error::InvalidToken),
        inserted => Ok(inserted.map(|_| ())?),
    }
}
