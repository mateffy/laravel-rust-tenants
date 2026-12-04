mod common;

use common::{cleanup, current_database, setup_central, tenant};
use laravel::config::database::Database;
use laravel::db;
use laravel::queue::{IntoMiddleware, Queueable, job};
use laravel::testing::prelude::*;
use tenancy::middleware::{central_only, optional_tenant, require_tenant};
use tenancy::{Domain, TenantId, try_current};

async fn whoami() -> laravel::Result<String> {
    Ok(match try_current() {
        Some(context) => format!("{}@{}", context.id(), current_database().await?),
        None => "central".to_owned(),
    })
}

fn create() -> Application {
    common::configure()
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.middleware(require_tenant).group(|route| {
                    route.get("/whoami", whoami);
                });
                route.middleware(optional_tenant).group(|route| {
                    route.get("/maybe", whoami);
                });
                route.middleware(central_only).group(|route| {
                    route.get("/central", whoami);
                });
            });
        })
        .create()
}

fn host(tenant: &tenancy::Tenant) -> String {
    format!("{}.test", tenant.id)
}

#[laravel::test(app = create)]
async fn the_host_selects_the_tenant(app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    app.get("/whoami")
        .header("host", host(&a))
        .await
        .assert_ok()
        .assert_see(&format!("{}@{}", a.id, a.database_name()));
    app.get("/whoami")
        .header("host", host(&b))
        .await
        .assert_ok()
        .assert_see(&format!("{}@{}", b.id, b.database_name()));

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn hosts_are_matched_case_insensitively_and_with_ports(app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    acme.add_domain(&Domain::parse("acme-dev.test:8080").unwrap())
        .await
        .unwrap();

    app.get("/whoami")
        .header("host", host(&acme).to_uppercase())
        .await
        .assert_ok();
    app.get("/whoami")
        .header("host", "acme-dev.test:8080")
        .await
        .assert_ok();
    app.get("/whoami")
        .header("host", "acme-dev.test:9090")
        .await
        .assert_not_found();

    cleanup([acme]).await;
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
    // A suffix match must not count: `x<tenant-host>` is a different host.
    app.get("/whoami")
        .header("host", format!("x{}", host(&acme)))
        .await
        .assert_not_found();

    app.get("/maybe")
        .header("host", "central.test")
        .await
        .assert_ok()
        .assert_see("central");
    app.get("/maybe")
        .header("host", host(&acme))
        .await
        .assert_ok()
        .assert_see(acme.id.as_str());

    app.get("/central")
        .header("host", "central.test")
        .await
        .assert_ok()
        .assert_see("central");
    app.get("/central").header("host", host(&acme)).await.assert_not_found();

    cleanup([acme]).await;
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

#[derive(Queueable)]
pub struct RecordNote {
    pub tenant: TenantId,
    pub body: String,
}

#[job]
impl RecordNote {
    fn middleware(&self) -> impl IntoMiddleware {
        tenancy::jobs::scoped(self.tenant.clone())
    }

    async fn handle(self) -> laravel::Result<()> {
        db::default_connection()?
            .query("INSERT INTO notes (body) VALUES ($1)")
            .bind(self.body)
            .statement()
            .await?;
        Ok(())
    }
}

#[derive(Queueable)]
pub struct ForgotTheTenant {
    pub body: String,
}

#[job]
impl ForgotTheTenant {
    async fn handle(self) -> laravel::Result<()> {
        db::default_connection()?
            .query("INSERT INTO notes (body) VALUES ($1)")
            .bind(self.body)
            .statement()
            .await?;
        Ok(())
    }
}

async fn note_count() -> laravel::Result<i64> {
    let count: Option<i64> = db::default_connection()?
        .query("SELECT count(*) FROM notes")
        .scalar()
        .await?;
    Ok(count.unwrap_or_default())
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

#[laravel::test]
async fn a_registered_default_connection_stops_the_app_from_booting() {
    let error = common::configure()
        .with_config(|config, _| {
            config.section_mut::<Database>().default = "central".to_owned();
        })
        .create()
        .boot()
        .await
        .expect_err("booting should fail")
        .to_string();

    assert!(error.contains("default database connection"), "{error}");
}
