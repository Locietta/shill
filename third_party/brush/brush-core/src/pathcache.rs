//! Path cache

use crate::{error, variables};
use std::path::PathBuf;

/// shill: cached command location plus execution hit count for `hash`.
#[derive(Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct PathCacheEntry {
    path: PathBuf,
    hits: u64,
}

/// A cache of paths associated with names.
#[derive(Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PathCache {
    /// The cache itself.
    cache: std::collections::HashMap<String, PathCacheEntry>,
    /// shill: insertion order for deterministic `hash` / `hash -l` listing.
    #[cfg_attr(feature = "serde", serde(default))]
    order: Vec<String>,
    /// shill: last seen `PATH` value so mutating `PATH` invalidates stale automatic cache entries.
    #[cfg_attr(feature = "serde", serde(default))]
    last_path_env: Option<String>,
}

impl PathCache {
    /// Clears all elements from the cache.
    pub fn reset(&mut self) {
        self.cache.clear();
        self.order.clear();
        self.last_path_env = None;
    }

    /// shill: returns whether the hash table has no entries.
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// shill: iterates cached entries in insertion order as `(name, path, hits)`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &PathBuf, u64)> {
        self.order.iter().filter_map(|name| {
            self.cache
                .get(name)
                .map(|entry| (name.as_str(), &entry.path, entry.hits))
        })
    }

    /// shill: invalidates cached lookups if `PATH` has changed since the last observed value.
    /// Does not clear on initial observation so explicit `hash -p` entries installed before
    /// the first PATH lookup are preserved.
    pub(crate) fn sync_path_env(&mut self, current_path: &str) {
        match &self.last_path_env {
            None => {
                self.last_path_env = Some(current_path.to_owned());
            }
            Some(prev) if prev == current_path => {}
            Some(_) => {
                self.cache.clear();
                self.order.clear();
                self.last_path_env = Some(current_path.to_owned());
            }
        }
    }

    /// Returns the path associated with the given name.
    ///
    /// # Arguments
    ///
    /// * `name` - The name to lookup.
    pub fn get<S: AsRef<str>>(&self, name: S) -> Option<PathBuf> {
        self.cache.get(name.as_ref()).map(|e| e.path.clone())
    }

    /// Sets the path associated with the given name (with 0 hits).
    ///
    /// # Arguments
    ///
    /// * `name` - The name to set.
    /// * `path` - The path to associate with the name.
    pub fn set<T: Into<String>>(&mut self, name: T, path: PathBuf) {
        let key = name.into();
        if !self.cache.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.cache.insert(key, PathCacheEntry { path, hits: 0 });
    }

    /// shill: increments the execution hit count for a cached command name.
    pub fn record_hit<S: AsRef<str>>(&mut self, name: S) {
        if let Some(entry) = self.cache.get_mut(name.as_ref()) {
            entry.hits = entry.hits.saturating_add(1);
        }
    }

    /// Projects the cache into a shell value.
    pub fn to_value(&self) -> Result<variables::ShellValue, error::Error> {
        let pairs = self
            .iter()
            .map(|(k, v, _)| (Some(k.to_owned()), v.to_string_lossy().to_string()))
            .collect::<Vec<_>>();

        variables::ShellValue::associative_array_from_literals(variables::ArrayLiteral(pairs))
    }

    /// Removes the path associated with the given name, if there is one.
    /// Returns whether or not an entry was removed.
    ///
    /// # Arguments
    ///
    /// * `name` - The name to remove.
    pub fn unset<S: AsRef<str>>(&mut self, name: S) -> bool {
        let removed = self.cache.remove(name.as_ref()).is_some();
        if removed {
            self.order.retain(|k| k != name.as_ref());
        }
        removed
    }
}
