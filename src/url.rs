//! Absolute URLs on the active tenant's domain: the domain of the current request, or the
//! tenant's primary domain in jobs and commands, where `laravel::url` would use `APP_URL`.

use std::time::{SystemTime, UNIX_EPOCH};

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

/// `laravel::url::signed_route(handler, parameters)` on the tenant's domain. The signature covers
/// the tenant's host, so the URL fails on every other host, also on other tenants' hosts. Check it
/// with Laravel's `ValidateSignature` middleware on the tenant route.
pub async fn signed_route<H, T>(handler: H, parameters: impl laravel::url::RouteParams) -> Result<String>
where
    H: laravel::routing::RouteHandler<T>,
{
    sign(laravel::url::route(handler, parameters)?, None).await
}

/// [`signed_route`] that stops working at `expiration`, such as `30.minutes()`.
pub async fn temporary_signed_route<H, T>(
    handler: H,
    expiration: impl Into<laravel::time::Moment>,
    parameters: impl laravel::url::RouteParams,
) -> Result<String>
where
    H: laravel::routing::RouteHandler<T>,
{
    let expires = expiration.into().time();
    sign(laravel::url::route(handler, parameters)?, Some(expires)).await
}

async fn sign(url: String, expires: Option<SystemTime>) -> Result<String> {
    let url = rebase(url).await?;
    let (origin, path) = split_origin(&url);
    let mut path = if path.is_empty() {
        "/".to_owned()
    } else {
        path.to_owned()
    };
    let query = path.split_once('?').map_or("", |(_, query)| query);
    if query
        .split('&')
        .any(|part| matches!(part.split('=').next(), Some("signature" | "expires")))
    {
        return Err(Error::Misconfigured(
            "`signature` and `expires` are reserved in signed URLs: give the parameter another name".to_owned(),
        ));
    }
    if let Some(expires) = expires {
        let seconds = expires.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
        let separator = if path.contains('?') { '&' } else { '?' };
        path = format!("{path}{separator}expires={seconds}");
    }
    let app = laravel::config().section::<laravel::config::app::App>().clone();
    Ok(laravel_http::routing::signed::sign_path(&app, origin, &path)?)
}

/// `url` split into its origin, such as `https://acme.test`, and the rest.
fn split_origin(url: &str) -> (&str, &str) {
    let host = url.find("://").map_or(0, |scheme| scheme + 3);
    let end = url[host..].find(['/', '?', '#']).map_or(url.len(), |end| host + end);
    url.split_at(end)
}

/// Moves a URL on the application's origin to the tenant's domain. A URL on a different host,
/// such as `https://example.com/x`, stays as it is.
async fn rebase(url: String) -> Result<String> {
    let domain = domain().await?;
    let origin = laravel::url::to("/");
    Ok(rebase_onto(&url, origin.trim_end_matches('/'), &domain))
}

fn rebase_onto(url: &str, origin: &str, domain: &Domain) -> String {
    // The origin must end at a path, query, or fragment: `http://localhost` is not the origin of
    // `http://localhost.evil.com/x`.
    let Some(rest) = url
        .strip_prefix(origin)
        .filter(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
    else {
        return url.to_owned();
    };
    let scheme = origin.split_once("://").map_or("https", |(scheme, _)| scheme);

    format!("{scheme}://{domain}{rest}")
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

#[cfg(test)]
mod tests {
    use super::*;

    fn rebase(url: &str, origin: &str, domain: &str) -> String {
        rebase_onto(url, origin, &Domain::parse(domain).unwrap())
    }

    #[test]
    fn urls_on_the_app_origin_move_to_every_form_of_tenant_domain() {
        let cases = [
            ("acme.test", "https://acme.test/invoices/7"),
            ("app.eu.acme.example.com", "https://app.eu.acme.example.com/invoices/7"),
            ("acme.test:8080", "https://acme.test:8080/invoices/7"),
            ("ACME.test:443", "https://acme.test/invoices/7"),
            ("localhost", "https://localhost/invoices/7"),
            ("localhost:3000", "https://localhost:3000/invoices/7"),
            ("127.0.0.1", "https://127.0.0.1/invoices/7"),
            ("192.168.1.20:9000", "https://192.168.1.20:9000/invoices/7"),
        ];
        for (domain, expected) in cases {
            assert_eq!(
                rebase("https://app.example.com/invoices/7", "https://app.example.com", domain),
                expected
            );
        }
    }

    #[test]
    fn every_form_of_app_origin_is_replaced_entirely() {
        let cases = [
            ("http://localhost", "http://localhost/x", "http://acme.test/x"),
            ("http://localhost:8000", "http://localhost:8000/x", "http://acme.test/x"),
            ("http://127.0.0.1:8000", "http://127.0.0.1:8000/x", "http://acme.test/x"),
            ("https://example.com", "https://example.com/x", "https://acme.test/x"),
            (
                "https://www.example.com",
                "https://www.example.com/x",
                "https://acme.test/x",
            ),
        ];
        for (origin, url, expected) in cases {
            assert_eq!(rebase(url, origin, "acme.test"), expected, "{origin}");
        }
    }

    #[test]
    fn the_path_query_and_fragment_stay_as_they_are() {
        let origin = "https://app.example.com";
        assert_eq!(rebase(origin, origin, "acme.test"), "https://acme.test");
        assert_eq!(
            rebase("https://app.example.com/", origin, "acme.test"),
            "https://acme.test/"
        );
        assert_eq!(
            rebase("https://app.example.com?page=2", origin, "acme.test"),
            "https://acme.test?page=2"
        );
        assert_eq!(
            rebase("https://app.example.com#top", origin, "acme.test"),
            "https://acme.test#top"
        );
        assert_eq!(
            rebase(
                "https://app.example.com/a/b%20c?next=https://app.example.com/x#f",
                origin,
                "acme.test:8080"
            ),
            "https://acme.test:8080/a/b%20c?next=https://app.example.com/x#f"
        );
    }

    #[test]
    fn urls_on_other_hosts_are_not_changed() {
        let origin = "http://localhost";
        for url in [
            "https://evil.test/x",
            "http://localhost.evil.test/x",
            "http://localhost:8000/x",
            "http://localhostx/x",
            "https://localhost/x",
            "//evil.test/x",
            "/relative",
            "",
        ] {
            assert_eq!(rebase(url, origin, "acme.test"), url);
        }
    }

    #[test]
    fn urls_split_into_origin_and_rest() {
        assert_eq!(split_origin("https://acme.test/a?b=1"), ("https://acme.test", "/a?b=1"));
        assert_eq!(split_origin("http://acme.test:8080?x"), ("http://acme.test:8080", "?x"));
        assert_eq!(split_origin("https://acme.test"), ("https://acme.test", ""));
        assert_eq!(split_origin("https://acme.test#top"), ("https://acme.test", "#top"));
    }

    #[test]
    fn an_origin_without_a_scheme_gets_https() {
        assert_eq!(rebase("localhost/x", "localhost", "acme.test"), "https://acme.test/x");
    }
}
