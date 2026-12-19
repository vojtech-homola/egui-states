//! Per-mount configuration and the routing snapshot captured at accept time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use super::web::{DEFAULT_MAX_SIZE, LoadError, WebSite};
use crate::file_transfer::engine::DOWNLOAD_PATH;

/// Prefixes omit the trailing slash. The root prefix is empty.
fn prefix(mount: &str) -> Result<&str, LoadError> {
    let path = mount.strip_suffix('/').unwrap_or(mount);
    if !mount.starts_with('/')
        || path.contains(['%', '?', '#', '\\'])
        || path.chars().any(|c| c.is_control() || c.is_whitespace())
        || path
            .split('/')
            .skip(1)
            .any(|s| matches!(s, "" | "." | ".."))
        || reserved(path)
    {
        return Err(LoadError::Invalid(format!(
            "invalid or reserved web mount {mount:?}"
        )));
    }
    Ok(path)
}

pub(super) fn reserved(path: &str) -> bool {
    path == DOWNLOAD_PATH.trim_end_matches('/') || path.starts_with(DOWNLOAD_PATH)
}

fn absolute(path: &Path) -> Result<PathBuf, LoadError> {
    std::path::absolute(path)
        .map_err(|e| LoadError::Invalid(format!("invalid web page path {}: {e}", path.display())))
}

/// Active sites only, longest prefix first. Updates copy just the prefixes
/// and Arc handles when a connection still uses the previous table.
pub(crate) type Routes = Vec<(String, Arc<WebSite>)>;

#[derive(Default)]
pub(crate) struct WebMounts {
    registry: RwLock<Registry>,
    #[cfg(test)]
    pub(crate) before_load: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct Registry {
    routes: Arc<Routes>,
    configured: HashMap<String, (PathBuf, u64)>,
    /// Only lifecycle operations on the same prefix wait for each other.
    changes: HashMap<String, Arc<Mutex<()>>>,
}

impl WebMounts {
    pub(crate) fn new(root: Option<&Path>) -> Result<Self, LoadError> {
        let mut mounts = Self::default();
        if let Some(path) = root {
            mounts
                .registry
                .get_mut()
                .configured
                .insert(String::new(), (absolute(path)?, DEFAULT_MAX_SIZE));
        }
        Ok(mounts)
    }

    pub(crate) fn routes(&self) -> Arc<Routes> {
        self.registry.read().routes.clone()
    }

    #[cfg(test)]
    pub(crate) fn pending_changes(&self, prefix: &str) -> usize {
        self.registry.read().changes.get(prefix).map_or(0, |lock| {
            // Exclude the registry's own reference.
            Arc::strong_count(lock) - 1
        })
    }

    pub(crate) fn path(&self, mount: &str) -> Result<Option<PathBuf>, LoadError> {
        let prefix = prefix(mount)?;
        Ok(self
            .registry
            .read()
            .configured
            .get(prefix)
            .map(|(path, _)| path.clone()))
    }

    pub(crate) fn is_running(&self, mount: &str) -> Result<bool, LoadError> {
        let prefix = prefix(mount)?;
        Ok(self
            .registry
            .read()
            .routes
            .iter()
            .any(|(key, _)| key == prefix))
    }

    pub(crate) fn start(
        &self,
        mount: &str,
        path: Option<&Path>,
        max_size: Option<u64>,
    ) -> Result<(), LoadError> {
        let prefix = prefix(mount)?;
        let path = path.map(absolute).transpose()?;
        self.change(prefix, || {
            let previous = self.registry.read().configured.get(prefix).cloned();
            let limit = max_size
                .or_else(|| previous.as_ref().map(|(_, size)| *size))
                .unwrap_or(DEFAULT_MAX_SIZE);
            let path = path
                .or_else(|| previous.map(|(path, _)| path))
                .ok_or_else(|| LoadError::MissingPath(mount.to_owned()))?;

            // No registry or server lock is held during filesystem I/O.
            #[cfg(test)]
            {
                let hook = self.before_load.lock().take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            let site = Arc::new(WebSite::load(&path, limit)?);
            let mut registry = self.registry.write();
            registry.configured.insert(prefix.to_owned(), (path, limit));
            let routes = Arc::make_mut(&mut registry.routes);
            let old = if let Some((_, current)) = routes.iter_mut().find(|(key, _)| key == prefix) {
                Some(std::mem::replace(current, site))
            } else {
                let index = routes.partition_point(|(key, _)| key.len() > prefix.len());
                routes.insert(index, (prefix.to_owned(), site));
                None
            };
            drop(registry);
            drop(old);
            Ok(())
        })
    }

    pub(crate) fn stop(&self, mount: &str) -> Result<(), LoadError> {
        let prefix = prefix(mount)?;
        self.change(prefix, || {
            let mut registry = self.registry.write();
            if let Some(index) = registry.routes.iter().position(|(key, _)| key == prefix) {
                let old = Arc::make_mut(&mut registry.routes).remove(index);
                drop(registry);
                drop(old);
            }
            Ok(())
        })
    }

    fn change(
        &self,
        prefix: &str,
        operation: impl FnOnce() -> Result<(), LoadError>,
    ) -> Result<(), LoadError> {
        let lock = self
            .registry
            .write()
            .changes
            .entry(prefix.to_owned())
            .or_default()
            .clone();
        let result = {
            let _guard = lock.lock();
            operation()
        };
        let mut registry = self.registry.write();
        // Just the registry and this operation remain. A queued operation
        // would have cloned the lock under the same registry lock.
        if Arc::strong_count(&lock) == 2 {
            registry.changes.remove(prefix);
        }
        drop(lock);
        result
    }
}
