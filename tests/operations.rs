//! Console commands and work across many tenants. These tests migrate every tenant, so they run
//! one at a time.

mod common;

use common::{bare_tenant, cleanup, current_database, note_count, setup_central, unique_id};
use laravel::testing::prelude::*;
use tenancy::migrate::{for_each_tenant, migrate, migrate_many};
use tenancy::{Domain, Error, Tenant, TenantStatus, try_current};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn database_name(id: &tenancy::TenantId) -> String {
    format!("tenancy_test_{}", id.as_str().replace('-', "_"))
}

/// A `ready` tenant whose database exists but was never migrated.
async fn unmigrated_tenant(label: &str) -> Tenant {
    let id = unique_id(label);
    common::insert_tenant_row(id.as_str(), "ready", &database_name(&id)).await;
    let tenant = Tenant::find_or_fail(&id).await.unwrap();
    tenancy::database::create(&tenant).await.unwrap();
    tenant
}

#[laravel::test(app = common::create)]
async fn tenants_create_provisions_a_tenant_with_its_domains(app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let id = unique_id("cli");

    app.command(format!("tenants:create {id} Acme --domain {id}.test --domain WWW.{id}.test:443").as_str())
        .await
        .assert_successful()
        .assert_error_output_contains(&format!("Tenant `{id}` is ready."));

    let tenant = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(tenant.name, "Acme");
    assert_eq!(tenant.status, TenantStatus::Ready);
    assert_eq!(
        tenant.domains().await.unwrap(),
        vec![
            Domain::parse(&format!("{id}.test")).unwrap(),
            Domain::parse(&format!("www.{id}.test")).unwrap()
        ]
    );

    // The same id again fails, and so do unsafe ids and domains.
    app.command(format!("tenants:create {id} Again").as_str())
        .await
        .assert_failed();
    app.command("tenants:create Not_Valid Name").await.assert_failed();
    let other = unique_id("cli");
    app.command(format!("tenants:create {other} Name --domain bad..domain").as_str())
        .await
        .assert_failed();
    assert_eq!(
        Tenant::find(&other).await.unwrap(),
        None,
        "a bad domain is refused before anything is written"
    );

    cleanup([tenant]).await;
}

#[laravel::test(app = common::create)]
async fn tenants_list_shows_status_and_domains(app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let acme = common::tenant("listed").await;
    let alias = Domain::parse(&format!("alias.{}.test", acme.id)).unwrap();
    acme.add_domain(&alias).await.unwrap();

    app.command("tenants:list")
        .await
        .assert_successful()
        .assert_output_contains(&format!("{} [ready] listed ({}.test, {alias})", acme.id, acme.id));

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn tenants_migrate_reports_each_tenant(app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let migrated = bare_tenant("migrated").await;
    let fresh = unmigrated_tenant("fresh").await;

    app.command(format!("tenants:migrate --tenant {} --tenant {}", migrated.id, fresh.id).as_str())
        .await
        .assert_successful()
        .assert_output_contains(&format!("{}: nothing to migrate", migrated.id))
        .assert_output_contains(&format!("{}: 1 migration(s) ran", fresh.id));
    assert_eq!(tenancy::run(&fresh, note_count()).await.unwrap().unwrap(), 0);

    // Without `--tenant`, every ready tenant is migrated.
    app.command("tenants:migrate --concurrency 2")
        .await
        .assert_output_contains(&format!("{}: nothing to migrate", fresh.id));

    app.command("tenants:migrate --tenant Bad_Id").await.assert_failed();
    app.command(format!("tenants:migrate --tenant {}", unique_id("ghost")).as_str())
        .await
        .assert_failed();

    cleanup([migrated, fresh]).await;
}

#[laravel::test(app = common::create)]
async fn a_tenant_whose_database_vanished_fails_to_migrate_and_is_not_recreated(app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let vanished = bare_tenant("vanished").await;
    tenancy::database::drop(&vanished).await.unwrap();

    app.command(format!("tenants:migrate --tenant {}", vanished.id).as_str())
        .await
        .assert_failed()
        .assert_error_output_contains(&format!("{}: ", vanished.id));
    assert!(
        !tenancy::database::exists(&vanished).await.unwrap(),
        "migrating must not create it"
    );

    cleanup([vanished]).await;
}

#[laravel::test(app = common::create)]
async fn migrate_many_skips_tenants_that_are_not_ready(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let ready = bare_tenant("ready").await;
    let id = unique_id("pending");
    common::insert_tenant_row(id.as_str(), "pending", &database_name(&id)).await;

    let results = migrate_many(&[ready.id.clone(), id.clone()], 0).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, ready.id);
    assert_eq!(results[0].1.as_ref().unwrap(), &0);

    let all = migrate_many(&[], 4).await.unwrap();
    assert!(all.iter().any(|(tenant, _)| *tenant == ready.id));
    assert!(all.iter().all(|(tenant, _)| *tenant != id));

    assert!(matches!(
        migrate_many(&[unique_id("ghost")], 1).await,
        Err(Error::UnknownTenant(_))
    ));
    assert_eq!(migrate(&ready).await.unwrap(), 0);

    common::delete_tenant_row(id.as_str()).await;
    cleanup([ready]).await;
}

#[laravel::test(app = common::create)]
async fn for_each_tenant_runs_each_in_its_own_scope_and_isolates_failures(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let (a, b) = (bare_tenant("each-a").await, bare_tenant("each-b").await);
    let id = unique_id("each-pending");
    common::insert_tenant_row(id.as_str(), "pending", &database_name(&id)).await;
    let pending = Tenant::find_or_fail(&id).await.unwrap();

    let tenants = vec![a.clone(), pending.clone(), b.clone(), a.clone()];
    for concurrency in [0, 1, 3] {
        let results = for_each_tenant(tenants.clone(), concurrency, |_tenant| async move {
            let seen = try_current().map(|context| context.id().clone());
            let database = current_database().await.map_err(Error::from)?;
            Ok((seen, database))
        })
        .await;

        let ids: Vec<_> = results.iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(
            ids,
            vec![a.id.clone(), id.clone(), b.id.clone(), a.id.clone()],
            "input order"
        );
        assert_eq!(results[0].1.as_ref().unwrap(), &(Some(a.id.clone()), a.database_name()));
        assert!(matches!(results[1].1, Err(Error::NotReady(_, TenantStatus::Pending))));
        assert_eq!(results[2].1.as_ref().unwrap(), &(Some(b.id.clone()), b.database_name()));
        assert_eq!(results[3].1.as_ref().unwrap(), &(Some(a.id.clone()), a.database_name()));
    }

    // An error from the work is that tenant's result; the others still run.
    let results = for_each_tenant(vec![a.clone(), b.clone()], 2, |tenant| {
        let fail = tenant.id == a.id;
        async move {
            if fail {
                Err(Error::Misconfigured("work failed".to_owned()))
            } else {
                Ok(())
            }
        }
    })
    .await;
    assert!(results[0].1.is_err());
    assert!(results[1].1.is_ok());
    assert!(try_current().is_none(), "no scope is left behind");

    common::delete_tenant_row(id.as_str()).await;
    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn for_each_tenant_builds_each_tenants_work_inside_that_tenant(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let (a, caller) = (bare_tenant("each-a").await, bare_tenant("each-caller").await);
    tenancy::run(&caller, common::insert_note("only in the caller"))
        .await
        .unwrap()
        .unwrap();

    // Called from a tenant request, with work that reads the tenant and builds its query before
    // its first `.await`.
    let results = tenancy::run(&caller, async {
        for_each_tenant(vec![a.clone()], 1, |_tenant| {
            let seen = try_current().map(|context| context.id().clone());
            let count = laravel::db::table("notes").count();
            async move { Ok((seen, count.await.map_err(Error::from)?)) }
        })
        .await
    })
    .await
    .unwrap();

    assert_eq!(results[0].1.as_ref().unwrap(), &(Some(a.id.clone()), 0));
    cleanup([a, caller]).await;
}

#[laravel::test(app = common::create)]
async fn migrate_many_migrates_a_tenant_listed_twice_once(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let fresh = unmigrated_tenant("twice").await;

    let results = migrate_many(&[fresh.id.clone(), fresh.id.clone()], 2).await.unwrap();

    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].0, fresh.id);
    assert_eq!(results[0].1.as_ref().unwrap(), &1);
    assert_eq!(tenancy::run(&fresh, note_count()).await.unwrap().unwrap(), 0);
    cleanup([fresh]).await;
}

#[laravel::test(app = common::create)]
async fn migrating_a_tenant_while_it_is_deleted_never_recreates_its_database(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let doomed = bare_tenant("doomed").await;

    let (_, deleted) = tokio::join!(
        migrate_many(std::slice::from_ref(&doomed.id), 1),
        tenancy::provision::delete(doomed.clone())
    );

    deleted.unwrap();
    assert!(!tenancy::database::exists(&doomed).await.unwrap());
    assert_eq!(Tenant::find(&doomed.id).await.unwrap(), None);
}
