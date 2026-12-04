//! Absolute URLs on the active tenant's domain: the domain of the current request, or the
//! tenant's primary domain in jobs and commands, where `laravel::url` would use `APP_URL`.

use crate::{Domain, Error, Result, current};

/// `laravel::url::to(path)` on the tenant's domain.
pub async fn to(path: &str) -> Result<String> {
    rebase(laravel::url::to(path)).await
}

/// `laravel::url::route(handler, parameters)` on the tenant's domain.
pub async fn route<H, T>(handler: H, parameters: impl laravel::url::RouteParams) -> Result<String>
where
    H: laravel::routing::RouteHandler<T>,
{
    rebase(laravel::url::route(handler, parameters)?).await
}

async fn rebase(url: String) -> Result<String> {
    let domain = domain().await?;
    let origin = laravel::url::to("/");
    let scheme = origin.split_once("://").map_or("https", |(scheme, _)| scheme);
    let rest = url.strip_prefix(origin.as_str()).unwrap_or(&url);

    Ok(format!("{scheme}://{domain}{rest}"))
}

async fn domain() -> Result<Domain> {
    let context = current()?;
    if let Some(domain) = context.domain() {
        return Ok(domain.clone());
    }

    context
        .tenant()
        .primary_domain()
        .await?
        .ok_or_else(|| Error::Misconfigured(format!("tenant `{}` has no domain", context.id())))
}
