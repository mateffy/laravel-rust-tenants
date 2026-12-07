//! The life cycle of a domain claim, against the DNS server in `common::dns`.

mod common;

use common::dns::{self, Answer};
use common::{cleanup, domain, publish, tenant};
use laravel::event;
use laravel::testing::prelude::*;
use tenancy::{Domain, Error};
use tenancy_domains::events::{ClaimExpired, DomainFailing, DomainLost, DomainRecovered, DomainVerified};
use tenancy_domains::{Claim, ClaimStatus, check_due, claim};

#[laravel::test(app = common::create)]
async fn a_claim_identifies_the_tenant_only_after_its_record_is_found(app: Application) {
    let tenant = tenant(&app, "acme").await;
    let domain = domain(&tenant);

    let pending = claim(&tenant, &domain).await.unwrap();
    assert_eq!(pending.status, ClaimStatus::Pending);
    assert_eq!(pending.record_name(), format!("_laravel-tenants.{domain}"));
    assert!(pending.record_value().starts_with("laravel-tenants-verify="));
    assert!(pending.expires_at().is_some());
    assert_eq!(tenant.domains().await.unwrap(), Vec::<Domain>::new());

    let still_pending = pending.check().await.unwrap();
    assert_eq!(still_pending.status, ClaimStatus::Pending);
    assert!(still_pending.checked_at().is_some());
    assert_eq!(tenant.domains().await.unwrap(), Vec::<Domain>::new());

    let events = event::fake();
    publish(&still_pending);
    let verified = still_pending.check().await.unwrap();

    assert_eq!(verified.status, ClaimStatus::Verified);
    assert!(verified.verified_at().is_some());
    assert_eq!(verified.expires_at(), None);
    assert_eq!(tenant.domains().await.unwrap(), vec![domain.clone()]);
    events.assert_dispatched_where::<DomainVerified>(|event| event.claim.domain == domain);
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn a_record_with_a_different_value_does_not_verify(app: Application) {
    let tenant = tenant(&app, "wrong").await;
    let pending = claim(&tenant, &domain(&tenant)).await.unwrap();
    dns::set(
        &pending.record_name(),
        Answer::Txt(vec!["laravel-tenants-verify=someone-else".to_owned()]),
    );

    assert_eq!(pending.check().await.unwrap().status, ClaimStatus::Pending);
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn a_pending_claim_is_checked_less_often_and_expires(app: Application) {
    let tenant = tenant(&app, "slow").await;
    let mut pending = claim(&tenant, &domain(&tenant)).await.unwrap();
    let claimed = pending.claimed_at().as_second();

    for (travel, wait) in [(0, 60), (20, 300), (120, 900), (600, 3600)] {
        app.travel_to(laravel::time::Timestamp::from_second(claimed + travel * 60).unwrap());
        pending = pending.check().await.unwrap();
        let now = claimed + travel * 60;
        assert_eq!(
            pending.next_check_at().unwrap().as_second(),
            now + wait,
            "after {travel} minutes"
        );
    }

    let events = event::fake();
    app.travel(73.hours());
    let expired = pending.check().await.unwrap();

    assert_eq!(expired.status, ClaimStatus::Expired);
    assert_eq!(expired.next_check_at(), None);
    events.assert_dispatched::<ClaimExpired>();
    assert_eq!(
        Claim::find(expired.id).await.unwrap().unwrap().status,
        ClaimStatus::Expired
    );

    let unchanged = expired.clone().check().await.unwrap();
    assert_eq!(unchanged, expired);

    let again = claim(&tenant, &expired.domain).await.unwrap();
    assert_eq!(again.status, ClaimStatus::Pending);
    assert_eq!(again.record_value(), expired.record_value());
    assert_eq!(again.id, expired.id);
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn a_verified_domain_that_loses_its_record_is_removed_after_the_grace_period(app: Application) {
    let tenant = tenant(&app, "moved").await;
    let domain = domain(&tenant);
    let pending = claim(&tenant, &domain).await.unwrap();
    publish(&pending);
    let verified = pending.check().await.unwrap();

    app.freeze_time();
    let rechecked = verified.check().await.unwrap();
    assert_eq!(rechecked.status, ClaimStatus::Verified);
    assert_eq!(
        rechecked.next_check_at().unwrap().as_second(),
        laravel::now().timestamp().as_second() + 24 * 3600
    );

    let events = event::fake();
    dns::remove(&rechecked.record_name());
    let failing = rechecked.check().await.unwrap();
    assert_eq!(failing.status, ClaimStatus::Failing);
    assert!(failing.failing_since().is_some());
    assert!(failing.removed_at().is_some());
    events.assert_dispatched::<DomainFailing>();
    assert_eq!(
        tenant.domains().await.unwrap(),
        vec![domain.clone()],
        "the domain works during the grace period"
    );

    publish(&failing);
    let recovered = failing.check().await.unwrap();
    assert_eq!(recovered.status, ClaimStatus::Verified);
    assert_eq!(recovered.failing_since(), None);
    events.assert_dispatched::<DomainRecovered>();

    dns::remove(&recovered.record_name());
    let failing = recovered.check().await.unwrap();
    app.travel(3.days());
    let still_failing = failing.check().await.unwrap();
    assert_eq!(still_failing.status, ClaimStatus::Failing);
    assert_eq!(
        Claim::find(still_failing.id).await.unwrap().unwrap().status,
        ClaimStatus::Failing
    );

    app.travel(5.days());
    let lost = still_failing.check().await.unwrap();
    assert_eq!(lost.status, ClaimStatus::Lost);
    assert_eq!(tenant.domains().await.unwrap(), Vec::<Domain>::new());
    events.assert_dispatched::<DomainLost>();
    assert_eq!(Claim::find(lost.id).await.unwrap().unwrap().status, ClaimStatus::Lost);
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn a_dns_failure_changes_nothing(app: Application) {
    let tenant = tenant(&app, "outage").await;
    let pending = claim(&tenant, &domain(&tenant)).await.unwrap();
    publish(&pending);
    let verified = pending.check().await.unwrap();

    app.freeze_time();
    dns::set(&verified.record_name(), Answer::Fail);
    let checked = verified.check().await.unwrap();

    assert_eq!(checked.status, ClaimStatus::Verified);
    assert_eq!(
        checked.next_check_at().unwrap().as_second(),
        laravel::now().timestamp().as_second() + 3600
    );
    assert_eq!(
        Claim::find(checked.id).await.unwrap().unwrap().status,
        ClaimStatus::Verified
    );
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn the_record_decides_between_two_tenants(app: Application) {
    let owner = tenant(&app, "owner").await;
    let other = tenant(&app, "other").await;
    let domain = domain(&owner);

    let first = claim(&owner, &domain).await.unwrap();
    publish(&first);
    first.check().await.unwrap();

    let second = claim(&other, &domain).await.unwrap();
    publish(&second);
    let second = second.check().await.unwrap();

    assert_eq!(
        second.status,
        ClaimStatus::Pending,
        "the domain still belongs to the first tenant"
    );
    assert_eq!(other.domains().await.unwrap(), Vec::<Domain>::new());
    assert!(matches!(second.approve().await, Err(Error::DomainTaken(_))));
    cleanup(owner).await;
    cleanup(other).await;
}

#[laravel::test(app = common::create)]
async fn a_domain_the_tenant_already_has_verifies(app: Application) {
    let tenant = tenant(&app, "manual").await;
    let domain = domain(&tenant);
    tenant.add_domain(&domain).await.unwrap();

    let pending = claim(&tenant, &domain).await.unwrap();
    publish(&pending);

    assert_eq!(pending.check().await.unwrap().status, ClaimStatus::Verified);
    cleanup(tenant).await;
}

/// Which claim it is. Not when it was checked: `check_due` in a test that runs at the same
/// time can check any claim that is due.
fn identity(claim: &Claim) -> (i64, String, String) {
    (claim.id, claim.domain.to_string(), claim.record_value())
}

#[laravel::test(app = common::create)]
async fn claiming_again_returns_the_claim(app: Application) {
    let tenant = tenant(&app, "twice").await;
    let domain = domain(&tenant);

    let first = claim(&tenant, &domain).await.unwrap();
    let second = claim(&tenant, &Domain::parse(&domain.to_string().to_uppercase()).unwrap())
        .await
        .unwrap();
    assert_eq!(identity(&first), identity(&second));

    let other = claim(&tenant, &Domain::parse(&format!("www.{domain}")).unwrap())
        .await
        .unwrap();
    let all = Claim::for_tenant(&tenant).await.unwrap();
    assert_eq!(
        all.iter().map(identity).collect::<Vec<_>>(),
        [identity(&first), identity(&other)]
    );
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn the_record_name_leaves_out_the_port(app: Application) {
    let tenant = tenant(&app, "port").await;
    let pending = claim(&tenant, &Domain::parse("notes.acme.test:8000").unwrap())
        .await
        .unwrap();

    assert_eq!(pending.record_name(), "_laravel-tenants.notes.acme.test");
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn central_domains_cannot_be_claimed(app: Application) {
    let tenant = tenant(&app, "greedy").await;

    let result = claim(&tenant, &Domain::parse("central.test").unwrap()).await;

    assert!(matches!(result, Err(Error::DomainTaken(_))));
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn an_approved_claim_is_verified_without_a_record_and_not_checked_again(app: Application) {
    let tenant = tenant(&app, "support").await;
    let domain = domain(&tenant);
    let events = event::fake();

    let approved = claim(&tenant, &domain).await.unwrap().approve().await.unwrap();

    assert_eq!(approved.status, ClaimStatus::Verified);
    assert_eq!(approved.next_check_at(), None);
    assert_eq!(tenant.domains().await.unwrap(), vec![domain]);
    events.assert_dispatched::<DomainVerified>();
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn cancelling_a_claim_removes_its_domain(app: Application) {
    let tenant = tenant(&app, "cancel").await;
    let domain = domain(&tenant);
    let verified = claim(&tenant, &domain).await.unwrap().approve().await.unwrap();
    let pending = claim(&tenant, &Domain::parse(&format!("www.{domain}")).unwrap())
        .await
        .unwrap();
    let ids = [verified.id, pending.id];

    verified.cancel().await.unwrap();
    pending.cancel().await.unwrap();

    assert_eq!(tenant.domains().await.unwrap(), Vec::<Domain>::new());
    for id in ids {
        assert_eq!(Claim::find(id).await.unwrap(), None);
    }
    cleanup(tenant).await;
}

#[laravel::test(app = common::create)]
async fn the_scheduled_check_checks_the_claims_that_are_due(app: Application) {
    let tenant = tenant(&app, "due").await;
    let due = claim(&tenant, &domain(&tenant)).await.unwrap();
    publish(&due);
    let not_due = claim(&tenant, &Domain::parse(&format!("www.{}", domain(&tenant))).unwrap())
        .await
        .unwrap();
    let not_due = not_due.check().await.unwrap();
    publish(&not_due);

    app.freeze_time();
    let checked = check_due().await.unwrap();

    assert!(checked >= 1);
    assert_eq!(
        Claim::find(due.id).await.unwrap().unwrap().status,
        ClaimStatus::Verified
    );
    assert_eq!(
        Claim::find(not_due.id).await.unwrap().unwrap().status,
        ClaimStatus::Pending,
        "checked a minute from now"
    );
    cleanup(tenant).await;
}

fn with_failing_listener() -> Application {
    common::configure()
        .with_events(|events, _| {
            events.listen(async |_: event::Event<DomainVerified>| -> laravel::Result<()> {
                Err(laravel::Error::msg("the mail server is down"))
            });
        })
        .create()
}

#[laravel::test(app = with_failing_listener)]
async fn a_failing_check_does_not_stop_the_others(app: Application) {
    let tenant = tenant(&app, "listener").await;
    let pending = claim(&tenant, &domain(&tenant)).await.unwrap();
    publish(&pending);

    assert!(check_due().await.unwrap() >= 1);
    assert_eq!(
        Claim::find(pending.id).await.unwrap().unwrap().status,
        ClaimStatus::Verified
    );
    cleanup(tenant).await;
}

fn with_system_nameservers() -> Application {
    common::configure()
        .with_envs([("TENANCY_DOMAINS_NAMESERVERS", "")])
        .create()
}

#[laravel::test(app = with_system_nameservers)]
async fn the_servers_of_the_operating_system_answer_without_nameservers(app: Application) {
    let tenant = tenant(&app, "system").await;
    let pending = claim(&tenant, &Domain::parse("app.laravel-tenants.invalid").unwrap())
        .await
        .unwrap();

    assert_eq!(pending.check().await.unwrap().status, ClaimStatus::Pending);
    cleanup(tenant).await;
}

#[laravel::test]
async fn nameservers_that_are_not_ip_addresses_stop_the_boot() {
    let error = common::configure()
        .with_envs([("TENANCY_DOMAINS_NAMESERVERS", "1.1.1.1,[::1]:53,dns.example.com")])
        .create()
        .boot()
        .await
        .expect_err("booting should fail")
        .to_string();

    assert!(
        error.contains("`dns.example.com` in TENANCY_DOMAINS_NAMESERVERS"),
        "{error}"
    );
    assert!(!error.contains("1.1.1.1"), "{error}");
}

#[test]
fn statuses_display_as_their_names() {
    let names: Vec<String> = [
        ClaimStatus::Pending,
        ClaimStatus::Verified,
        ClaimStatus::Failing,
        ClaimStatus::Expired,
        ClaimStatus::Lost,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();

    assert_eq!(names, ["pending", "verified", "failing", "expired", "lost"]);
}
