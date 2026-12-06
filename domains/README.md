# laravel-tenants-domains

**Custom domains for [laravel-tenants](https://github.com/mateffy/laravel-rust-tenants).** A tenant proves that it owns a domain with a DNS TXT record. Only then does the domain identify the tenant.

Without a check, any tenant could add `app.acme.com` to its account and receive the traffic of that domain, as soon as the domain points at your app. This crate adds the check.

## Contents

- [How it works](#how-it-works)
- [Setup](#setup)
- [Claim a domain](#claim-a-domain)
- [The life cycle of a claim](#the-life-cycle-of-a-claim)
- [Events](#events)
- [Settings](#settings)
- [Rules](#rules)

## How it works

1. Your app calls `claim(&tenant, &domain)`. The crate stores a **claim** with a random token. The domain does not identify the tenant yet.
2. Your app shows the tenant a TXT record:

   ```
   _laravel-tenants.app.acme.com.  TXT  "laravel-tenants-verify=4kQ9…"
   ```

3. A scheduled task looks up the record: every minute at first, then less often.
4. When it finds the record, it adds the domain to the tenant with `Tenant::add_domain`. From then on, the domain identifies the tenant like any other domain.
5. Each day, the task looks up the record again. If the record is gone for 7 days, the task removes the domain from the tenant.

The crate does not change laravel-tenants. A domain that you add with `Tenant::add_domain` yourself works as before, without a check.

The crate does not route traffic, and it does not issue TLS certificates. Your host or your proxy does that, such as Laravel Cloud, Caddy, or Cloudflare.

## Setup

1. Add the crate, with the same database feature as laravel-tenants:

   ```toml
   # Cargo.toml
   [dependencies]
   laravel-tenants = { version = "0.3", default-features = false, features = ["postgres"] }
   laravel-tenants-domains = { version = "0.2", default-features = false, features = ["postgres"] }
   ```

2. Register the provider after `TenancyServiceProvider`:

   ```rust
   // src/app.rs
   .with_providers(|providers| {
       providers.add(TenancyServiceProvider::new(tenant_migrations()));
       providers.add(tenancy_domains::DomainsServiceProvider);
   })
   ```

3. Migrate the central database. This adds the `tenant_domain_claims` table:

   ```bash
   laravel migrate --database=central
   ```

4. Run the scheduler. The provider schedules the check every minute:

   ```bash
   * * * * * cd /path/to/app && laravel schedule:run
   ```

   Without a scheduler, call `tenancy_domains::check_due()` yourself, such as from a queued job.

## Claim a domain

```rust
use tenancy::Domain;
use tenancy_domains::{Claim, ClaimStatus, claim};

// The tenant enters a domain.
let domain = Domain::parse(&form.domain)?;
let claim = claim(&tenant, &domain).await?;

// Show the record to set.
claim.record_name();  // "_laravel-tenants.app.acme.com"
claim.record_value(); // "laravel-tenants-verify=4kQ9…"
claim.expires_at();   // when the claim expires without the record

// A "Check again" button.
let claim = Claim::find(id).await?.unwrap().check().await?;

// The domains of a tenant, with their status.
for claim in Claim::for_tenant(&tenant).await? {
    println!("{} {}", claim.domain, claim.status);
}

// Remove a domain. A verified domain no longer identifies the tenant.
claim.cancel().await?;
```

To verify a domain without a record, such as after your support team checked it, call `claim.approve()`. The crate does not look up the record of an approved domain again.

## The life cycle of a claim

```text
pending ──record found──▶ verified ──record gone──▶ failing ──7 days──▶ lost
   │                         ▲                         │
   └──72 hours──▶ expired    └──────record back────────┘
```

| Status | The domain identifies the tenant | Next check |
|---|---|---|
| `pending` | No | After 1 minute, then 5 minutes, 15 minutes, and 1 hour, as the claim gets older |
| `verified` | Yes | After 24 hours. Never, for an approved claim. |
| `failing` | Yes, for the grace period | After 1 hour |
| `expired` | No | Never. Claim the domain again to restart. |
| `lost` | No | Never. Claim the domain again to restart. |

When the DNS does not answer, the claim keeps its status, and the next check is after 1 hour. A DNS failure never removes a domain.

## Events

The crate dispatches an event for each change. Each event has the claim as it is after the change.

| Event | When |
|---|---|
| `DomainVerified` | The record was found, or the claim was approved. |
| `DomainFailing` | The record of a verified domain is gone. |
| `DomainRecovered` | The record of a failing domain is back. |
| `DomainLost` | The record stayed away for the grace period. The domain was removed. |
| `ClaimExpired` | The record was not set in time. |

For example, to email the tenant when its domain starts to fail:

```rust
use laravel::event::{Event, listener};
use tenancy_domains::events::DomainFailing;

#[listener(queued)]
pub async fn warn_tenant(event: Event<DomainFailing>) -> laravel::Result<()> {
    // event.claim.tenant_id, event.claim.domain, event.claim.removed_at()
    Ok(())
}
```

## Settings

| Variable | Default | What it is |
|---|---|---|
| `TENANCY_DOMAINS_RECORD` | `_laravel-tenants` | The label in front of the domain that holds the TXT record. |
| `TENANCY_DOMAINS_NAMESERVERS` | the servers of the operating system; Cloudflare on targets without DNS settings, such as WASIX | The DNS servers to ask, such as `1.1.1.1,8.8.8.8`. The application does not boot with a value that is not an IP address. |
| `TENANCY_DOMAINS_PENDING_HOURS` | `72` | How long a tenant has to set the record. |
| `TENANCY_DOMAINS_RECHECK_HOURS` | `24` | How often the record of a verified domain is checked again. |
| `TENANCY_DOMAINS_GRACE_HOURS` | `168` | How long a domain keeps working after its record is gone. |

## Rules

- **Only the record decides.** Two tenants may claim the same domain. The tenant whose token is in the record gets it. While a different tenant has the domain, the claim stays `pending`.
- **Central domains can't be claimed.** `claim` returns `Error::DomainTaken` for a domain in `TENANCY_CENTRAL_DOMAINS`.
- **Checks are safe on many servers.** Each run moves a claim's next check before it looks up the record, so only one server checks each claim.
- **Answers are not cached.** Each check asks the DNS servers again.
- **A deleted tenant takes its claims with it.** The table has a foreign key to `tenants`.

## License

MIT
