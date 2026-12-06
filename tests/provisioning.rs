//! Creating, copying, and deleting tenants, and the registry that records them. Most tests here
//! try to make provisioning touch a database that isn't the tenant's own.

mod common;

use common::{
    CENTRAL_DATABASE, bare_tenant, cleanup, insert_note, note_count, notes, setup_central, tenant, unique_id,
};
use laravel::db;
use laravel::testing::prelude::*;
use tenancy::provision::{self, NewTenant};
use tenancy::{Domain, Error, Tenant, TenantId, TenantStatus, run};

fn app_with_broken_migrations() -> Application {
    common::configure_with_migrations(common::broken_migrations()).create()
}

async fn central_tenant_count() -> i64 {
    db::table("tenants")
        .connection("central")
        .count()
        .await
        .unwrap()
        .cast_signed()
}

#[laravel::test(app = common::create)]
async fn provisioning_creates_a_migrated_ready_database(_app: Application) {
    setup_central().await;
    let id = unique_id("acme");
    let domain = Domain::parse(&format!("{id}.test")).unwrap();
    let data = serde_json::json!({ "plan": "pro", "seats": 12 });
    let mut new = NewTenant::new(id.clone(), "Acme Corp").domain(domain.clone());
    new.data = data.clone();

    let acme = provision::create(new).await.unwrap();

    assert_eq!(acme.id, id);
    assert_eq!(acme.name, "Acme Corp");
    assert_eq!(acme.status, TenantStatus::Ready);
    assert_eq!(acme.data, data);
    assert_eq!(acme.database_name(), format!("tenancy_test_{id}"));
    assert!(tenancy::database::exists(&acme).await.unwrap());
    assert_eq!(run(&acme, note_count()).await.unwrap().unwrap(), 0);
    assert_eq!(acme.domains().await.unwrap(), vec![domain]);

    let found = Tenant::find(&id).await.unwrap().unwrap();
    assert_eq!(found, acme);

    cleanup([acme.clone()]).await;
    assert!(!tenancy::database::exists(&acme).await.unwrap());
    assert_eq!(Tenant::find(&id).await.unwrap(), None);
    // A second delete, such as a retried job, does nothing.
    provision::delete(acme).await.unwrap();
}

#[laravel::test(app = common::create)]
async fn ids_that_differ_only_in_dash_and_underscore_get_separate_databases(_app: Application) {
    setup_central().await;
    let dashed = bare_tenant("twin").await;
    let underscored = TenantId::new(dashed.id.as_str().replace('-', "_")).unwrap();
    let underscored = provision::create(NewTenant::new(underscored, "twin")).await.unwrap();

    assert_ne!(dashed.database_name(), underscored.database_name());
    assert!(dashed.database_name().contains('-'), "{}", dashed.database_name());
    run(&dashed, insert_note("only in the dashed id"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run(&underscored, note_count()).await.unwrap().unwrap(), 0);
    assert_eq!(run(&dashed, note_count()).await.unwrap().unwrap(), 1);

    cleanup([dashed, underscored]).await;
}

#[laravel::test(app = common::create)]
async fn a_database_name_that_the_registry_already_holds_is_never_shared(_app: Application) {
    setup_central().await;
    // An older entry holds the name that the new id maps to, for example from before a change
    // of `TENANCY_DATABASE_PREFIX`.
    let id = unique_id("claimed");
    let holder = unique_id("holder");
    common::insert_tenant_row(holder.as_str(), "ready", &format!("tenancy_test_{id}")).await;

    let error = provision::create(NewTenant::new(id.clone(), "claimed"))
        .await
        .unwrap_err();

    assert!(
        matches!(&error, Error::DatabaseTaken(name) if *name == format!("tenancy_test_{id}")),
        "{error}"
    );
    assert_eq!(Tenant::find(&id).await.unwrap(), None);
    common::delete_tenant_row(holder.as_str()).await;
}

#[laravel::test(app = common::create)]
async fn a_tenant_never_adopts_or_drops_a_database_that_exists(_app: Application) {
    setup_central().await;
    // The prefix is `tenancy_test_`, so the tenant `central` would get the central database.
    let id = TenantId::new("central").unwrap();
    if common::driver() == common::TestDriver::PostgresSchemas {
        // There, the central database is not a schema: make a schema with that name.
        common::central_statement(&format!(
            "CREATE SCHEMA IF NOT EXISTS \"{CENTRAL_DATABASE}\"; \
             CREATE TABLE IF NOT EXISTS \"{CENTRAL_DATABASE}\".keep (id int)"
        ))
        .await;
    }

    let error = provision::create(NewTenant::new(id.clone(), "Imposter"))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Misconfigured(message) if message.contains("refusing to adopt")),
        "{error}"
    );

    let imposter = Tenant::find(&id).await.unwrap().unwrap();
    assert_eq!(imposter.status, TenantStatus::Failed);
    assert_eq!(imposter.database_name(), CENTRAL_DATABASE);
    assert!(matches!(
        run(&imposter, async {}).await,
        Err(Error::NotReady(_, TenantStatus::Failed))
    ));

    // Deleting the failed tenant must not drop the database it was refused.
    provision::delete(imposter).await.unwrap();
    assert_eq!(Tenant::find(&id).await.unwrap(), None);
    assert!(central_tenant_count().await >= 0, "the central database still answers");
    assert!(Tenant::all().await.is_ok());
    if common::driver() == common::TestDriver::PostgresSchemas {
        let imposter = Tenant::find(&TenantId::new("central").unwrap()).await.unwrap();
        assert_eq!(imposter, None);
        common::central_statement(&format!("SELECT COUNT(*) FROM \"{CENTRAL_DATABASE}\".keep")).await;
    }
}

#[laravel::test(app = common::create)]
async fn ids_too_long_for_a_database_name_are_refused_before_anything_is_written(_app: Application) {
    setup_central().await;
    // 51 characters fit a tenant id, but `tenancy_test_` makes the database name 64 long.
    let id = TenantId::new("a".repeat(51)).unwrap();

    let error = provision::create(NewTenant::new(id.clone(), "long")).await.unwrap_err();

    assert!(
        matches!(&error, Error::Misconfigured(message) if message.contains("safe database name")),
        "{error}"
    );
    assert_eq!(Tenant::find(&id).await.unwrap(), None);
}

#[laravel::test(app = app_with_broken_migrations)]
async fn a_failed_migration_drops_the_new_database_and_marks_the_tenant_failed(_app: Application) {
    setup_central().await;
    let id = unique_id("broken");
    let domain = Domain::parse(&format!("{id}.test")).unwrap();

    let error = provision::create(NewTenant::new(id.clone(), "broken").domain(domain)).await;
    assert!(error.is_err());

    let broken = Tenant::find(&id).await.unwrap().unwrap();
    assert_eq!(broken.status, TenantStatus::Failed);
    assert!(
        !tenancy::database::exists(&broken).await.unwrap(),
        "the new database must be dropped"
    );
    assert!(
        broken.domains().await.unwrap().is_empty(),
        "a failed tenant gets no domains"
    );

    provision::delete(broken).await.unwrap();
}

#[laravel::test(app = common::create)]
async fn a_failed_tenant_can_be_retried(_app: Application) {
    setup_central().await;
    let gone = bare_tenant("gone").await;
    provision::delete(gone.clone()).await.unwrap();

    let id = unique_id("retry");
    let mut new = NewTenant::new(id.clone(), "retry");
    new.copy_of = Some(gone.clone());
    let error = provision::create(new).await.unwrap_err();
    assert!(
        matches!(&error, Error::Misconfigured(message) if message.contains("doesn't exist")),
        "{error}"
    );

    let failed = Tenant::find(&id).await.unwrap().unwrap();
    assert_eq!(failed.status, TenantStatus::Failed);
    assert!(!tenancy::database::exists(&failed).await.unwrap());

    let domain = Domain::parse(&format!("{id}.test")).unwrap();
    let retried = provision::create(NewTenant::new(id.clone(), "retry").domain(domain.clone()))
        .await
        .unwrap();
    assert_eq!(retried.status, TenantStatus::Ready);
    assert_eq!(retried.domains().await.unwrap(), vec![domain]);
    assert_eq!(run(&retried, note_count()).await.unwrap().unwrap(), 0);

    cleanup([retried]).await;
}

#[laravel::test(app = common::create)]
async fn creating_an_existing_tenant_fails_and_leaves_it_alone(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    run(&acme, insert_note("keep me")).await.unwrap().unwrap();

    let error = provision::create(NewTenant::new(acme.id.clone(), "again"))
        .await
        .unwrap_err();

    assert!(matches!(&error, Error::TenantExists(id) if *id == acme.id), "{error}");
    let found = Tenant::find_or_fail(&acme.id).await.unwrap();
    assert_eq!(found.name, "acme");
    assert_eq!(found.status, TenantStatus::Ready);
    assert_eq!(run(&acme, notes()).await.unwrap().unwrap(), vec!["keep me".to_owned()]);

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn a_recreated_tenant_starts_with_an_empty_database(_app: Application) {
    setup_central().await;
    let first = bare_tenant("phoenix").await;
    run(&first, insert_note("from the first life")).await.unwrap().unwrap();
    provision::delete(first.clone()).await.unwrap();

    // The old `Tenant` value no longer reaches a database.
    assert!(run(&first, note_count()).await.unwrap().is_err());

    let second = provision::create(NewTenant::new(first.id.clone(), "phoenix"))
        .await
        .unwrap();
    assert_eq!(run(&second, note_count()).await.unwrap().unwrap(), 0);

    cleanup([second]).await;
}

#[laravel::test(app = common::create)]
async fn deleting_a_tenant_ends_its_open_sessions(_app: Application) {
    setup_central().await;
    let doomed = bare_tenant("doomed").await;
    let (opened, open) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();

    let holder = tenancy::spawn({
        let doomed = doomed.clone();
        async move {
            run(&doomed, async {
                let connection = db::default_connection()?;
                let mut tx = connection.begin().await?;
                tx.query("INSERT INTO notes (body) VALUES ('in flight')")
                    .statement()
                    .await?;
                opened.send(()).unwrap();
                released.await.ok();
                tx.commit().await?;
                Ok::<_, laravel::Error>(())
            })
            .await
        }
    });

    open.await.unwrap();
    provision::delete(doomed.clone()).await.unwrap();
    assert!(!tenancy::database::exists(&doomed).await.unwrap());
    release.send(()).ok();
    // On Postgres and MySQL the session was ended, so the commit fails. SQLite keeps the deleted
    // file open until the handle closes. Either way the tenant is gone.
    let _ = holder.await.unwrap();
    assert_eq!(Tenant::find(&doomed.id).await.unwrap(), None);
}

#[laravel::test(app = common::create)]
async fn copying_a_tenant_copies_its_data_and_nothing_flows_back(_app: Application) {
    setup_central().await;
    let source = tenant("source").await;
    run(&source, insert_note("copied")).await.unwrap().unwrap();

    let id = unique_id("copy");
    let mut new = NewTenant::new(id.clone(), "copy");
    new.copy_of = Some(source.clone());
    let copy = provision::create(new).await.unwrap();

    assert_eq!(copy.status, TenantStatus::Ready);
    assert_ne!(copy.database_name(), source.database_name());
    assert_eq!(run(&copy, notes()).await.unwrap().unwrap(), vec!["copied".to_owned()]);
    run(&copy, insert_note("only in the copy")).await.unwrap().unwrap();
    run(&source, insert_note("only in the source")).await.unwrap().unwrap();
    assert_eq!(
        run(&copy, notes()).await.unwrap().unwrap(),
        vec!["copied".to_owned(), "only in the copy".to_owned()]
    );
    assert_eq!(
        run(&source, notes()).await.unwrap().unwrap(),
        vec!["copied".to_owned(), "only in the source".to_owned()]
    );
    // Domains are not copied.
    assert_eq!(copy.domains().await.unwrap(), Vec::<Domain>::new());

    cleanup([source, copy]).await;
}

#[laravel::test(app = common::create)]
async fn the_first_domain_is_primary_and_order_is_stable(_app: Application) {
    setup_central().await;
    let acme = bare_tenant("acme").await;
    assert_eq!(acme.primary_domain().await.unwrap(), None);

    let primary = Domain::parse(&format!("{}.test", acme.id)).unwrap();
    let alias = Domain::parse(&format!("www.{}.test", acme.id)).unwrap();
    let local = Domain::parse(&format!("{}.localhost:8080", acme.id)).unwrap();
    for domain in [&primary, &alias, &local] {
        acme.add_domain(domain).await.unwrap();
    }

    let domains = acme.domains().await.unwrap();
    assert_eq!(domains.len(), 3);
    assert_eq!(domains[0], primary);
    assert_eq!(acme.primary_domain().await.unwrap(), Some(primary.clone()));

    acme.remove_domain(&primary).await.unwrap();
    let domains = acme.domains().await.unwrap();
    assert_eq!(domains.len(), 2);
    assert!(!domains.contains(&primary));

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn one_domain_belongs_to_one_tenant_in_every_spelling(_app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);
    let domain = Domain::parse(&format!("shared-{}.test", a.id)).unwrap();
    a.add_domain(&domain).await.unwrap();

    for spelling in [
        domain.to_string(),
        domain.to_string().to_uppercase(),
        format!("https://{domain}:443/path"),
        format!("{domain}."),
    ] {
        let error = b.add_domain(&Domain::parse(&spelling).unwrap()).await.unwrap_err();
        assert!(matches!(error, Error::DomainTaken(_)), "{spelling}: {error}");
    }
    // Adding it again to its own tenant is rejected too, not duplicated.
    assert!(matches!(a.add_domain(&domain).await, Err(Error::DomainTaken(_))));
    assert_eq!(a.domains().await.unwrap(), vec![domain]);
    assert_eq!(b.domains().await.unwrap(), Vec::<Domain>::new());

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn concurrent_claims_on_one_domain_have_one_winner(_app: Application) {
    setup_central().await;
    let tenants = futures::future::join_all((0..6).map(|i| bare_tenant(if i % 2 == 0 { "even" } else { "odd" }))).await;
    let domain = Domain::parse(&format!("race-{}.test", tenants[0].id)).unwrap();

    let results = futures::future::join_all(tenants.iter().map(|tenant| tenant.add_domain(&domain))).await;

    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for result in results.iter().filter(|result| result.is_err()) {
        assert!(matches!(result, Err(Error::DomainTaken(_))));
    }
    let mut owners = 0;
    for tenant in &tenants {
        owners += usize::from(tenant.domains().await.unwrap().contains(&domain));
    }
    assert_eq!(owners, 1);

    cleanup(tenants).await;
}

#[laravel::test(app = common::create)]
async fn a_tenant_cannot_remove_another_tenants_domain(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    let domain_of_b = b.primary_domain().await.unwrap().unwrap();

    a.remove_domain(&domain_of_b).await.unwrap();

    assert_eq!(b.domains().await.unwrap(), vec![domain_of_b]);
    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn central_domains_cannot_be_claimed(_app: Application) {
    setup_central().await;
    let acme = bare_tenant("acme").await;

    for spelling in [
        "central.test",
        "CENTRAL.test",
        "central.test:443",
        "https://central.test/x",
    ] {
        let error = acme.add_domain(&Domain::parse(spelling).unwrap()).await.unwrap_err();
        assert!(matches!(error, Error::DomainTaken(_)), "{spelling}");
    }
    // Another port is another host, and not central.
    acme.add_domain(&Domain::parse("central.test:8080").unwrap())
        .await
        .unwrap();
    assert!(acme.add_domain(&Domain::parse("x.central.test").unwrap()).await.is_ok());

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn the_registry_lists_finds_and_reports_tenants(_app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("list-a").await, bare_tenant("list-b").await);

    let all = Tenant::all().await.unwrap();
    let ids: Vec<&TenantId> = all.iter().map(|tenant| &tenant.id).collect();
    assert!(ids.contains(&&a.id) && ids.contains(&&b.id));
    assert!(ids.windows(2).all(|pair| pair[0] <= pair[1]), "ordered by id");

    let missing = unique_id("missing");
    assert_eq!(Tenant::find(&missing).await.unwrap(), None);
    assert!(matches!(Tenant::find_or_fail(&missing).await, Err(Error::UnknownTenant(id)) if id == missing));

    assert_eq!(TenantStatus::Pending.to_string(), "pending");
    assert_eq!(TenantStatus::Ready.to_string(), "ready");
    assert_eq!(TenantStatus::Failed.to_string(), "failed");
    assert_eq!(
        Error::NotReady(a.id.clone(), TenantStatus::Pending).to_string(),
        format!("tenant `{}` is not ready (status: pending)", a.id)
    );

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn tenants_that_are_not_ready_cannot_be_entered(_app: Application) {
    setup_central().await;
    let id = unique_id("pending");
    common::insert_tenant_row(id.as_str(), "pending", &format!("tenancy_test_{id}")).await;
    let pending = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(pending.status, TenantStatus::Pending);

    let entered = run(&pending, note_count()).await;
    assert!(matches!(entered, Err(Error::NotReady(_, TenantStatus::Pending))));

    common::delete_tenant_row(id.as_str()).await;
}

#[laravel::test(app = common::create)]
async fn a_tampered_registry_row_cannot_point_outside_the_safe_names(_app: Application) {
    setup_central().await;
    let id = unique_id("tampered");
    common::insert_tenant_row(id.as_str(), "ready", "../central").await;
    let tampered = Tenant::find_or_fail(&id).await.unwrap();

    let error = run(&tampered, note_count()).await.unwrap_err();
    assert!(
        matches!(&error, Error::Misconfigured(message) if message.contains("safe database name")),
        "{error}"
    );
    assert!(!matches!(tenancy::database::exists(&tampered).await, Ok(true)));

    common::delete_tenant_row(id.as_str()).await;
}

#[laravel::test(app = common::create)]
async fn a_taken_domain_rolls_back_the_whole_new_tenant(_app: Application) {
    setup_central().await;
    let owner = tenant("owner").await;
    let taken = owner.primary_domain().await.unwrap().unwrap();
    let id = unique_id("late");
    let free = Domain::parse(&format!("{id}.test")).unwrap();

    let error = provision::create(
        NewTenant::new(id.clone(), "late")
            .domain(free.clone())
            .domain(taken.clone()),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&error, Error::DomainTaken(domain) if *domain == taken),
        "{error}"
    );
    let late = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(late.status, TenantStatus::Failed);
    assert!(
        late.domains().await.unwrap().is_empty(),
        "the free domain was given back"
    );
    assert!(!tenancy::database::exists(&late).await.unwrap());
    assert_eq!(
        owner.domains().await.unwrap(),
        vec![taken],
        "the owner keeps its domain"
    );

    // The free domain can go to someone else now.
    let other = bare_tenant("other").await;
    other.add_domain(&free).await.unwrap();

    provision::delete(late).await.unwrap();
    cleanup([owner, other]).await;
}

#[laravel::test(app = common::create)]
async fn concurrent_creates_of_one_id_have_one_winner(_app: Application) {
    setup_central().await;
    let id = unique_id("rush");

    let results =
        futures::future::join_all((0..5).map(|_| provision::create(NewTenant::new(id.clone(), "rush")))).await;

    let winners: Vec<&Tenant> = results.iter().filter_map(|result| result.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    for result in &results {
        if let Err(error) = result {
            assert!(matches!(error, Error::TenantExists(taken) if *taken == id), "{error}");
        }
    }
    let winner = winners[0].clone();
    assert_eq!(winner.status, TenantStatus::Ready);
    assert_eq!(run(&winner, note_count()).await.unwrap().unwrap(), 0);

    cleanup([winner]).await;
}

#[laravel::test(app = common::create)]
async fn registry_write_errors_surface_and_leave_nothing_behind(_app: Application) {
    setup_central().await;
    // The central database rejects ids and domains that start with `reject-`.
    let rejected = unique_id("reject");
    let error = provision::create(NewTenant::new(rejected.clone(), "rejected"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("rejected by a test trigger"), "{error}");
    assert!(!matches!(error, Error::TenantExists(_) | Error::DatabaseTaken(_)));
    assert_eq!(Tenant::find(&rejected).await.unwrap(), None);

    let acme = bare_tenant("acme").await;
    let domain = Domain::parse(&format!("reject-{}.test", acme.id)).unwrap();
    let error = acme.add_domain(&domain).await.unwrap_err();
    assert!(error.to_string().contains("rejected by a test trigger"), "{error}");
    assert!(!matches!(error, Error::DomainTaken(_)));
    assert_eq!(acme.domains().await.unwrap(), Vec::<Domain>::new());

    // A rejected domain during creation fails the whole tenant.
    let id = unique_id("half");
    let error = provision::create(NewTenant::new(id.clone(), "half").domain(domain))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("rejected by a test trigger"), "{error}");
    let half = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(half.status, TenantStatus::Failed);
    assert!(!tenancy::database::exists(&half).await.unwrap());

    provision::delete(half).await.unwrap();
    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn a_sqlite_file_that_cannot_be_deleted_is_an_error_not_a_silent_leftover(_app: Application) {
    if common::driver() != common::TestDriver::Sqlite {
        return;
    }
    setup_central().await;
    let stuck = bare_tenant("stuck").await;
    let file = format!("{}/{}.sqlite", common::sqlite_directory(), stuck.database_name());
    // A directory where the journal file would be can't be removed as a file.
    let blocker = format!("{file}-journal");
    std::fs::create_dir(&blocker).unwrap();

    let error = tenancy::database::drop(&stuck).await.unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error}");
    assert!(error.to_string().starts_with("tenant database file: "), "{error}");

    std::fs::remove_dir(&blocker).unwrap();
    cleanup([stuck]).await;
}

/// A `failed` registry row whose database doesn't exist, as a failed provisioning leaves it.
async fn failed_tenant(label: &str) -> Tenant {
    let id = unique_id(label);
    common::insert_tenant_row(id.as_str(), "failed", &format!("tenancy_test_{id}")).await;
    Tenant::find_or_fail(&id).await.unwrap()
}

#[laravel::test(app = common::create)]
async fn concurrent_retries_of_a_failed_tenant_have_one_winner(_app: Application) {
    setup_central().await;
    let failed = failed_tenant("retry-rush").await;
    let domain = Domain::parse(&format!("{}.test", failed.id)).unwrap();

    let results = futures::future::join_all(
        (0..5).map(|_| provision::create(NewTenant::new(failed.id.clone(), "rush").domain(domain.clone()))),
    )
    .await;

    let winners: Vec<&Tenant> = results.iter().filter_map(|result| result.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    for result in &results {
        if let Err(error) = result {
            assert!(matches!(error, Error::TenantExists(id) if *id == failed.id), "{error}");
        }
    }
    // The losers didn't roll back the winner's database, domains, or status.
    let winner = Tenant::find_or_fail(&failed.id).await.unwrap();
    assert_eq!(winner.status, TenantStatus::Ready);
    assert!(tenancy::database::exists(&winner).await.unwrap());
    assert_eq!(winner.domains().await.unwrap(), vec![domain]);
    assert_eq!(run(&winner, note_count()).await.unwrap().unwrap(), 0);

    cleanup([winner]).await;
}

#[laravel::test(app = common::create)]
async fn a_retry_takes_the_new_name_and_data(_app: Application) {
    setup_central().await;
    let failed = failed_tenant("renamed").await;
    let mut new = NewTenant::new(failed.id.clone(), "Fixed name");
    new.data = serde_json::json!({ "plan": "fixed" });

    let retried = provision::create(new).await.unwrap();

    assert_eq!(retried.name, "Fixed name");
    assert_eq!(retried.data, serde_json::json!({ "plan": "fixed" }));
    assert_eq!(Tenant::find_or_fail(&failed.id).await.unwrap(), retried);
    cleanup([retried]).await;
}

#[laravel::test(app = common::create)]
async fn deleting_a_stale_failed_value_still_drops_the_retried_database(_app: Application) {
    setup_central().await;
    let stale = failed_tenant("stale").await;
    let retried = provision::create(NewTenant::new(stale.id.clone(), "stale"))
        .await
        .unwrap();
    run(&retried, insert_note("must not outlive the tenant"))
        .await
        .unwrap()
        .unwrap();

    // An admin page loaded the tenant while it was failed, then deletes it after the retry.
    provision::delete(stale).await.unwrap();

    assert_eq!(Tenant::find(&retried.id).await.unwrap(), None);
    assert!(
        !tenancy::database::exists(&retried).await.unwrap(),
        "no orphaned database"
    );
}

#[laravel::test(app = common::create)]
async fn deleting_a_stale_value_never_drops_a_later_tenant_with_the_same_id(_app: Application) {
    setup_central().await;
    let first = bare_tenant("reuse").await;
    provision::delete(first.clone()).await.unwrap();
    let second = provision::create(NewTenant::new(first.id.clone(), "second"))
        .await
        .unwrap();
    assert_eq!(second.database_name(), first.database_name());
    run(&second, insert_note("owned by the second tenant"))
        .await
        .unwrap()
        .unwrap();

    // A second delete with the old value, for example a retried job.
    provision::delete(first).await.unwrap();

    assert!(tenancy::database::exists(&second).await.unwrap());
    assert_eq!(
        run(&second, notes()).await.unwrap().unwrap(),
        vec!["owned by the second tenant".to_owned()]
    );
    assert_eq!(Tenant::find(&second.id).await.unwrap().as_ref(), Some(&second));
    cleanup([second]).await;
}

#[laravel::test(app = common::create)]
async fn unicode_names_and_large_data_round_trip_exactly(_app: Application) {
    setup_central().await;
    let id = unique_id("unicode");
    let name = "Ünïcödé GmbH 🏢 — 東京 'quoted' \"double\" \\ ; DROP TABLE tenants";
    let data = serde_json::json!({
        "blob": "x".repeat(512 * 1024),
        "nested": { "emoji": "🙂", "list": (0..1000).collect::<Vec<_>>() },
    });
    let mut new = NewTenant::new(id.clone(), name);
    new.data = data.clone();

    let created = provision::create(new).await.unwrap();

    let found = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(found.name, name);
    assert_eq!(found.data, data);
    assert_eq!(found, created);
    cleanup([created]).await;
}

fn app_with_creating_sqlite_server() -> Application {
    common::configure()
        .with_env("TENANCY_DATABASE_SERVER", format!("{}?mode=rwc", common::server()))
        .create()
}

#[laravel::test(app = app_with_creating_sqlite_server)]
async fn a_query_never_creates_a_missing_sqlite_tenant_file_even_if_the_server_asks_to(_app: Application) {
    if common::driver() != common::TestDriver::Sqlite {
        return;
    }
    setup_central().await;
    let vanished = bare_tenant("vanished").await;
    let file = format!("{}/{}.sqlite", common::sqlite_directory(), vanished.database_name());
    assert!(std::path::Path::new(&file).exists());
    tenancy::database::drop(&vanished).await.unwrap();

    assert!(run(&vanished, note_count()).await.unwrap().is_err());
    assert!(
        !std::path::Path::new(&file).exists(),
        "`mode=rwc` must not reach tenant URLs"
    );

    provision::delete(vanished).await.unwrap();
}
