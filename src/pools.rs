//! Tenant connection pools. A pool opens on the first query and closes when it is unused while
//! more than `TENANCY_MAX_POOLS` pools are open, least recently used first.
//!
//! A scope holds a lease on its pool, so the pool of a running scope is never closed. A pool
//! with no lease can close at any time, and its next scope opens it again.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use laravel::db;

use crate::registry::config;
use crate::{Result, Tenant, database};

#[derive(Default)]
struct Pools {
    open: HashMap<String, Pool>,
    clock: u64,
}

struct Pool {
    leases: usize,
    last_used: u64,
}

static POOLS: LazyLock<Mutex<Pools>> = LazyLock::new(Default::default);

fn pools() -> MutexGuard<'static, Pools> {
    POOLS.lock().expect("tenant pools")
}

/// Keeps a tenant's pool open while it exists. When the last lease of a pool drops and more than
/// `TENANCY_MAX_POOLS` pools are open, the least recently used unused pools close.
#[derive(Debug)]
pub(crate) struct Lease {
    connection: String,
}

impl Lease {
    pub(crate) fn connection(&self) -> &str {
        &self.connection
    }
}

/// Opens `tenant`'s pool if necessary, and keeps it open until the lease is dropped. Then closes
/// the least recently used pools without a lease, while more than `TENANCY_MAX_POOLS` are open.
pub(crate) fn lease(tenant: &Tenant) -> Result<Lease> {
    let connection = database::register(tenant)?;
    let mut pools = pools();
    let used = pools.tick();
    let pool = pools.open.entry(connection.clone()).or_insert(Pool {
        leases: 0,
        last_used: used,
    });
    pool.leases += 1;
    pool.last_used = used;
    pools.close_over(config().max_pools);
    Ok(Lease { connection })
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut pools = pools();
        let used = pools.tick();
        if let Some(pool) = pools.open.get_mut(&self.connection) {
            pool.leases = pool.leases.saturating_sub(1);
            pool.last_used = used;
        }
        // Pools that stayed open because every pool was in use close now. A lease can drop
        // outside the application, where there is no pool to close.
        if laravel::context::Context::current().is_some() {
            pools.close_over(config().max_pools);
        }
    }
}

/// Stops tracking a pool that was closed elsewhere, for example before its database is dropped.
pub(crate) fn forget(connection: &str) {
    pools().open.remove(connection);
}

/// The number of tenant pools that are open.
pub fn open() -> usize {
    pools().open.len()
}

impl Pools {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn close_over(&mut self, max: usize) {
        while max > 0 && self.open.len() > max {
            let idle = self
                .open
                .iter()
                .filter(|(_, pool)| pool.leases == 0)
                .min_by_key(|(_, pool)| pool.last_used)
                .map(|(connection, _)| connection.clone());
            // Every pool is in use: stay over the limit until a scope ends.
            let Some(connection) = idle else { break };
            self.open.remove(&connection);
            crate::context::forget(&connection);
            db::manager().remove_connection(&connection);
        }
    }
}
