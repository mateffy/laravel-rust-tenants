//! Identifying the tenant from the path, such as `central.test/@acme/whoami`. Each test sends
//! requests that try to reach a tenant through a path it doesn't own, shadow a central page, or
//! leave the tenant through a URL or redirect.

mod common;

use common::{bare_tenant, cleanup, current_database, insert_note, note_count, setup_central, tenant};
use laravel::http::middleware::ValidateSignature;
use laravel::http::{Next, Redirect, Request, Response, middleware};
use laravel::testing::prelude::*;
use tenancy::middleware::{
    PATH_ROUTES, SESSION_KEY, central_only, identify_by_path, optional_tenant, require_tenant, run_as,
};
use tenancy::{Tenant, TenantId, run, try_current};

const CENTRAL: &str = "central.test";

async fn whoami() -> laravel::Result<String> {
    Ok(match try_current() {
        Some(context) => format!("{}@{}", context.id(), current_database().await?),
        None => "central".to_owned(),
    })
}

async fn home() -> laravel::Result<String> {
    whoami().await
}

async fn maybe() -> laravel::Result<String> {
    whoami().await
}

async fn tenant_central_only() -> laravel::Result<String> {
    whoami().await
}

async fn central() -> laravel::Result<String> {
    whoami().await
}

async fn terms() -> laravel::Result<String> {
    whoami().await
}

async fn imprint() -> laravel::Result<String> {
    whoami().await
}

async fn by_header() -> laravel::Result<String> {
    whoami().await
}

async fn path(request: Request) -> String {
    format!("{} {}", request.path(), request.url())
}

async fn urls() -> laravel::Result<String> {
    Ok(format!(
        "{} {} {}",
        tenancy::url::to("/invoices/7").await?,
        tenancy::url::route(whoami, ()).await?,
        tenancy::url::to("/").await?,
    ))
}

async fn signed() -> laravel::Result<String> {
    Ok(tenancy::url::signed_route(secret, ()).await?)
}

async fn secret() -> laravel::Result<String> {
    whoami().await
}

async fn to_login() -> Redirect {
    Redirect::to("/login")
}

async fn to_route() -> laravel::Result<Redirect> {
    Ok(Redirect::to(laravel::url::route(whoami, ())?))
}

async fn to_central() -> Redirect {
    Redirect::to(laravel::url::to("/central"))
}

async fn session_owner(session: Session) -> String {
    session.get::<String>(SESSION_KEY).unwrap_or_default()
}

async fn central_session(session: Session) -> String {
    session_owner(session).await
}

#[laravel::input]
#[validate(anyone)]
struct NewNote {
    #[validate(required)]
    body: String,
}

async fn write_note(Valid(note): Valid<NewNote>) -> laravel::Result<String> {
    insert_note(&note.body).await?;
    Ok(note_count().await?.to_string())
}

/// An application's own identification: the tenant id in a header.
#[middleware]
async fn tenant_from_header(request: Request, next: Next) -> laravel::Result<Response> {
    let id = request.header("x-tenant").and_then(|id| TenantId::new(id).ok());
    let Some(tenant) = (match id {
        Some(id) => Tenant::find(&id).await?,
        None => None,
    }) else {
        laravel::abort!(404)
    };
    run_as(tenant, request, next).await
}

fn routes(builder: laravel::foundation::ApplicationBuilder) -> Application {
    builder
        .with_middleware(|middleware, _| {
            middleware.append(identify_by_path);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.prefix(PATH_ROUTES).group(|route| {
                    route.middleware(require_tenant).group(|route| {
                        route.get("/", home);
                        route.get("/whoami", whoami);
                        route.get("/path", path);
                        route.get("/urls", urls);
                        route.get("/signed", signed);
                        route.get("/secret", secret).middleware(ValidateSignature);
                        route.get("/to-login", to_login);
                        route.get("/to-route", to_route);
                        route.get("/to-central", to_central);
                        route.get("/session", session_owner);
                        route.post("/notes", write_note);
                    });
                    route.middleware(optional_tenant).group(|route| {
                        route.get("/maybe", maybe);
                    });
                    route.middleware(central_only).group(|route| {
                        route.get("/central-only", tenant_central_only);
                    });
                });
                route.middleware(central_only).group(|route| {
                    route.get("/central", central);
                    route.get("/central/session", central_session);
                    route.get("/terms", terms);
                });
                route.middleware(optional_tenant).group(|route| {
                    route.get("/imprint", imprint);
                });
                route.middleware(tenant_from_header).group(|route| {
                    route.get("/by-header", by_header);
                    route.get("/by-header/urls", urls);
                });
            });
        })
        .create()
}

fn create() -> Application {
    routes(common::configure().with_env("TENANCY_PATH_PREFIX", "/@"))
}

fn create_with_slash_prefix() -> Application {
    routes(common::configure().with_env("TENANCY_PATH_PREFIX", "/t/"))
}

fn create_without_prefix() -> Application {
    routes(common::configure())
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
async fn the_path_selects_the_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    assert_eq!(body(&app, &format!("/@{}/whoami", a.id), CENTRAL).await, whoami_of(&a));
    assert_eq!(body(&app, &format!("/@{}/whoami", b.id), CENTRAL).await, whoami_of(&b));
    assert_eq!(body(&app, &format!("/@{}", a.id), CENTRAL).await, whoami_of(&a));
    assert_eq!(body(&app, &format!("/@{}/", a.id), CENTRAL).await, whoami_of(&a));
    assert_eq!(body(&app, &format!("/@{}/maybe", a.id), CENTRAL).await, whoami_of(&a));
    // Central pages stay central.
    assert_eq!(body(&app, "/central", CENTRAL).await, "central");
    assert_eq!(try_current().map(|context| context.id().clone()), None);

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn the_request_keeps_the_url_it_was_sent_to(app: Application) {
    setup_central().await;
    let a = bare_tenant("a").await;

    assert_eq!(
        body(&app, &format!("/@{}/path?x=1", a.id), CENTRAL).await,
        format!("/@{0}/path http://{CENTRAL}/@{0}/path", a.id)
    );

    cleanup([a]).await;
}

#[laravel::test(app = create)]
async fn a_tenant_path_writes_to_its_own_database_only(app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    app.post(format!("/@{}/notes?ignored=1", a.id))
        .header("host", CENTRAL)
        .form([("body", "for a")])
        .await
        .assert_ok()
        .assert_see("1");

    assert_eq!(run(&a, common::notes()).await.unwrap().unwrap(), vec!["for a"]);
    assert_eq!(run(&b, note_count()).await.unwrap().unwrap(), 0);

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn paths_that_only_resemble_a_tenant_path_get_no_tenant(app: Application) {
    setup_central().await;
    let a = bare_tenant("a").await;
    let id = a.id.as_str();

    for path in [
        "/@".to_owned(),
        "/@/whoami".to_owned(),
        format!("/@{}/whoami", id.to_uppercase()),
        format!("/@{}/whoami", id.replace('-', "_")),
        format!("/@%{:02X}{}/whoami", id.as_bytes()[0], &id[1..]),
        format!("/@{id}x/whoami"),
        format!("/@x{id}/whoami"),
        format!("/@{id}%2Fwhoami"),
        format!("/@./{id}/whoami"),
        format!("/@../@{id}/whoami"),
        format!("/@-{id}/whoami"),
        format!("/@@{id}/whoami"),
        "/@nobody/whoami".to_owned(),
        "/@nobody/maybe".to_owned(),
        "/@nobody/central-only".to_owned(),
        // Without the prefix, the tenant routes are not reachable on the central domain.
        format!("{PATH_ROUTES}/whoami"),
        format!("{PATH_ROUTES}/maybe"),
        format!("/{id}/whoami"),
    ] {
        let response = app.get(&path).header("host", CENTRAL).await;
        assert_eq!(response.status(), 404, "{path}: {}", response.text());
    }
    // A host header that is not a domain gets no tenant, with or without a tenant path.
    for host in [
        format!("user@{CENTRAL}"),
        format!("{CENTRAL},{CENTRAL}"),
        "[::1]:8080".to_owned(),
        String::new(),
    ] {
        let response = app.get(format!("/@{id}/whoami")).header("host", &host).await;
        assert!(
            matches!(response.status().as_u16(), 400 | 404),
            "{host}: {}",
            response.status()
        );
    }

    cleanup([a]).await;
}

#[laravel::test(app = create)]
async fn tenant_paths_work_on_central_domains_only(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    // On b's host, a's path is not a tenant path, and b's own routes are under PATH_ROUTES.
    app.get(format!("/@{}/whoami", a.id))
        .header("host", format!("{}.test", b.id))
        .await
        .assert_not_found();
    app.get(format!("/@{}/whoami", a.id))
        .header("host", "unknown.test")
        .await
        .assert_not_found();
    // A tenant path to a central-only route is not central.
    app.get(format!("/@{}/central-only", a.id))
        .header("host", CENTRAL)
        .await
        .assert_not_found();
    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn the_tenant_routes_also_answer_on_tenant_domains(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    let host = format!("{}.test", b.id);

    assert_eq!(body(&app, "/whoami", &host).await, whoami_of(&b));
    assert_eq!(body(&app, "/", &host).await, whoami_of(&b));
    assert_eq!(body(&app, "/path", &host).await, format!("/path http://{host}/path"));
    assert_eq!(
        body(&app, "/urls", &host).await,
        format!("http://{host}/invoices/7 http://{host}/whoami http://{host}")
    );
    let location = |path: &'static str| {
        let (app, host) = (&app, &host);
        async move {
            let response = app.get(path).header("host", host).await;
            response.header("location").unwrap_or_default().to_owned()
        }
    };
    assert_eq!(location("/to-login").await, "/login");
    assert_eq!(location("/to-route").await, format!("http://{host}/whoami"));
    // The internal prefix is not a second way in, and central pages are not on tenant domains.
    app.get(format!("{PATH_ROUTES}/whoami"))
        .header("host", &host)
        .await
        .assert_not_found();
    app.get("/central").header("host", &host).await.assert_not_found();
    // Outside a request, a tenant with a domain gets URLs on it, without the internal prefix.
    assert_eq!(
        run(&a, tenancy::url::route(whoami, ())).await.unwrap().unwrap(),
        format!("http://{}.test/whoami", a.id)
    );

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn tenant_urls_stay_under_the_tenant_path(app: Application) {
    setup_central().await;
    let a = bare_tenant("a").await;

    let root = format!("http://{CENTRAL}/@{}", a.id);
    assert_eq!(
        body(&app, &format!("/@{}/urls", a.id), CENTRAL).await,
        format!("{root}/invoices/7 {root}/whoami {root}")
    );

    // Outside a request, the URLs go under the tenant path on the app's origin.
    let origin = laravel::url::to("/").trim_end_matches('/').to_owned();
    assert_eq!(
        run(&a, tenancy::url::to("/invoices/7")).await.unwrap().unwrap(),
        format!("{origin}/@{}/invoices/7", a.id)
    );
    assert_eq!(
        run(&a, tenancy::url::route(whoami, ())).await.unwrap().unwrap(),
        format!("{origin}/@{}/whoami", a.id)
    );

    cleanup([a]).await;
}

#[laravel::test(app = create)]
async fn redirects_stay_in_the_tenant_unless_they_leave_it_explicitly(app: Application) {
    setup_central().await;
    let a = bare_tenant("a").await;

    let location = |path: String| {
        let app = &app;
        async move {
            let response = app.get(path).header("host", CENTRAL).await;
            response.header("location").unwrap_or_default().to_owned()
        }
    };
    assert_eq!(
        location(format!("/@{}/to-login", a.id)).await,
        format!("/@{}/login", a.id)
    );
    // Laravel builds route URLs on the request's origin.
    assert_eq!(
        location(format!("/@{}/to-route", a.id)).await,
        format!("http://{CENTRAL}/@{}/whoami", a.id)
    );
    assert_eq!(
        location(format!("/@{}/to-central", a.id)).await,
        format!("http://{CENTRAL}/central")
    );

    cleanup([a]).await;
}

#[laravel::test(app = create)]
async fn a_signed_url_works_only_under_its_own_tenant_path(app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    let url = body(&app, &format!("/@{}/signed", a.id), CENTRAL).await;
    let path = &url[url.find("/@").unwrap()..];
    assert_eq!(body(&app, path, CENTRAL).await, whoami_of(&a));

    let other = path.replacen(a.id.as_str(), b.id.as_str(), 1);
    app.get(&other).header("host", CENTRAL).await.assert_forbidden();
    let internal = path.replacen(&format!("/@{}", a.id), PATH_ROUTES, 1);
    let response = app.get(&internal).header("host", CENTRAL).await;
    assert!(matches!(response.status().as_u16(), 403 | 404), "{}", response.status());

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn a_session_from_one_tenant_path_starts_fresh_on_another(app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    let first = app.get(format!("/@{}/session", a.id)).header("host", CENTRAL).await;
    first.assert_ok();
    let on_b = app
        .get(format!("/@{}/session", b.id))
        .header("host", CENTRAL)
        .with_cookies_from(&first)
        .await;
    // The session was a's, so b gets an empty one, bound to b before the handler runs.
    assert_eq!(on_b.text(), b.id.as_str());

    let on_central = app
        .get("/central/session")
        .header("host", CENTRAL)
        .with_cookies_from(&first)
        .await;
    assert_eq!(on_central.text(), tenancy::middleware::CENTRAL_SESSION);

    cleanup([a, b]).await;
}

#[laravel::test(app = create_with_slash_prefix)]
async fn a_prefix_with_a_slash_keeps_central_pages_that_start_like_it(app: Application) {
    setup_central().await;
    let a = bare_tenant("a").await;

    assert_eq!(body(&app, &format!("/t/{}/whoami", a.id), CENTRAL).await, whoami_of(&a));
    assert_eq!(body(&app, "/terms", CENTRAL).await, "central");
    app.get("/t/").header("host", CENTRAL).await.assert_not_found();

    cleanup([a]).await;
}

#[laravel::test(app = create_without_prefix)]
async fn without_a_prefix_paths_name_no_tenant(app: Application) {
    setup_central().await;
    let a = bare_tenant("a").await;

    app.get(format!("/@{}/whoami", a.id))
        .header("host", CENTRAL)
        .await
        .assert_not_found();
    let error = run(&a, tenancy::url::to("/x")).await.unwrap().unwrap_err();
    assert!(error.to_string().contains("has no domain"), "{error}");

    cleanup([a]).await;
}

#[laravel::test(app = create)]
async fn an_application_can_identify_the_tenant_its_own_way(app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    let get = |path: &'static str, tenant: &str| app.get(path).header("host", CENTRAL).header("x-tenant", tenant);
    assert_eq!(get("/by-header", a.id.as_str()).await.text(), whoami_of(&a).as_str());
    assert_eq!(get("/by-header", b.id.as_str()).await.text(), whoami_of(&b).as_str());
    get("/by-header", "nobody").await.assert_not_found();
    get("/by-header", "NOT VALID").await.assert_not_found();
    // Its URLs stay on the request's host.
    assert_eq!(
        get("/by-header/urls", a.id.as_str()).await.text().split(' ').next(),
        Some(format!("http://{CENTRAL}/invoices/7").as_str())
    );

    cleanup([a, b]).await;
}

/// The registry can't be read: its database file is in a directory that doesn't exist.
fn create_with_unreadable_registry() -> Application {
    common::configure()
        .with_env("TENANCY_PATH_PREFIX", "/@")
        .with_config(|config, _| {
            config
                .section_mut::<laravel::config::database::Database>()
                .add_connection(
                    "central",
                    laravel::config::database::ConnectionConfig::new(
                        "sqlite:///nonexistent-tenancy-dir/registry.sqlite",
                    ),
                );
        })
        .with_middleware(|middleware, _| {
            middleware.append(identify_by_path);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.prefix(PATH_ROUTES).middleware(require_tenant).group(|route| {
                    route.get("/whoami", whoami);
                });
            });
        })
        .create()
}

#[laravel::test(app = create_with_unreadable_registry)]
async fn a_registry_that_cannot_be_read_is_a_server_error_not_a_guess(app: Application) {
    // A tenant path, and a host that could be a tenant domain.
    app.get("/@acme/whoami")
        .header("host", CENTRAL)
        .await
        .assert_server_error();
    app.get("/whoami")
        .header("host", "acme.test")
        .await
        .assert_server_error();
}

#[laravel::test(app = create)]
async fn pages_outside_the_tenant_routes_keep_host_identification(app: Application) {
    setup_central().await;

    // `optional_tenant` outside `PATH_ROUTES`: central on central and unknown hosts.
    assert_eq!(body(&app, "/imprint", CENTRAL).await, "central");
    assert_eq!(body(&app, "/imprint", "unknown.test").await, "central");
    app.get("/central")
        .header("host", "unknown.test")
        .await
        .assert_not_found();
}
