//! Host → tenant identification. Caches tenant *ids* only, never rows (which may hold secrets).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::registry::{config, is_central};
use crate::{Domain, Result, Tenant, TenantId};

type Entry = (Option<TenantId>, Instant);

static CACHE: LazyLock<Mutex<HashMap<Domain, Entry>>> = LazyLock::new(Default::default);

pub(crate) enum Resolution {
    Tenant(Tenant, Domain),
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

    Ok(match Tenant::find(&id).await? {
        Some(tenant) => Resolution::Tenant(tenant, domain),
        None => {
            forget(&domain);
            Resolution::Unknown
        }
    })
}

async fn tenant_id(domain: &Domain, ttl: Duration) -> Result<Option<TenantId>> {
    if let Some((id, at)) = CACHE.lock().expect("resolver cache").get(domain).cloned()
        && at.elapsed() < ttl
    {
        return Ok(id);
    }

    let id = Tenant::id_for_domain(domain).await?;
    CACHE
        .lock()
        .expect("resolver cache")
        .insert(domain.clone(), (id.clone(), Instant::now()));
    Ok(id)
}

pub(crate) fn forget(domain: &Domain) {
    CACHE.lock().expect("resolver cache").remove(domain);
}
