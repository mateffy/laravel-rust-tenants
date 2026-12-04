//! Route middleware that identify the tenant by the request's host.
//!
//! | middleware        | tenant host                  | central host | unknown host |
//! |-------------------|------------------------------|--------------|--------------|
//! | `require_tenant`  | runs as the tenant           | 404          | 404          |
//! | `optional_tenant` | runs as the tenant           | no tenant    | no tenant    |
//! | `central_only`    | 404                          | no tenant    | 404          |
//!
//! `require_tenant` and `optional_tenant` bind the session to the tenant; see [`SESSION_KEY`].

use laravel::http::{Next, Request, Response, middleware};

use crate::context::{enter, scope};
use crate::resolver::{Resolution, resolve};
use crate::{Error, Tenant};

/// Runs the route as the tenant of the host. Central and unknown hosts get 404.
#[middleware]
pub async fn require_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => run_as(tenant, domain, request, next).await,
        Resolution::Central | Resolution::Unknown => laravel::abort!(404),
    }
}

/// Runs the route as the tenant of the host, or without a tenant on central and unknown hosts.
#[middleware]
pub async fn optional_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => run_as(tenant, domain, request, next).await,
        Resolution::Central | Resolution::Unknown => Ok(next.run(request).await),
    }
}

/// Runs the route without a tenant on central hosts. Tenant and unknown hosts get 404.
#[middleware]
pub async fn central_only(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Central => Ok(next.run(request).await),
        Resolution::Tenant(..) | Resolution::Unknown => laravel::abort!(404),
    }
}

/// The session key that binds a session to the tenant that started it.
pub const SESSION_KEY: &str = "tenancy_tenant";

async fn run_as(tenant: Tenant, domain: crate::Domain, request: Request, next: Next) -> laravel::Result<Response> {
    let context = match enter(&tenant, Some(domain)) {
        Ok(context) => context,
        Err(Error::NotReady(..)) => laravel::abort!(503),
        Err(error) => return Err(error.into()),
    };

    // Sessions live in the central database, so a session id would be valid on every tenant's
    // host. Bind each session to its tenant: a cookie copied from tenant A to tenant B gets 403,
    // and never signs in user 1 of B as user 1 of A. A binding that isn't this tenant's id, in
    // any form, is a mismatch.
    let session = request.session().ok().cloned();
    if let Some(session) = &session {
        match session.get::<serde_json::Value>(SESSION_KEY) {
            Some(owner) if owner != tenant.id.as_str() => laravel::abort!(403),
            _ => session.put(SESSION_KEY, tenant.id.as_str()),
        }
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
