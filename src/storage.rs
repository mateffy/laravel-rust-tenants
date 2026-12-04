//! The files of each tenant: a directory of its own on the disk that `TENANCY_DISK` names, such as
//! `tenants/acme/` on the `local` or the `s3` disk.
//!
//! ```ignore
//! let disk = tenancy::storage::disk()?;
//! disk.put("invoices/7.pdf", pdf).await?;      // tenants/acme/invoices/7.pdf
//! let pdf = disk.get("invoices/7.pdf").await?;
//! ```
//!
//! Each path is relative to the tenant's directory, and a path that could leave it is refused
//! with `Error::InvalidPath`. Without a tenant, [`disk`] returns `Error::NoTenant`.

use futures::TryStreamExt;
use laravel::storage::{self, Disk};

use crate::registry::config;
use crate::{Error, Result, TenantId, current};

/// The directory of one tenant on the tenant disk.
#[derive(Debug, Clone)]
pub struct TenantDisk {
    disk: Disk,
    root: String,
}

/// The active tenant's files.
pub fn disk() -> Result<TenantDisk> {
    disk_of(current()?.id())
}

/// The files of `tenant`, for code that runs outside its scope, such as provisioning.
pub fn disk_of(tenant: &TenantId) -> Result<TenantDisk> {
    let config = config();
    let prefix = config.disk_prefix.trim_matches('/');
    let root = if prefix.is_empty() {
        tenant.to_string()
    } else {
        format!("{prefix}/{tenant}")
    };
    Ok(TenantDisk {
        disk: storage::disk(&config.disk)?,
        root,
    })
}

impl TenantDisk {
    /// The tenant's directory on the disk, such as `tenants/acme`.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// The path of `path` on the disk, for APIs that take a disk path.
    pub fn path(&self, path: &str) -> Result<String> {
        Ok(format!("{}/{}", self.root, relative(path)?))
    }

    /// Stores `contents` at `path`.
    pub async fn put(&self, path: &str, contents: impl storage::Contents) -> Result<()> {
        Ok(self.disk.put(&self.path(path)?, contents).await?)
    }

    /// The contents of the file at `path`.
    pub async fn get(&self, path: &str) -> Result<Vec<u8>> {
        let bytes = self.disk.get(&self.path(path)?).await?;
        Ok(bytes.to_vec())
    }

    /// Whether a file exists at `path`.
    pub async fn exists(&self, path: &str) -> Result<bool> {
        Ok(self.disk.exists(&self.path(path)?).await?)
    }

    /// The size of the file at `path`, in bytes.
    pub async fn size(&self, path: &str) -> Result<u64> {
        Ok(self.disk.size(&self.path(path)?).await?)
    }

    /// Deletes the file at `path`. A missing file is not an error.
    pub async fn delete(&self, path: &str) -> Result<()> {
        Ok(self.disk.delete(&self.path(path)?).await?)
    }

    /// Copies the file at `from` to `to`, both in the tenant's directory.
    pub async fn copy(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (self.path(from)?, self.path(to)?);
        Ok(self.disk.copy(&from, &to).await?)
    }

    /// Moves the file at `from` to `to`, both in the tenant's directory.
    pub async fn move_to(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (self.path(from)?, self.path(to)?);
        Ok(self.disk.move_to(&from, &to).await?)
    }

    /// Every file of the tenant, relative to its directory, sorted.
    pub async fn all_files(&self) -> Result<Vec<String>> {
        if !self.disk.directory_exists(&self.root).await? {
            return Ok(Vec::new());
        }
        let prefix = format!("{}/", self.root);
        let mut files: Vec<String> = self
            .disk
            .all_files(&self.root)
            .map_ok(|path| path.strip_prefix(&prefix).unwrap_or(&path).to_owned())
            .try_collect()
            .await?;
        files.sort();
        Ok(files)
    }

    /// Deletes every file of the tenant.
    pub async fn delete_all(&self) -> Result<()> {
        Ok(self.disk.delete_directory(&self.root).await?)
    }

    /// Copies every file of this tenant to `target`.
    pub async fn copy_all_to(&self, target: &Self) -> Result<()> {
        for file in self.all_files().await? {
            self.disk
                .copy_to_disk_as(&target.disk, &self.path(&file)?, &target.path(&file)?)
                .await?;
        }
        Ok(())
    }
}

/// `path`, if it stays in the tenant's directory: no absolute paths, no `.` or `..` segments, no
/// empty segments, no backslashes, and no control characters.
fn relative(path: &str) -> Result<&str> {
    let valid = !path.is_empty()
        && path.len() <= 1024
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|segment| !matches!(segment, "" | "." | ".."));

    if valid {
        Ok(path)
    } else {
        Err(Error::InvalidPath(path.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_in_the_tenant_directory() {
        for path in [
            "a",
            "invoices/7.pdf",
            "a/b/c.txt",
            "..a",
            "a..",
            "%2e%2e/x",
            ".hidden",
            "a b.txt",
        ] {
            assert_eq!(relative(path).unwrap(), path);
        }
        for path in [
            "",
            "/",
            "/etc/passwd",
            "..",
            ".",
            "../b",
            "a/../../b",
            "a/..",
            "./a",
            "a/./b",
            "a//b",
            "a/",
            "a\\..\\b",
            "a\0b",
            "a\nb",
            &"a".repeat(1025),
        ] {
            assert!(matches!(relative(path), Err(Error::InvalidPath(_))), "{path:?}");
        }
    }
}
