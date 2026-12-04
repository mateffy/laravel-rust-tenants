//! Signed tenant URLs and tenant tokens. Each test tries to use one tenant's URL or token for a
//! different tenant, a different purpose, a second time, or after it should stop working.

mod common;

use std::time::Duration;

use common::{cleanup, current_database, setup_central, tenant, unique_id};
use laravel::http::middleware::ValidateSignature;
use laravel::testing::prelude::*;
use laravel::time::ToSpan;
use tenancy::middleware::{require_tenant, signed_tenant};
use tenancy::provision::{self, NewTenant};
use tenancy::{Error, Tenant, run, tokens, try_current};

async fn whoami() -> laravel::Result<String> {
    Ok(match try_current() {
        Some(context) => format!("{}@{}", context.id(), current_database().await?),
        None => "central".to_owned(),
    })
}

async fn invoice(Params(id): Params<u64>) -> laravel::Result<String> {
    Ok(format!("invoice {id} of {}", whoami().await?))
}

async fn home() -> laravel::Result<String> {
    whoami().await
}

async fn webhook() -> laravel::Result<String> {
    whoami().await
}

/// The tenant side of a login handoff: redeems the token on the tenant's own host.
async fn handoff(Params(token): Params<String>) -> laravel::Result<String> {
    match tokens::redeem_here(&token, "login").await {
        Ok(redeemed) => Ok(format!("user {}", redeemed.payload["user"])),
        Err(Error::InvalidToken) => laravel::abort!(403),
        Err(error) => Err(error.into()),
    }
}

fn create() -> Application {
    common::configure()
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.middleware(require_tenant).group(|route| {
                    route.get("/invoices/{invoice}", invoice).middleware(ValidateSignature);
                    route.get("/", home).middleware(ValidateSignature);
                    route.get("/handoff/{token}", handoff);
                });
            });
            routing.api(|route| {
                route
                    .get("/webhooks/stripe/{tenant_token}", webhook)
                    .middleware(signed_tenant("webhook:stripe"));
            });
        })
        .create()
}

fn host(tenant: &Tenant) -> String {
    format!("{}.test", tenant.id)
}

fn whoami_of(tenant: &Tenant) -> String {
    format!("{}@{}", tenant.id, tenant.database_name())
}

/// The path and query of an absolute URL, as a browser requests it: `http://host?x` is `/?x`.
fn path_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = &rest[rest.find(['/', '?']).unwrap_or(rest.len())..];
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    }
}

#[laravel::test(app = create)]
async fn a_signed_url_works_only_on_its_own_tenant_host(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    let url = run(&a, tenancy::url::signed_route(invoice, 7)).await.unwrap().unwrap();
    assert!(url.contains(&format!("://{}/invoices/7?signature=", host(&a))), "{url}");
    let path = path_of(&url);

    app.get(&path)
        .header("host", host(&a))
        .await
        .assert_ok()
        .assert_see(&format!("invoice 7 of {}", whoami_of(&a)));
    // The same path and signature on b's host, or on a central host.
    app.get(&path).header("host", host(&b)).await.assert_forbidden();
    app.get(&path).header("host", "central.test").await.assert_not_found();
    // A changed parameter or a removed signature.
    app.get(path.replace("/7?", "/8?"))
        .header("host", host(&a))
        .await
        .assert_forbidden();
    app.get("/invoices/7").header("host", host(&a)).await.assert_forbidden();

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn a_temporary_signed_url_stops_working(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    let url = run(&acme, tenancy::url::temporary_signed_route(invoice, 30.minutes(), 7))
        .await
        .unwrap()
        .unwrap();
    assert!(url.contains("expires="), "{url}");
    let path = path_of(&url);
    app.get(&path).header("host", host(&acme)).await.assert_ok();

    app.travel(31.minutes());
    app.get(&path).header("host", host(&acme)).await.assert_forbidden();
    // A later `expires` value doesn't extend it: the signature covers it.
    let extended = path.replacen("expires=", "expires=9", 1);
    app.get(&extended).header("host", host(&acme)).await.assert_forbidden();

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn signed_urls_need_a_tenant(_app: Application) {
    setup_central().await;
    assert!(matches!(
        tenancy::url::signed_route(invoice, 7).await,
        Err(Error::NoTenant)
    ));
}

#[laravel::test(app = create)]
async fn a_webhook_token_runs_the_central_route_as_its_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    let token_a = tokens::issue(&a, "webhook:stripe").to_token().unwrap();
    let token_b = tokens::issue(&b, "webhook:stripe").to_token().unwrap();
    for (token, tenant) in [(&token_a, &a), (&token_b, &b)] {
        let response = app
            .get(format!("/api/webhooks/stripe/{token}"))
            .header("host", "central.test")
            .await;
        response.assert_ok();
        assert_eq!(response.text(), whoami_of(tenant));
    }
    // A webhook token works many times.
    app.get(format!("/api/webhooks/stripe/{token_a}"))
        .header("host", "central.test")
        .await
        .assert_ok();

    // Another purpose, a tampered token, and garbage get 404, with no tenant named.
    let login = tokens::issue(&a, "login").to_token().unwrap();
    let mut tampered = token_a.clone().into_bytes();
    let middle = tampered.len() / 2;
    tampered[middle] = if tampered[middle] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).unwrap();
    for token in [login, tampered, "garbage".to_owned(), "x".repeat(400)] {
        let response = app
            .get(format!("/api/webhooks/stripe/{token}"))
            .header("host", "central.test")
            .await;
        response.assert_not_found();
        assert!(!response.text().contains(a.id.as_str()));
    }

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn revoked_tokens_and_tokens_of_a_deleted_tenant_stop_working(app: Application) {
    setup_central().await;
    let mut acme = tenant("acme").await;
    let old = tokens::issue(&acme, "webhook:stripe").to_token().unwrap();
    app.get(format!("/api/webhooks/stripe/{old}"))
        .header("host", "central.test")
        .await
        .assert_ok();

    // Revocation covers tokens of the same second, so wait for the next second for a new token.
    acme.revoke_tokens().await.unwrap();
    app.get(format!("/api/webhooks/stripe/{old}"))
        .header("host", "central.test")
        .await
        .assert_not_found();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let new = tokens::issue(&acme, "webhook:stripe").to_token().unwrap();
    app.get(format!("/api/webhooks/stripe/{new}"))
        .header("host", "central.test")
        .await
        .assert_ok();

    // A deleted tenant, and a later tenant with the same id, reject the old tenant's tokens.
    provision::delete(acme.clone()).await.unwrap();
    app.get(format!("/api/webhooks/stripe/{new}"))
        .header("host", "central.test")
        .await
        .assert_not_found();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let reborn = provision::create(NewTenant::new(acme.id.clone(), "reborn"))
        .await
        .unwrap();
    app.get(format!("/api/webhooks/stripe/{new}"))
        .header("host", "central.test")
        .await
        .assert_not_found();

    cleanup([reborn]).await;
}

#[laravel::test(app = create)]
async fn an_oauth_state_token_names_its_tenant_and_expires(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    let state = tokens::issue(&acme, "oauth")
        .payload(serde_json::json!({ "return_to": "/dashboard" }))
        .expires_in(Duration::from_secs(600))
        .to_token()
        .unwrap();
    // The central callback: no tenant scope, the state names the tenant.
    let redeemed = tokens::redeem(&state, "oauth").await.unwrap();
    assert_eq!(redeemed.tenant.id, acme.id);
    assert_eq!(redeemed.payload["return_to"], "/dashboard");
    assert!(
        tokens::redeem(&state, "oauth").await.is_ok(),
        "a reusable token works again"
    );
    assert!(matches!(
        tokens::redeem(&state, "login").await,
        Err(Error::InvalidToken)
    ));

    app.travel(11.minutes());
    assert!(matches!(
        tokens::redeem(&state, "oauth").await,
        Err(Error::InvalidToken)
    ));

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn a_login_handoff_works_once_and_only_on_its_tenant_host(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    let issue = || {
        tokens::issue(&a, "login")
            .payload(serde_json::json!({ "user": 42 }))
            .expires_in(Duration::from_secs(60))
            .once()
            .to_token()
            .unwrap()
    };

    // On another tenant's host the token is refused, and it is not used up there.
    let token = issue();
    app.get(format!("/handoff/{token}"))
        .header("host", host(&b))
        .await
        .assert_forbidden();
    app.get(format!("/handoff/{token}"))
        .header("host", host(&a))
        .await
        .assert_ok()
        .assert_see("user 42");
    // A second use, also on the right host, is refused.
    app.get(format!("/handoff/{token}"))
        .header("host", host(&a))
        .await
        .assert_forbidden();

    // Ten requests race for one token: exactly one wins.
    let token = issue();
    let path = format!("/handoff/{token}");
    let responses =
        futures::future::join_all((0..10).map(|_| app.get(&path).header("host", host(&a)).into_future())).await;
    assert_eq!(
        responses
            .iter()
            .filter(|response| response.status().is_success())
            .count(),
        1
    );

    // An expired handoff.
    let token = issue();
    app.travel(2.minutes());
    app.get(format!("/handoff/{token}"))
        .header("host", host(&a))
        .await
        .assert_forbidden();

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn tokens_need_a_ready_tenant_and_single_use_tokens_need_an_expiry(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    assert!(matches!(
        tokens::issue(&acme, "login").once().to_token(),
        Err(Error::Misconfigured(_))
    ));

    let id = unique_id("pending");
    common::insert_tenant_row(id.as_str(), "pending", &format!("tenancy_test_{id}")).await;
    let pending = Tenant::find_or_fail(&id).await.unwrap();
    let token = tokens::issue(&pending, "webhook:stripe").to_token().unwrap();
    assert!(matches!(
        tokens::redeem(&token, "webhook:stripe").await,
        Err(Error::InvalidToken)
    ));
    assert!(matches!(
        tokens::redeem_here(&token, "webhook:stripe").await,
        Err(Error::NoTenant)
    ));

    common::delete_tenant_row(id.as_str()).await;
    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn the_root_url_can_be_signed_and_reserved_names_are_refused(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    let url = run(&acme, tenancy::url::signed_route(home, ())).await.unwrap().unwrap();
    app.get(path_of(&url)).header("host", host(&acme)).await.assert_ok();

    for name in ["signature", "expires"] {
        let result = run(&acme, tenancy::url::signed_route(home, [(name, "1")]))
            .await
            .unwrap();
        assert!(matches!(result, Err(Error::Misconfigured(_))), "{name}");
    }

    cleanup([acme]).await;
}
