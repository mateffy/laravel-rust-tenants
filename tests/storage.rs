//! Tenant files. Each test tries to read another tenant's files, write outside the tenant's
//! directory, or leave files behind.

mod common;

use common::{bare_tenant, cleanup, setup_central, unique_id};
use laravel::storage;
use laravel::testing::prelude::*;
use tenancy::provision::{self, NewTenant};
use tenancy::{Error, Tenant, TenantStatus, run};

fn create_with_broken_migrations() -> Application {
    common::configure_with_migrations(laravel::db::migrations!("tests/broken_migrations")).create()
}

async fn put(tenant: &Tenant, path: &str, contents: &str) {
    let (path, contents) = (path.to_owned(), contents.to_owned());
    run(
        tenant,
        async move { tenancy::storage::disk()?.put(&path, contents).await },
    )
    .await
    .unwrap()
    .unwrap();
}

async fn files(tenant: &Tenant) -> Vec<String> {
    run(tenant, async { tenancy::storage::disk()?.all_files().await })
        .await
        .unwrap()
        .unwrap()
}

#[laravel::test(app = common::create)]
async fn files_are_per_tenant(_app: Application) {
    setup_central().await;
    let raw = storage::fake("local").unwrap();
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    put(&a, "invoices/7.pdf", "a's invoice").await;

    let read = run(&a, async { tenancy::storage::disk()?.get("invoices/7.pdf").await })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, b"a's invoice");
    let seen_by_b = run(&b, async { tenancy::storage::disk()?.exists("invoices/7.pdf").await })
        .await
        .unwrap()
        .unwrap();
    assert!(!seen_by_b);
    assert!(
        run(&b, async { tenancy::storage::disk()?.get("invoices/7.pdf").await })
            .await
            .unwrap()
            .is_err()
    );
    raw.assert_exists(&format!("tenants/{}/invoices/7.pdf", a.id)).await;
    assert_eq!(files(&a).await, vec!["invoices/7.pdf".to_owned()]);
    assert_eq!(files(&b).await, [] as [String; 0]);

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn a_tenant_whose_id_starts_with_another_id_sees_only_its_own_files(_app: Application) {
    setup_central().await;
    let _raw = storage::fake("local").unwrap();
    let a = bare_tenant("a").await;
    let longer = provision::create(NewTenant::new(
        tenancy::TenantId::new(format!("{}-b", a.id)).unwrap(),
        "b",
    ))
    .await
    .unwrap();

    put(&longer, "secret.txt", "of a-b").await;

    assert_eq!(files(&a).await, [] as [String; 0]);
    let read = run(&a, async {
        tenancy::storage::disk()?.exists("../{}-b/secret.txt").await
    })
    .await
    .unwrap();
    assert!(matches!(read, Err(Error::InvalidPath(_))));

    cleanup([a, longer]).await;
}

#[laravel::test(app = common::create)]
async fn paths_that_could_leave_the_tenant_directory_are_refused(_app: Application) {
    setup_central().await;
    let raw = storage::fake("local").unwrap();
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);
    put(&b, "secret.txt", "of b").await;

    let escapes = [
        format!("../{}/secret.txt", b.id),
        format!("x/../../{}/secret.txt", b.id),
        "/etc/passwd".to_owned(),
        format!("..\\{}\\secret.txt", b.id),
        String::new(),
        "a//b".to_owned(),
        "./a".to_owned(),
        "a/".to_owned(),
        "a\0b".to_owned(),
    ];
    for path in &escapes {
        let attempted = path.clone();
        let result = run(&a, async move {
            let path = attempted;
            let disk = tenancy::storage::disk()?;
            let read = disk.get(&path).await.map(|_| ());
            let write = disk.put(&path, "overwritten").await;
            let delete = disk.delete(&path).await;
            let copy = disk.copy(&path, "copy.txt").await;
            Ok::<_, Error>([read, write, delete, copy])
        })
        .await
        .unwrap()
        .unwrap();
        for attempt in result {
            assert!(matches!(attempt, Err(Error::InvalidPath(_))), "{path:?}: {attempt:?}");
        }
    }
    let read = run(&b, async { tenancy::storage::disk()?.get("secret.txt").await })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, b"of b", "b's file is untouched");

    // Encoded dots are file names, not parent directories: they stay inside the directory.
    put(&a, "%2e%2e/x.txt", "inside").await;
    raw.assert_exists(&format!("tenants/{}/%2e%2e/x.txt", a.id)).await;

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn the_tenant_disk_fails_closed_without_a_tenant(_app: Application) {
    setup_central().await;
    let _raw = storage::fake("local").unwrap();

    assert!(matches!(tenancy::storage::disk(), Err(Error::NoTenant)));
    let acme = bare_tenant("a").await;
    let in_central = run(&acme, tenancy::central(async { tenancy::storage::disk().map(|_| ()) }))
        .await
        .unwrap();
    assert!(matches!(in_central, Err(Error::NoTenant)));
    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn files_move_copy_and_report_their_size_inside_the_directory(_app: Application) {
    setup_central().await;
    let raw = storage::fake("local").unwrap();
    let a = bare_tenant("a").await;
    put(&a, "draft.txt", "12345").await;

    run(&a, async {
        let disk = tenancy::storage::disk()?;
        assert_eq!(disk.root(), format!("tenants/{}", tenancy::current()?.id()));
        assert_eq!(disk.path("x/y.txt")?, format!("{}/x/y.txt", disk.root()));
        assert_eq!(disk.size("draft.txt").await?, 5);
        disk.copy("draft.txt", "copies/draft.txt").await?;
        disk.move_to("draft.txt", "final.txt").await?;
        disk.delete("copies/draft.txt").await?;
        assert!(!disk.exists("draft.txt").await?);
        Ok::<_, Error>(())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(files(&a).await, vec!["final.txt".to_owned()]);
    raw.assert_exists(&format!("tenants/{}/final.txt", a.id)).await;

    cleanup([a]).await;
}

#[laravel::test(app = common::create)]
async fn deleting_a_tenant_deletes_its_files_and_only_its_files(_app: Application) {
    setup_central().await;
    let raw = storage::fake("local").unwrap();
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);
    put(&a, "x.txt", "a").await;
    put(&b, "x.txt", "b").await;

    provision::delete(a.clone()).await.unwrap();

    raw.assert_missing(&format!("tenants/{}/x.txt", a.id)).await;
    raw.assert_exists(&format!("tenants/{}/x.txt", b.id)).await;
    cleanup([b]).await;
}

#[laravel::test(app = common::create)]
async fn a_copy_gets_the_files_of_its_source_and_nothing_flows_back(_app: Application) {
    setup_central().await;
    let _raw = storage::fake("local").unwrap();
    let source = bare_tenant("source").await;
    put(&source, "logo.png", "logo").await;
    put(&source, "docs/contract.pdf", "contract").await;

    let mut new = NewTenant::new(unique_id("copy"), "copy");
    new.copy_of = Some(source.clone());
    let copy = provision::create(new).await.unwrap();

    assert_eq!(
        files(&copy).await,
        vec!["docs/contract.pdf".to_owned(), "logo.png".to_owned()]
    );
    put(&copy, "only-in-copy.txt", "x").await;
    assert_eq!(files(&source).await.len(), 2);

    cleanup([source, copy]).await;
}

#[laravel::test(app = create_with_broken_migrations)]
async fn a_failed_copy_leaves_no_files_behind(_app: Application) {
    setup_central().await;
    let _raw = storage::fake("local").unwrap();
    // The broken migrations fail on purpose, so the source is created by hand.
    let id = unique_id("source");
    common::insert_tenant_row(id.as_str(), "ready", &format!("tenancy_test_{id}")).await;
    let source = Tenant::find_or_fail(&id).await.unwrap();
    tenancy::database::create(&source).await.unwrap();
    tenancy::storage::disk_of(&source.id)
        .unwrap()
        .put("logo.png", "logo")
        .await
        .unwrap();

    let copy_id = unique_id("copy");
    let mut new = NewTenant::new(copy_id.clone(), "copy");
    new.copy_of = Some(source.clone());
    assert!(provision::create(new).await.is_err());

    let failed = Tenant::find_or_fail(&copy_id).await.unwrap();
    assert_eq!(failed.status, TenantStatus::Failed);
    assert_eq!(
        tenancy::storage::disk_of(&copy_id).unwrap().all_files().await.unwrap(),
        [] as [String; 0]
    );
    assert_eq!(
        tenancy::storage::disk_of(&source.id)
            .unwrap()
            .all_files()
            .await
            .unwrap(),
        vec!["logo.png".to_owned()]
    );

    provision::delete(failed).await.unwrap();
    tenancy::database::drop(&source).await.unwrap();
    common::delete_tenant_row(id.as_str()).await;
}

/// A prefix of `/` leaves no directory above the tenant directories.
fn create_without_prefix() -> Application {
    common::configure()
        .with_config(|config, _| "/".clone_into(&mut config.section_mut::<tenancy::TenancyConfig>().disk_prefix))
        .create()
}

#[laravel::test(app = create_without_prefix)]
async fn without_a_prefix_each_tenant_directory_is_at_the_disk_root(_app: Application) {
    setup_central().await;
    let raw = storage::fake("local").unwrap();
    let acme = bare_tenant("acme").await;

    put(&acme, "x.txt", "x").await;

    raw.assert_exists(&format!("{}/x.txt", acme.id)).await;
    cleanup([acme]).await;
}
