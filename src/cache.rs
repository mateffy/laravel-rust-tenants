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

pub async fn get<T: DeserializeOwned>(name: &str) -> Result<Option<T>> {
    Ok(cache::get(&key(name)?).await?)
}

pub async fn put<T: Serialize>(name: &str, value: T, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<()> {
    Ok(cache::put(&key(name)?, value, ttl).await?)
}

pub async fn has(name: &str) -> Result<bool> {
    Ok(cache::has(&key(name)?).await?)
}

pub async fn forget(name: &str) -> Result<bool> {
    Ok(cache::forget(&key(name)?).await?)
}
