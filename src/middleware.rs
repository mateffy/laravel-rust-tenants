//! Route middleware that identify the tenant by the request's host, or by its path.
//!
//! | middleware        | tenant host or tenant path   | central host | unknown host or tenant |
//! |-------------------|------------------------------|--------------|------------------------|
//! | `require_tenant`  | runs as the tenant           | 404          | 404                    |
//! | `optional_tenant` | runs as the tenant           | no tenant    | no tenant (host), 404 (path) |
//! | `central_only`    | 404                          | no tenant    | 404                    |
//!
//! A tenant path, such as `example.com/@acme/invoices`, needs `TENANCY_PATH_PREFIX` and the
//! global [`identify_by_path`] middleware. It reaches the routes registered under [`PATH_ROUTES`].
//!
//! [`signed_tenant`] runs a route as the tenant of a token in the URL instead, for webhooks and
//! other central URLs that belong to a tenant. [`run_as`] runs a request as a tenant that the
//! application identified in its own way.
//!
//! Each middleware binds the session to the tenant, or to the central app; see [`SESSION_KEY`].

use laravel::axum::http::HeaderValue;
use laravel::http::{Next, Request, Response, middleware};
use laravel::routing::Params;
use laravel::session::Session;

use crate::context::{Entry, enter, scope};
use crate::registry::{config, is_central};
use crate::resolver::{Resolution, resolve, tenant_of};
use crate::{Domain, Error, Tenant, TenantId, tokens};

/// The prefix of the tenant routes for path identification. Register them under it:
///
/// ```ignore
/// route.prefix(tenancy::middleware::PATH_ROUTES).middleware(require_tenant).group(|route| {
///     route.get("/invoices", invoices::index); // example.com/@acme/invoices
/// });
/// ```
///
/// [`identify_by_path`] moves each tenant path here, so the routes match it, and the URL helpers
/// in [`crate::url`] move it back.
pub const PATH_ROUTES: &str = "/_tenancy";

/// The tenant that [`identify_by_path`] read from the path, on the central domain it arrived on.
#[derive(Debug, Clone)]
struct PathTenant {
    id: TenantId,
    domain: Domain,
}

/// Global middleware for path identification. The tenant routes under [`PATH_ROUTES`] then answer
/// in two places:
///
/// - On a central domain, under a path that starts with `TENANCY_PATH_PREFIX` and the tenant id,
///   such as `/@acme/invoices`. A path with an invalid id gets 404, and so does [`PATH_ROUTES`]
///   itself. Other paths stay central.
/// - On a tenant domain, at every path, such as `acme.test/invoices`.
///
/// Unknown hosts pass through unchanged. The request keeps its URL (`request.path()`,
/// `request.url()`, and the Inertia page URL show `/@acme/invoices`). A redirect to a relative
/// path, such as `/login`, or to a route under [`PATH_ROUTES`] stays in the tenant.
#[middleware]
pub async fn identify_by_path(request: Request, next: Next) -> laravel::Result<Response> {
    let prefix = config().path_prefix.clone();
    if prefix.is_empty() {
        return Ok(next.run(request).await);
    }
    let Ok(domain) = Domain::parse(&request.origin()) else {
        return Ok(next.run(request).await);
    };
    let original = request.uri().clone();

    let central = is_central(&domain);
    let known_host = if central {
        false
    } else {
        tenant_of(&domain).await?.is_some()
    };
    let (inner, path_tenant) = if central {
        // The tenant routes answer only through a tenant path here.
        if after(original.path(), PATH_ROUTES).is_some() {
            laravel::abort!(404)
        }
        let Some(rest) = original.path().strip_prefix(prefix.as_str()) else {
            return Ok(next.run(request).await);
        };
        let end = rest.find('/').unwrap_or(rest.len());
        let Ok(id) = TenantId::new(&rest[..end]) else {
            laravel::abort!(404)
        };
        // `/@acme/` is the tenant's home, as `/@acme` is.
        let inner = match &rest[end..] {
            "/" => "",
            inner => inner,
        };
        (inner, Some(PathTenant { id, domain }))
    } else if known_host {
        let inner = match original.path() {
            "/" => "",
            path => path,
        };
        (inner, None)
    } else {
        return Ok(next.run(request).await);
    };
    let path = format!(
        "{PATH_ROUTES}{inner}{}",
        match original.query() {
            Some(query) => format!("?{query}"),
            None => String::new(),
        }
    );
    let tenant_root = match &path_tenant {
        Some(tenant) => format!("{prefix}{}", tenant.id),
        None => String::new(),
    };
    let origin = request.origin();

    let mut http = request.into_http();
    // Axum stores the URI as `OriginalUri` before any middleware runs, so `request.uri()` keeps
    // returning the path the client sent (`tests/paths.rs` checks it). The router matches the
    // rewritten one.
    *http.uri_mut() = path
        .parse()
        .expect("a path and query taken from a valid URI, after a valid path, are a valid URI");
    if let Some(path_tenant) = path_tenant {
        http.extensions_mut().insert(path_tenant);
    }

    let mut response = next.run(Request::from_http(http)).await;
    let app_origin = laravel::url::to("/").trim_end_matches('/').to_owned();
    for name in ["location", "x-inertia-location"] {
        let Some(Ok(location)) = response.headers().get(name).map(HeaderValue::to_str) else {
            continue;
        };
        if let Some(moved) = tenant_location(location, &[&origin, &app_origin], &prefix, &tenant_root)
            && let Ok(value) = moved.parse()
        {
            response.headers_mut().insert(name, value);
        }
    }
    Ok(response)
}

/// Where a redirect from a tenant path goes: a relative path outside `prefix` moves into the
/// tenant, and so does a route under [`PATH_ROUTES`] on one of `origins`. Everything else, such as
/// a central URL or another site, stays. On a tenant domain, `tenant_root` is empty, so only
/// [`PATH_ROUTES`] goes away.
fn tenant_location(location: &str, origins: &[&str], prefix: &str, tenant_root: &str) -> Option<String> {
    if location.starts_with('/') && !location.starts_with("//") {
        return (!location.starts_with(prefix)).then(|| format!("{tenant_root}{}", strip_path_routes(location)));
    }
    origins.iter().find_map(|origin| {
        let rest = after(location, origin)?;
        let inner = after(rest, PATH_ROUTES)?;
        Some(format!("{origin}{tenant_root}{inner}"))
    })
}

/// `path` without a leading [`PATH_ROUTES`].
pub(crate) fn strip_path_routes(path: &str) -> &str {
    after(path, PATH_ROUTES).unwrap_or(path)
}

/// The rest of `text` after `start`, if `start` ends at a path, query, or fragment.
fn after<'a>(text: &'a str, start: &str) -> Option<&'a str> {
    text.strip_prefix(start)
        .filter(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

/// How a request names its tenant, by path first, then by host.
enum Identified {
    Tenant(Box<Tenant>, Entry),
    Central,
    /// An unknown host.
    Unknown,
    /// A tenant path with no such tenant.
    UnknownPath,
}

async fn identify(request: &Request) -> crate::Result<Identified> {
    if let Some(path) = request.extension::<PathTenant>() {
        let tenant = Tenant::find(&path.id).await?;
        return Ok(match tenant {
            Some(tenant) => Identified::Tenant(Box::new(tenant), Entry::Path(path.domain.clone())),
            None => Identified::UnknownPath,
        });
    }
    Ok(match resolve(&request.origin()).await? {
        Resolution::Tenant(tenant, domain) => Identified::Tenant(tenant, Entry::Domain(domain)),
        Resolution::Central => Identified::Central,
        Resolution::Unknown => Identified::Unknown,
    })
}

/// Runs the route as the tenant of the path or host. Central and unknown hosts get 404.
#[middleware]
pub async fn require_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match identify(&request).await? {
        Identified::Tenant(tenant, entry) => enter_request(*tenant, Some(entry), request, next).await,
        Identified::Central | Identified::Unknown | Identified::UnknownPath => laravel::abort!(404),
    }
}

/// Runs the route as the tenant of the path or host, or without a tenant on central and unknown
/// hosts. A tenant path with no such tenant gets 404.
#[middleware]
pub async fn optional_tenant(request: Request, next: Next) -> laravel::Result<Response> {
    match identify(&request).await? {
        Identified::Tenant(tenant, entry) => enter_request(*tenant, Some(entry), request, next).await,
        Identified::Central | Identified::Unknown => run_central(request, next).await,
        Identified::UnknownPath => laravel::abort!(404),
    }
}

/// Runs the route without a tenant on central hosts. Tenant hosts, tenant paths, and unknown hosts
/// get 404.
#[middleware]
pub async fn central_only(request: Request, next: Next) -> laravel::Result<Response> {
    match identify(&request).await? {
        Identified::Central => run_central(request, next).await,
        Identified::Tenant(..) | Identified::Unknown | Identified::UnknownPath => laravel::abort!(404),
    }
}

/// Runs the rest of the request as `tenant`, for an application that identifies tenants in its
/// own way, such as by a header or a claim in a token. Call it from your own middleware once you
/// know the tenant:
///
/// ```ignore
/// #[middleware]
/// async fn tenant_from_header(request: Request, next: Next) -> laravel::Result<Response> {
///     let Some(id) = request.header("x-tenant").and_then(|id| TenantId::new(id).ok()) else {
///         laravel::abort!(404)
///     };
///     let tenant = Tenant::find(&id).await?.ok_or_else(|| laravel::abort(404))?;
///     tenancy::middleware::run_as(tenant, request, next).await
/// }
/// ```
///
/// It does what `require_tenant` does after identification: a tenant that is not ready gets 503,
/// the session is bound to the tenant, and [`crate::url`] builds URLs on the request's host. Your
/// middleware decides who may name which tenant.
pub async fn run_as(tenant: Tenant, request: Request, next: Next) -> laravel::Result<Response> {
    let entry = Domain::parse(&request.origin()).ok().map(Entry::Domain);
    enter_request(tenant, entry, request, next).await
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

async fn enter_request(
    tenant: Tenant,
    entry: Option<Entry>,
    request: Request,
    next: Next,
) -> laravel::Result<Response> {
    let context = match enter(&tenant, entry) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(location: &str) -> Option<String> {
        tenant_location(
            location,
            &["https://example.com", "http://127.0.0.1:8000"],
            "/@",
            "/@acme",
        )
    }

    #[test]
    fn redirects_inside_the_tenant_stay_in_it() {
        for (location, expected) in [
            ("/", "/@acme/"),
            ("/login", "/@acme/login"),
            ("/notes?page=2#top", "/@acme/notes?page=2#top"),
            ("/_tenancy", "/@acme"),
            ("/_tenancy/login", "/@acme/login"),
            ("https://example.com/_tenancy/login", "https://example.com/@acme/login"),
            ("https://example.com/_tenancy", "https://example.com/@acme"),
            (
                "http://127.0.0.1:8000/_tenancy/x?y=1",
                "http://127.0.0.1:8000/@acme/x?y=1",
            ),
        ] {
            assert_eq!(moved(location).as_deref(), Some(expected), "{location}");
        }
    }

    #[test]
    fn redirects_elsewhere_are_not_changed() {
        for location in [
            "/@acme/notes",
            "/@globex/notes",
            "//evil.test/_tenancy/x",
            "https://example.com/",
            "https://example.com/pricing",
            "https://example.com/_tenancyx",
            "https://example.com.evil.test/_tenancy/x",
            "https://evil.test/_tenancy/x",
            "notes",
            "",
        ] {
            assert_eq!(moved(location), None, "{location}");
        }
    }
}
