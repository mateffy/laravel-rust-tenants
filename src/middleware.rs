//! Route middleware that identify the tenant by the request's host.
//!
//! | middleware        | tenant host                  | central host | unknown host |
//! |-------------------|------------------------------|--------------|--------------|
//! | `require_tenant`  | runs as the tenant           | 404          | 404          |
//! | `optional_tenant` | runs as the tenant           | no tenant    | no tenant    |
//! | `central_only`    | 404                          | no tenant    | 404          |
//!
//! [`signed_tenant`] runs a route as the tenant of a token in the URL instead, for webhooks and
//! other central URLs that belong to a tenant.
//!
//! Each middleware binds the session to the tenant, or to the central app; see [`SESSION_KEY`].

use laravel::http::{Next, Request, Response, middleware};
use laravel::routing::Params;
use laravel::session::Session;

use crate::context::{enter, scope};
use crate::resolver::{Resolution, resolve};
use crate::{Error, Tenant, tokens};

/// Runs the route as the tenant of the host. Central and unknown hosts get 404.
#[middleware]
pub async fn require_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => run_as(*tenant, domain, request, next).await,
        Resolution::Central | Resolution::Unknown => laravel::abort!(404),
    }
}

/// Runs the route as the tenant of the host, or without a tenant on central and unknown hosts.
#[middleware]
pub async fn optional_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => run_as(*tenant, domain, request, next).await,
        Resolution::Central | Resolution::Unknown => run_central(request, next).await,
    }
}

/// Runs the route without a tenant on central hosts. Tenant and unknown hosts get 404.
#[middleware]
pub async fn central_only(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Central => run_central(request, next).await,
        Resolution::Tenant(..) | Resolution::Unknown => laravel::abort!(404),
    }
}

/// The route parameter of [`signed_tenant`]: a route such as `/webhooks/stripe/{tenant_token}`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct TenantTokenParam {
    /// The tenant token, from [`tokens::issue`].
    pub tenant_token: String,
}

/// Runs a route, such as a webhook on the central domain, as the tenant of the token in its
/// `{tenant_token}` parameter. The token must be for `purpose`. An invalid token gets 404, so the
/// response doesn't tell why.
#[middleware]
pub async fn signed_tenant(
    Params(param): Params<TenantTokenParam>,
    request: Request,
    next: Next,
    purpose: &'static str,
) -> laravel::Result<Response> {
    let tenant = match tokens::redeem(&param.tenant_token, purpose).await {
        Err(Error::InvalidToken) => laravel::abort!(404),
        redeemed => redeemed?.tenant,
    };
    let context = enter(&tenant, None)?;
    laravel::context::add("tenant", tenant.id.to_string());
    Ok(scope(Some(context), next.run(request)).await)
}

/// The session key that binds a session to the tenant that started it, or to [`CENTRAL_SESSION`].
pub const SESSION_KEY: &str = "tenancy_tenant";

/// The [`SESSION_KEY`] value of a session that started on a central host. It is never a tenant id.
pub const CENTRAL_SESSION: &str = "*central";

/// Runs a central route with a session that belongs to the central app.
async fn run_central(request: Request, next: Next) -> laravel::Result<Response> {
    let session = request.session().ok().cloned();
    if let Some(session) = &session {
        bind(session, CENTRAL_SESSION)?;
    }
    let response = next.run(request).await;
    if let Some(session) = session {
        session.put(SESSION_KEY, CENTRAL_SESSION);
    }
    Ok(response)
}

/// Binds `session` to `owner`. Sessions live in the central database, so one session id is valid
/// on every host. A session that belongs to a different owner, or whose binding is not a string,
/// is emptied and gets a new id before the route runs: no data of tenant A reaches tenant B, and
/// user 1 of A is never signed in as user 1 of B. An unbound session is bound as it is.
fn bind(session: &Session, owner: &str) -> laravel::Result<()> {
    match session.get::<serde_json::Value>(SESSION_KEY) {
        Some(bound) if bound == owner => {}
        Some(_) => {
            session.invalidate()?;
            session.put(SESSION_KEY, owner);
        }
        None => session.put(SESSION_KEY, owner),
    }
    Ok(())
}

async fn run_as(tenant: Tenant, domain: crate::Domain, request: Request, next: Next) -> laravel::Result<Response> {
    let context = match enter(&tenant, Some(domain)) {
        Ok(context) => context,
        Err(Error::NotReady(..)) => laravel::abort!(503),
        Err(error) => return Err(error.into()),
    };

    let session = request.session().ok().cloned();
    if let Some(session) = &session {
        bind(session, tenant.id.as_str())?;
    }
    laravel::context::add("tenant", tenant.id.to_string());

    let response = scope(Some(context), next.run(request)).await;
    // The handler may have emptied the session (`flush`, `invalidate`); what it stored after
    // that must stay bound too.
    if let Some(session) = session {
        session.put(SESSION_KEY, tenant.id.as_str());
    }
    Ok(response)
}
