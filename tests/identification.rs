//! Identifying the tenant from the request. Each test sends requests that try to reach the wrong
//! tenant, keep a tenant after the request, or carry one tenant's state to another.

mod common;

use common::{bare_tenant, cleanup, current_database, insert_note, note_count, setup_central, tenant, unique_id};
use laravel::db;
use laravel::queue::{IntoMiddleware, Queueable, job};
use laravel::testing::prelude::*;
use tenancy::middleware::{CENTRAL_SESSION, SESSION_KEY, central_only, optional_tenant, require_tenant};
use tenancy::{Domain, Tenant, TenantId, try_current};

async fn whoami() -> laravel::Result<String> {
    Ok(match try_current() {
        Some(context) => format!("{}@{}", context.id(), current_database().await?),
        None => "central".to_owned(),
    })
}

async fn domain() -> String {
    try_current()
        .and_then(|context| context.domain().map(ToString::to_string))
        .unwrap_or_default()
}

async fn urls() -> laravel::Result<String> {
    Ok(format!(
        "{} {}",
        tenancy::url::to("/invoices/7").await?,
        tenancy::url::route(domain, ()).await?
    ))
}

async fn session_owner(session: Session) -> String {
    session.get::<String>(SESSION_KEY).unwrap_or_default()
}

/// A logout that empties the session and then stores new data, as a login after it would.
async fn invalidate_session(session: Session) -> laravel::Result<String> {
    session.invalidate()?;
    session.put("cart", "full");
    Ok("invalidated".to_owned())
}

async fn flush_session(session: Session) -> String {
    session.flush();
    session.put("cart", "full");
    "flushed".to_owned()
}

async fn context_tenant() -> String {
    laravel::context::get::<String>("tenant").unwrap_or_else(|| "none".to_owned())
}

async fn write_note() -> laravel::Result<String> {
    insert_note("from a request").await?;
    Ok("written".to_owned())
}

async fn api_whoami() -> laravel::Result<String> {
    whoami().await
}

async fn boom() -> String {
    panic!("a bug in a tenant handler")
}

fn routes(builder: laravel::foundation::ApplicationBuilder) -> Application {
    builder
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.middleware(require_tenant).group(|route| {
                    route.get("/whoami", whoami);
                    route.get("/domain", domain);
                    route.get("/urls", urls);
                    route.get("/session", session_owner);
                    route.post("/session/invalidate", invalidate_session);
                    route.post("/session/flush", flush_session);
                    route.get("/context", context_tenant);
                    route.post("/notes", write_note);
                    route.get("/boom", boom);
                });
                route.middleware(optional_tenant).group(|route| {
                    route.get("/maybe", whoami);
                });
                route.middleware(central_only).group(|route| {
                    route.get("/central", whoami);
                    route.get("/central/context", context_tenant);
                });
            });
            routing.api(|route| {
                route.middleware(require_tenant).group(|route| {
                    route.get("/whoami", api_whoami);
                });
                route.middleware(central_only).group(|route| {
                    route.get("/central", api_whoami);
                });
            });
        })
        .create()
}

fn create() -> Application {
    routes(common::configure())
}

/// Caches resolved hosts for a minute, as production does.
fn create_cached() -> Application {
    routes(common::configure().with_env("TENANCY_RESOLVER_TTL_SECONDS", "60"))
}

fn host(tenant: &Tenant) -> String {
    format!("{}.test", tenant.id)
}

fn whoami_of(tenant: &Tenant) -> String {
    format!("{}@{}", tenant.id, tenant.database_name())
}

async fn body(app: &Application, path: &str, host: &str) -> String {
    let response = app.get(path).header("host", host).await;
    response.assert_ok();
    response.text().clone()
}

#[laravel::test(app = create)]
async fn the_host_selects_the_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    assert_eq!(body(&app, "/whoami", &host(&a)).await, whoami_of(&a));
    assert_eq!(body(&app, "/whoami", &host(&b)).await, whoami_of(&b));
    assert_eq!(body(&app, "/maybe", &host(&a)).await, whoami_of(&a));
    assert_eq!(body(&app, "/domain", &host(&a)).await, host(&a));

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn every_spelling_of_a_tenant_host_reaches_that_tenant(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    let name = host(&acme);

    for spelling in [
        name.clone(),
        name.to_uppercase(),
        format!("{name}."),
        format!("{name}:80"),
        format!("{name}:443"),
    ] {
        assert_eq!(body(&app, "/whoami", &spelling).await, whoami_of(&acme), "{spelling}");
        // The context holds the normalized domain, not the raw header.
        assert_eq!(body(&app, "/domain", &spelling).await, name, "{spelling}");
    }

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn hosts_that_only_resemble_a_tenant_host_get_no_tenant(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    let name = host(&acme);

    for lookalike in [
        format!("x{name}"),
        format!("www.{name}"),
        format!("{name}.evil.test"),
        format!("{name}x"),
        format!("{name}:8080"),
        format!("{name}.."),
        format!("{}.test", acme.id.as_str().replace('-', "_")),
        "nobody.test".to_owned(),
        "127.0.0.1".to_owned(),
        "localhost".to_owned(),
    ] {
        app.get("/whoami").header("host", &lookalike).await.assert_not_found();
        assert_eq!(body(&app, "/maybe", &lookalike).await, "central", "{lookalike}");
    }

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn malformed_host_headers_get_no_tenant(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    let name = host(&acme);

    for malformed in [
        format!("user@{name}"),
        format!("{name},{name}"),
        format!("{name} {name}"),
        format!("{name}:99999"),
        format!("{name}:"),
        "[::1]:8080".to_owned(),
        String::new(),
    ] {
        let response = app.get("/whoami").header("host", &malformed).await;
        assert!(
            response.status().is_client_error(),
            "`{malformed}` got {}",
            response.status()
        );
    }

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn domains_with_ports_and_ip_addresses_match_exactly(app: Application) {
    setup_central().await;
    let acme = bare_tenant("acme").await;
    let n = std::process::id() % 250;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let ip = format!("10.{n}.{}.{}", nanos % 250, (nanos / 250) % 250);
    let port = 1024 + nanos % 60000;
    let dev = format!("{}.localhost:{port}", acme.id);
    let ip_with_port = format!("{ip}:{port}");
    for domain in [&dev, &ip, &ip_with_port] {
        acme.add_domain(&Domain::parse(domain).unwrap()).await.unwrap();
    }

    for matching in [dev.clone(), ip.clone(), format!("{ip}:80"), ip_with_port.clone()] {
        assert_eq!(body(&app, "/whoami", &matching).await, whoami_of(&acme), "{matching}");
    }
    for other in [
        format!("{}.localhost", acme.id),
        format!("{}.localhost:{}", acme.id, port + 1),
        format!("{ip}:{}", port + 1),
    ] {
        app.get("/whoami").header("host", &other).await.assert_not_found();
    }
    // URLs keep the port of the host the request came in on.
    let urls = body(&app, "/urls", &dev).await;
    assert_eq!(urls, format!("http://{dev}/invoices/7 http://{dev}/domain"));

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn forwarded_host_headers_are_ignored_without_trusted_proxies(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    for header in ["x-forwarded-host", "forwarded", "x-original-host", "x-host"] {
        let value = if header == "forwarded" {
            format!("host={}", host(&b))
        } else {
            host(&b)
        };
        let response = app.get("/whoami").header("host", host(&a)).header(header, &value).await;
        assert_eq!(response.assert_ok().text(), whoami_of(&a), "{header}");

        app.get("/whoami")
            .header("host", "central.test")
            .header(header, &value)
            .await
            .assert_not_found();
    }

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn unknown_and_central_hosts_get_no_tenant(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    app.get("/whoami")
        .header("host", "nobody.test")
        .await
        .assert_not_found();
    app.get("/whoami")
        .header("host", "central.test")
        .await
        .assert_not_found();
    app.get("/whoami")
        .header("host", "CENTRAL.test:443")
        .await
        .assert_not_found();

    assert_eq!(body(&app, "/maybe", "central.test").await, "central");
    assert_eq!(body(&app, "/maybe", "nobody.test").await, "central");
    assert_eq!(body(&app, "/central", "central.test").await, "central");
    assert_eq!(body(&app, "/central", "Central.Test.").await, "central");
    app.get("/central").header("host", host(&acme)).await.assert_not_found();
    app.get("/central")
        .header("host", "nobody.test")
        .await
        .assert_not_found();

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn tenants_that_are_not_ready_get_503_and_no_scope(app: Application) {
    setup_central().await;
    for status in ["pending", "failed"] {
        let id = unique_id(status);
        common::insert_tenant_row(id.as_str(), status, &format!("tenancy_test_{id}")).await;
        let tenant = Tenant::find_or_fail(&id).await.unwrap();
        tenant
            .add_domain(&Domain::parse(&host(&tenant)).unwrap())
            .await
            .unwrap();

        app.get("/whoami")
            .header("host", host(&tenant))
            .await
            .assert_status(503);
        app.get("/maybe").header("host", host(&tenant)).await.assert_status(503);
        app.post("/notes")
            .header("host", host(&tenant))
            .await
            .assert_status(503);

        common::delete_tenant_row(id.as_str()).await;
    }
}

#[laravel::test(app = create)]
async fn a_tenant_with_an_unsafe_database_name_gets_a_server_error_not_a_connection(app: Application) {
    setup_central().await;
    let id = unique_id("tampered");
    common::insert_tenant_row(id.as_str(), "ready", "tenancy_test_central; DROP").await;
    let tampered = Tenant::find_or_fail(&id).await.unwrap();
    tampered
        .add_domain(&Domain::parse(&host(&tampered)).unwrap())
        .await
        .unwrap();

    let response = app.get("/whoami").header("host", host(&tampered)).await;
    response.assert_server_error();
    assert!(
        response.text().contains("is not a safe database name"),
        "{}",
        response.text()
    );

    common::delete_tenant_row(id.as_str()).await;
}

#[laravel::test(app = create_cached)]
async fn a_cached_host_of_a_deleted_tenant_stops_resolving(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    assert_eq!(body(&app, "/whoami", &host(&acme)).await, whoami_of(&acme));
    // Remove the registry row behind the resolver cache's back.
    common::delete_tenant_row(acme.id.as_str()).await;

    app.get("/whoami").header("host", host(&acme)).await.assert_not_found();
    app.get("/whoami").header("host", host(&acme)).await.assert_not_found();

    tenancy::database::drop(&acme).await.unwrap();
}

#[laravel::test(app = create_cached)]
async fn a_moved_domain_follows_its_new_tenant_at_once(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, bare_tenant("b").await);
    let domain = Domain::parse(&host(&a)).unwrap();

    assert_eq!(body(&app, "/whoami", domain.as_str()).await, whoami_of(&a));
    a.remove_domain(&domain).await.unwrap();
    app.get("/whoami")
        .header("host", domain.as_str())
        .await
        .assert_not_found();
    b.add_domain(&domain).await.unwrap();
    assert_eq!(body(&app, "/whoami", domain.as_str()).await, whoami_of(&b));

    // Deleting the tenant forgets its hosts too.
    tenancy::provision::delete(b).await.unwrap();
    app.get("/whoami")
        .header("host", domain.as_str())
        .await
        .assert_not_found();

    cleanup([a]).await;
}

#[laravel::test(app = create)]
async fn a_session_of_another_owner_is_replaced_by_a_fresh_one(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    app.get("/session")
        .header("host", host(&a))
        .await
        .assert_ok()
        .assert_see(a.id.as_str())
        .assert_session_has(SESSION_KEY, a.id.as_str());

    // A's session replayed on b's host, on every kind of tenant route: b gets a fresh session.
    let stolen = json!({ SESSION_KEY: a.id.as_str(), "user_id": 1, "secret": "of a" });
    for response in [
        app.get("/session")
            .header("host", host(&b))
            .with_session(stolen.clone())
            .await,
        app.get("/maybe")
            .header("host", host(&b))
            .with_session(stolen.clone())
            .await,
        app.post("/notes")
            .header("host", host(&b))
            .with_session(stolen.clone())
            .await,
    ] {
        response
            .assert_ok()
            .assert_session_has(SESSION_KEY, b.id.as_str())
            .assert_session_missing("user_id")
            .assert_session_missing("secret");
    }
    assert_eq!(
        tenancy::run(&b, note_count()).await.unwrap().unwrap(),
        1,
        "the write went to b"
    );
    assert_eq!(tenancy::run(&a, note_count()).await.unwrap().unwrap(), 0);

    // On its own host, the session stays as it is.
    app.get("/session")
        .header("host", host(&a))
        .with_session(stolen.clone())
        .await
        .assert_ok()
        .assert_session_has("secret", "of a");

    // A tenant session on a central host, and a central session on a tenant host, start fresh too.
    app.get("/central")
        .header("host", "central.test")
        .with_session(stolen)
        .await
        .assert_ok()
        .assert_session_has(SESSION_KEY, CENTRAL_SESSION)
        .assert_session_missing("secret");
    let central = json!({ SESSION_KEY: CENTRAL_SESSION, "secret": "of central" });
    app.get("/session")
        .header("host", host(&a))
        .with_session(central.clone())
        .await
        .assert_ok()
        .assert_session_has(SESSION_KEY, a.id.as_str())
        .assert_session_missing("secret");
    app.get("/central")
        .header("host", "central.test")
        .with_session(central)
        .await
        .assert_ok()
        .assert_session_has("secret", "of central");

    // An unbound session, such as a new one, is bound as it is.
    app.get("/session")
        .header("host", host(&b))
        .with_session(json!({ "theme": "dark" }))
        .await
        .assert_ok()
        .assert_session_has(SESSION_KEY, b.id.as_str())
        .assert_session_has("theme", "dark");

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn the_request_context_carries_the_tenant_only_for_that_request(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    assert_eq!(body(&app, "/context", &host(&acme)).await, acme.id.as_str());
    assert_eq!(body(&app, "/central/context", "central.test").await, "none");
    assert_eq!(body(&app, "/central", "central.test").await, "central");
    assert!(try_current().is_none(), "the test itself never had a tenant");

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn a_panicking_handler_leaves_no_tenant_behind(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    app.get("/boom").header("host", host(&a)).await.assert_server_error();

    assert_eq!(body(&app, "/whoami", &host(&b)).await, whoami_of(&b));
    assert_eq!(body(&app, "/central", "central.test").await, "central");
    assert!(try_current().is_none());

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn writes_from_a_request_land_in_the_tenant_of_the_host(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    app.post("/notes").header("host", host(&a)).await.assert_ok();
    app.post("/notes").header("host", host(&a)).await.assert_ok();
    app.post("/notes").header("host", host(&b)).await.assert_ok();
    app.post("/notes")
        .header("host", "nobody.test")
        .await
        .assert_not_found();

    assert_eq!(tenancy::run(&a, note_count()).await.unwrap().unwrap(), 2);
    assert_eq!(tenancy::run(&b, note_count()).await.unwrap().unwrap(), 1);

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn concurrent_requests_for_many_tenants_never_cross(app: Application) {
    setup_central().await;
    let tenants = futures::future::join_all((0..4).map(|_| tenant("busy"))).await;

    let requests = (0..60).map(|i| {
        let tenant = &tenants[i % tenants.len()];
        let app = &app;
        async move {
            let response = app.get("/whoami").header("host", host(tenant)).await;
            (response.assert_ok().text().clone(), whoami_of(tenant))
        }
    });
    for (seen, expected) in futures::future::join_all(requests).await {
        assert_eq!(seen, expected);
    }

    cleanup(tenants).await;
}

#[laravel::test(app = create)]
async fn removed_domains_stop_resolving(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    let domain = Domain::parse(&host(&acme)).unwrap();

    app.get("/whoami").header("host", host(&acme)).await.assert_ok();
    acme.remove_domain(&domain).await.unwrap();
    app.get("/whoami").header("host", host(&acme)).await.assert_not_found();

    cleanup([acme]).await;
}

/// Writes a note as its tenant.
#[derive(Debug, Queueable)]
pub(crate) struct RecordNote {
    tenant: TenantId,
    body: String,
}

#[job]
impl RecordNote {
    fn middleware(&self) -> impl IntoMiddleware {
        tenancy::jobs::scoped(self.tenant.clone())
    }

    async fn handle(self) -> laravel::Result<()> {
        assert_eq!(tenancy::current()?.id(), &self.tenant);
        db::table("notes").insert(db::values! { body: self.body }).await?;
        Ok(())
    }
}

/// Writes a note without `jobs::scoped`.
#[derive(Debug, Queueable)]
pub(crate) struct ForgotTheTenant {
    body: String,
}

#[job]
impl ForgotTheTenant {
    async fn handle(self) -> laravel::Result<()> {
        db::table("notes").insert(db::values! { body: self.body }).await?;
        Ok(())
    }
}

#[laravel::test(app = create)]
async fn jobs_run_as_their_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    app.job(RecordNote {
        tenant: a.id.clone(),
        body: "from a job".to_owned(),
    })
    .await
    .assert_succeeded();

    assert_eq!(tenancy::run(&a, note_count()).await.unwrap().unwrap(), 1);
    assert_eq!(tenancy::run(&b, note_count()).await.unwrap().unwrap(), 0);

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn jobs_without_a_tenant_fail_instead_of_writing_elsewhere(app: Application) {
    setup_central().await;

    app.job(ForgotTheTenant {
        body: "lost".to_owned(),
    })
    .await
    .assert_failed();
}

#[laravel::test(app = create)]
async fn jobs_for_missing_or_unready_tenants_fail(app: Application) {
    setup_central().await;

    app.job(RecordNote {
        tenant: unique_id("ghost"),
        body: "lost".to_owned(),
    })
    .await
    .assert_failed();

    let id = unique_id("pending");
    common::insert_tenant_row(id.as_str(), "pending", &format!("tenancy_test_{id}")).await;
    app.job(RecordNote {
        tenant: id.clone(),
        body: "lost".to_owned(),
    })
    .await
    .assert_failed();
    common::delete_tenant_row(id.as_str()).await;
}

#[laravel::test(app = create)]
async fn routes_without_a_session_still_get_their_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    // API routes don't start a session, so there's nothing to bind; the host still decides.
    let response = app.get("/api/whoami").header("host", host(&a)).await;
    response.assert_ok();
    assert_eq!(response.text(), whoami_of(&a));
    let response = app.get("/api/whoami").header("host", host(&b)).await;
    assert_eq!(response.text(), whoami_of(&b));
    app.get("/api/whoami")
        .header("host", "central.test")
        .await
        .assert_not_found();
    // A central API route has no session either.
    let response = app.get("/api/central").header("host", "central.test").await;
    response.assert_ok();
    assert_eq!(response.text(), "central");

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn a_session_stays_bound_after_the_handler_empties_it(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    for path in ["/session/invalidate", "/session/flush"] {
        let response = app
            .post(path)
            .header("host", host(&a))
            .with_session(json!({ SESSION_KEY: a.id.as_str(), "role": "admin" }))
            .await;
        response
            .assert_ok()
            .assert_session_has("cart", "full")
            .assert_session_has(SESSION_KEY, a.id.as_str());
    }

    // What the emptied session now holds is still bound to a: b's host empties it.
    app.get("/session")
        .header("host", host(&b))
        .with_session(json!({ SESSION_KEY: a.id.as_str(), "cart": "full" }))
        .await
        .assert_ok()
        .assert_session_has(SESSION_KEY, b.id.as_str())
        .assert_session_missing("cart");

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn a_session_binding_that_is_not_the_exact_owner_starts_a_fresh_session(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    for binding in [
        json!(""),
        json!(acme.id.as_str().to_uppercase()),
        json!(format!(" {}", acme.id)),
        json!(CENTRAL_SESSION),
        json!(1),
        json!(null),
        json!([acme.id.as_str()]),
        json!({ "id": acme.id.as_str() }),
    ] {
        app.get("/session")
            .header("host", host(&acme))
            .with_session(json!({ SESSION_KEY: binding.clone(), "secret": "x" }))
            .await
            .assert_ok()
            .assert_session_has(SESSION_KEY, acme.id.as_str())
            .assert_session_missing("secret");
    }

    cleanup([acme]).await;
}

#[laravel::test(app = create)]
async fn refusals_never_name_another_tenant_or_its_database(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    let pending = unique_id("pending");
    let pending_database = format!("tenancy_test_{pending}");
    common::insert_tenant_row(pending.as_str(), "pending", &pending_database).await;
    let pending_tenant = Tenant::find_or_fail(&pending).await.unwrap();
    let pending_host = host(&pending_tenant);
    pending_tenant
        .add_domain(&Domain::parse(&pending_host).unwrap())
        .await
        .unwrap();

    let replayed = app
        .get("/whoami")
        .header("host", host(&b))
        .with_session(json!({ SESSION_KEY: a.id.as_str() }))
        .await;
    replayed.assert_ok();
    let lookalike = app.get("/whoami").header("host", format!("www.{}", host(&a))).await;
    lookalike.assert_not_found();
    let not_ready = app.get("/whoami").header("host", &pending_host).await;
    not_ready.assert_status(503);

    for (response, secrets) in [
        (&replayed, [a.id.to_string(), a.database_name()]),
        (&lookalike, [a.id.to_string(), a.database_name()]),
        (&not_ready, [pending_database.clone(), "status: pending".to_owned()]),
    ] {
        for secret in secrets {
            assert!(!response.text().contains(&secret), "{secret} in {}", response.text());
        }
    }

    common::delete_tenant_row(pending.as_str()).await;
    cleanup([a, b]).await;
}

fn create_with_odd_central_domains() -> Application {
    routes(common::configure().with_env(
        "TENANCY_CENTRAL_DOMAINS",
        " Admin-Central.Test. ,ops.test:8080,,*.wild.test,https://Portal.Test:443/login",
    ))
}

#[laravel::test(app = create_with_odd_central_domains)]
async fn central_domains_in_the_config_are_normalized_like_hosts(app: Application) {
    setup_central().await;
    let acme = bare_tenant("acme").await;

    for central in [
        "admin-central.test",
        "ADMIN-CENTRAL.TEST.",
        "ops.test:8080",
        "portal.test",
    ] {
        assert_eq!(body(&app, "/central", central).await, "central", "{central}");
        app.get("/whoami").header("host", central).await.assert_not_found();
        let claimed = acme.add_domain(&Domain::parse(central).unwrap()).await;
        assert!(
            matches!(claimed, Err(tenancy::Error::DomainTaken(_))),
            "{central}: {claimed:?}"
        );
    }
    // Only the exact entries are central: another port, and an invalid wildcard entry, are not.
    for other in ["ops.test", "ops.test:8081", "x.wild.test", "central.test"] {
        app.get("/central").header("host", other).await.assert_not_found();
    }
    assert_eq!(acme.domains().await.unwrap(), Vec::<Domain>::new());

    cleanup([acme]).await;
}

#[laravel::test(app = create_cached)]
async fn a_domain_that_moves_during_lookups_is_never_cached_for_its_old_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, bare_tenant("b").await);
    let domain = Domain::parse(&host(&a)).unwrap();

    for round in 0..12 {
        let (from, to) = if round % 2 == 0 { (&a, &b) } else { (&b, &a) };
        // Lookups start before, during, and after the move.
        let lookups = futures::future::join_all((0..12).map(|i| {
            let app = &app;
            let domain = &domain;
            async move {
                for _ in 0..i {
                    tokio::task::yield_now().await;
                }
                app.get("/api/whoami").header("host", domain.as_str()).await;
            }
        }));
        let moved = async {
            from.remove_domain(&domain).await.unwrap();
            to.add_domain(&domain).await.unwrap();
        };
        tokio::join!(lookups, moved);

        let response = app.get("/api/whoami").header("host", domain.as_str()).await;
        assert_eq!(response.text(), whoami_of(to), "round {round}: {}", response.status());
    }

    cleanup([a, b]).await;
}
