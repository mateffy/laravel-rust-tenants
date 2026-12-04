//! The default cache store, namespaced by the active tenant. Without a tenant these fail with
//! `Error::NoTenant`; global entries use `laravel::cache` directly.

use laravel::cache;
use laravel::time::ZonedDateTimeArithmetic;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Result, current};

/// The key `key` is stored under for the active tenant.
pub fn key(key: &str) -> Result<String> {
    Ok(format!("tenant:{}:{key}", current()?.id()))
}

/// The value of `name` for the active tenant, or `None` when it is missing.
pub async fn get<T: DeserializeOwned>(name: &str) -> Result<Option<T>> {
    Ok(cache::get(&key(name)?).await?)
}

/// Stores `value` under `name` for the active tenant, for `ttl`.
pub async fn put<T: Serialize>(name: &str, value: T, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<()> {
    Ok(cache::put(&key(name)?, value, ttl).await?)
}

/// Whether the active tenant has a value under `name`.
pub async fn has(name: &str) -> Result<bool> {
    Ok(cache::has(&key(name)?).await?)
}

/// Deletes the value of `name` for the active tenant. Returns whether a value was deleted.
pub async fn forget(name: &str) -> Result<bool> {
    Ok(cache::forget(&key(name)?).await?)
}
