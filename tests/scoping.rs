mod common;

use std::time::Duration;

use common::{cleanup, current_database, setup_central, tenant};
use laravel::db;
use laravel::testing::prelude::*;
use laravel::time::ToSpan;
use tenancy::{Error, central, current, run, spawn, try_current};

async fn insert_note(body: &str) -> laravel::Result<()> {
    db::table("notes").insert(db::values! { body: body }).await?;
    Ok(())
}

async fn note_count() -> laravel::Result<i64> {
    Ok(db::table("notes").count().await? as i64)
}

#[laravel::test(app = common::create)]
async fn provisioning_creates_a_migrated_database(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    assert!(tenancy::database::exists(&acme).await.unwrap());
    assert_eq!(run(&acme, note_count()).await.unwrap().unwrap(), 0);
    assert_eq!(acme.domains().await.unwrap().len(), 1);

    let database = acme.database_name();
    cleanup([acme.clone()]).await;
    assert!(
        !tenancy::database::exists(&acme).await.unwrap(),
        "{database} should be dropped"
    );
}

#[laravel::test(app = common::create)]
async fn tenant_data_is_isolated(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    run(&a, insert_note("secret of a")).await.unwrap().unwrap();

    assert_eq!(run(&a, note_count()).await.unwrap().unwrap(), 1);
    assert_eq!(run(&b, note_count()).await.unwrap().unwrap(), 0);
    assert_eq!(run(&b, current_database()).await.unwrap().unwrap(), b.database_name());

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn queries_without_a_tenant_fail_closed(_app: Application) {
    setup_central().await;

    assert!(
        note_count().await.is_err(),
        "the default connection must not resolve outside a tenant scope"
    );
    assert!(matches!(current(), Err(Error::NoTenant)));
    assert!(matches!(tenancy::cache::get::<String>("x").await, Err(Error::NoTenant)));
}

#[laravel::test(app = common::create)]
async fn central_hides_the_tenant_and_keeps_its_transaction(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    run(&acme, async {
        let connection = db::default_connection()?;
        connection
            .transaction(async |tx| {
                tx.query("INSERT INTO notes (body) VALUES ('before central')")
                    .statement()
                    .await?;

                central(async {
                    assert!(try_current().is_none());
                    assert!(note_count().await.is_err(), "central code can't reach tenant tables");
                    let tenants: Option<i64> = tenancy::registry::central()?
                        .query("SELECT count(*) FROM tenants")
                        .scalar()
                        .await?;
                    assert!(tenants.unwrap_or_default() >= 1);
                    Ok::<_, laravel::Error>(())
                })
                .await?;

                tx.query("INSERT INTO notes (body) VALUES ('after central')")
                    .statement()
                    .await?;
                Ok(())
            })
            .await?;

        assert_eq!(current()?.id(), &acme.id);
        assert_eq!(note_count().await?, 2);
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap()
    .unwrap();

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn concurrent_scopes_never_cross(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    let checks = (0..40).map(|i| {
        let tenant = if i % 2 == 0 { a.clone() } else { b.clone() };
        async move {
            run(&tenant, async {
                tokio::time::sleep(Duration::from_millis((i * 7 % 13) as u64)).await;
                insert_note(tenant.id.as_str()).await?;
                tokio::task::yield_now().await;
                let database = current_database().await?;
                let id = current()?.id().clone();
                Ok::<_, laravel::Error>((database == tenant.database_name(), id == tenant.id))
            })
            .await
        }
    });

    for result in futures::future::join_all(checks).await {
        assert_eq!(result.unwrap().unwrap(), (true, true));
    }
    assert_eq!(run(&a, note_count()).await.unwrap().unwrap(), 20);
    assert_eq!(run(&b, note_count()).await.unwrap().unwrap(), 20);

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn spawn_keeps_the_tenant_and_tokio_spawn_does_not(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    let (kept, lost) = run(&acme, async {
        let kept = spawn(async { try_current().map(|context| context.id().clone()) })
            .await
            .unwrap();
        let lost = tokio::spawn(async { try_current().is_none() }).await.unwrap();
        (kept, lost)
    })
    .await
    .unwrap();

    assert_eq!(kept, Some(acme.id.clone()));
    assert!(lost);

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn cache_entries_are_per_tenant(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    run(&a, tenancy::cache::put("plan", "pro", 5.minutes()))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        run(&a, tenancy::cache::get::<String>("plan")).await.unwrap().unwrap(),
        Some("pro".to_owned())
    );
    assert_eq!(
        run(&b, tenancy::cache::get::<String>("plan")).await.unwrap().unwrap(),
        None
    );
    assert_eq!(laravel::cache::get::<String>("plan").await.unwrap(), None);

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn urls_use_the_tenant_domain_outside_requests(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    let url = run(&acme, tenancy::url::to("/invoices/7")).await.unwrap().unwrap();
    assert!(url.ends_with(&format!("://{}.test/invoices/7", acme.id)), "{url}");

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn copying_a_tenant_copies_its_data(_app: Application) {
    setup_central().await;
    let source = tenant("source").await;
    run(&source, insert_note("copied")).await.unwrap().unwrap();

    let id = common::unique_id("copy");
    let domain = tenancy::Domain::parse(&format!("{id}.test")).unwrap();
    let mut new = tenancy::provision::NewTenant::new(id, "copy").domain(domain);
    new.copy_of = Some(source.clone());
    let copy = tenancy::provision::create(new).await.unwrap();

    assert_eq!(run(&copy, note_count()).await.unwrap().unwrap(), 1);
    run(&copy, insert_note("only in the copy")).await.unwrap().unwrap();
    assert_eq!(run(&copy, note_count()).await.unwrap().unwrap(), 2);
    assert_eq!(run(&source, note_count()).await.unwrap().unwrap(), 1);

    cleanup([source, copy]).await;
}
