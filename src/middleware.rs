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

#[middleware]
pub async fn require_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => run_as(tenant, domain, request, next).await,
        Resolution::Central | Resolution::Unknown => laravel::abort!(404),
    }
}

#[middleware]
pub async fn optional_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => run_as(tenant, domain, request, next).await,
        Resolution::Central | Resolution::Unknown => Ok(next.run(request).await),
    }
}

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
    // and never signs in user 1 of B as user 1 of A.
    if let Ok(session) = request.session() {
        match session.get::<String>(SESSION_KEY) {
            Some(owner) if owner != tenant.id.as_str() => laravel::abort!(403),
            Some(_) => {}
            None => session.put(SESSION_KEY, tenant.id.as_str()),
        }
    }
    laravel::context::add("tenant", tenant.id.to_string());

    Ok(scope(Some(context), next.run(request)).await)
}
