//! Host → tenant identification. Caches tenant *ids* only, never rows (which may hold secrets).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::registry::{config, is_central};
use crate::{Domain, Result, Tenant, TenantId};

type Entry = (Option<TenantId>, Instant);

/// The cached hosts, and how many times an entry was forgotten. A lookup that overlaps a
/// `forget` may have read the registry before the change, so it doesn't cache its answer.
#[derive(Default)]
struct Cache {
    entries: HashMap<Domain, Entry>,
    forgotten: u64,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

pub(crate) enum Resolution {
    Tenant(Box<Tenant>, Domain),
    Central,
    Unknown,
}

pub(crate) async fn resolve(host: &str) -> Result<Resolution> {
    let Ok(domain) = Domain::parse(host) else {
        return Ok(Resolution::Unknown);
    };

    if is_central(&domain) {
        return Ok(Resolution::Central);
    }

    let ttl = Duration::from_secs(config().resolver_ttl_seconds);
    let Some(id) = tenant_id(&domain, ttl).await? else {
        return Ok(Resolution::Unknown);
    };

    let Some(tenant) = Tenant::find(&id).await? else {
        forget(&domain);
        return Ok(Resolution::Unknown);
    };
    Ok(Resolution::Tenant(Box::new(tenant), domain))
}

async fn tenant_id(domain: &Domain, ttl: Duration) -> Result<Option<TenantId>> {
    let forgotten = {
        let cache = CACHE.lock().expect("resolver cache");
        if let Some((id, at)) = cache.entries.get(domain).cloned()
            && at.elapsed() < ttl
        {
            return Ok(id);
        }
        cache.forgotten
    };

    let id = Tenant::id_for_domain(domain).await?;
    let mut cache = CACHE.lock().expect("resolver cache");
    if cache.forgotten == forgotten {
        cache.entries.insert(domain.clone(), (id.clone(), Instant::now()));
    }
    Ok(id)
}

/// The id of the tenant that has `domain`, from the cache when it is fresh.
pub(crate) async fn tenant_of(domain: &Domain) -> Result<Option<TenantId>> {
    tenant_id(domain, Duration::from_secs(config().resolver_ttl_seconds)).await
}

pub(crate) fn forget(domain: &Domain) {
    let mut cache = CACHE.lock().expect("resolver cache");
    cache.entries.remove(domain);
    cache.forgotten += 1;
}
