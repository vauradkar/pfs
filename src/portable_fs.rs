use std::num::NonZeroUsize;
use std::path::Path as StdPath;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;

use tokio::sync::Mutex;

#[cfg(not(target_arch = "wasm32"))]
use super::native::FsCache;
use crate::Path;
use crate::cache::Cache;
use crate::cache::NullCache;
use crate::filter::FilterSet;

/// Caching and filtering layers that sit above and below the `PortableFs`
#[derive(Clone)]
pub(crate) struct FsLayer {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) cache: Arc<Mutex<Box<dyn Cache>>>,
    pub filter_set: Arc<RwLock<FilterSet>>,
}

impl FsLayer {
    /// Creates a new FsLayer from given `cache` and `filter_set`
    pub fn new(cache: Box<dyn Cache>, filter_set: FilterSet) -> Self {
        Self {
            cache: Arc::new(Mutex::new(cache)),
            filter_set: Arc::new(RwLock::new(filter_set)),
        }
    }
}

/// Makes `base_dir` absolute, so that a later change of the process's working
/// directory cannot move the root of the filesystem. An empty path means the
/// current directory.
#[cfg(not(target_arch = "wasm32"))]
fn absolute_base_dir(base_dir: PathBuf) -> PathBuf {
    let base_dir = if base_dir.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        base_dir
    };
    std::path::absolute(&base_dir).unwrap_or_else(|e| {
        panic!(
            "failed to make base directory {} absolute: {e}",
            base_dir.display()
        )
    })
}

/// There is no working directory to resolve against on wasm32.
#[cfg(target_arch = "wasm32")]
fn absolute_base_dir(base_dir: PathBuf) -> PathBuf {
    base_dir
}

/// Represents a filesystem rooted at a base directory.
#[derive(Clone)]
pub struct PortableFs {
    // Root of the filesystem. Always absolute, except on wasm32.
    pub(crate) base_dir: PathBuf,
    pub(crate) layer: Arc<FsLayer>,
}

impl PortableFs {
    fn with(base_dir: PathBuf, cache: Box<dyn Cache>) -> Self {
        PortableFs {
            base_dir: absolute_base_dir(base_dir),
            layer: Arc::new(FsLayer::new(cache, FilterSet::new())),
        }
    }

    /// creates portable fs with cache
    ///
    /// A relative `base_dir` is resolved against the current working
    /// directory once, here.
    ///
    /// # Panics
    /// If `base_dir` is relative and the working directory is unavailable.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_cache(base_dir: PathBuf) -> Self {
        Self::with(
            base_dir,
            Box::new(FsCache::new(NonZeroUsize::new(1000).unwrap())),
        )
    }

    /// creates portable fs with out cache
    ///
    /// A relative `base_dir` is resolved against the current working
    /// directory once, here.
    ///
    /// # Panics
    /// If `base_dir` is relative and the working directory is unavailable.
    pub fn without_cache(base_dir: PathBuf) -> Self {
        Self::with(
            base_dir,
            Box::new(NullCache::new(NonZeroUsize::new(1000).unwrap())),
        )
    }

    /// Converts a relative Path to an absolute PathBuf based on the
    /// base_dir.
    ///
    /// # Arguments
    /// * `relative` - The relative Path to convert.
    ///
    /// # Returns
    /// * `PathBuf` - The absolute path corresponding to the relative path.
    pub fn as_abs_path(&self, relative: &Path) -> PathBuf {
        relative.append_to(&self.base_dir)
    }

    /// Converts a relative Path to a PathBuf relative to the root (empty base).
    ///
    /// # Arguments
    /// * `relative` - The relative Path to convert.
    ///
    /// # Returns
    /// * `PathBuf` - The path corresponding to the relative path from the root.
    pub fn as_relative_path(&self, relative: &Path) -> PathBuf {
        relative.append_to(StdPath::new(""))
    }

    /// Add new allow filter.
    /// Deny list overrides allow list
    pub fn allow_path<P: AsRef<StdPath>>(&mut self, path: P) {
        self.layer.filter_set.write().unwrap().allow_path(path);
    }

    /// Add new deby filter.
    /// Deny list overrides allow list
    pub fn deny_path<P: AsRef<StdPath>>(&mut self, path: P) {
        self.layer.filter_set.write().unwrap().deny_path(path);
    }

    /// Add an extension to allowed extention list
    pub fn allow_extension(&mut self, ext: &str) {
        self.layer.filter_set.write().unwrap().allow_extension(ext);
    }

    /// Add filename to allowed filename list
    pub fn allow_filename(&mut self, name: &str) {
        self.layer.filter_set.write().unwrap().allow_filename(name);
    }
}
