use std::collections::HashMap;
use std::path::Path as StdPath;
use std::path::PathBuf;
use std::sync::Arc;

use async_recursion::async_recursion;
use futures_lite::StreamExt;
use log::warn;
use tokio::sync::mpsc::Sender;

use super::portable_fs::lookup_or_load;
use crate::Error;
use crate::FileInfo;
use crate::FileStat;
use crate::Path;
use crate::filter::FilterLevel;
use crate::portable_fs::FsLayer;

pub(crate) struct DirWalker {
    /// Root of the `PortableFs`. Filters and cache keys are relative to it.
    base_dir: PathBuf,
    /// Prefix removed from the paths reported to the caller, which are also
    /// the keys of `lookup`. May be a directory below `base_dir`.
    strip_prefix: PathBuf,
    layer: Arc<FsLayer>,
    chunk_size: usize,
    max_depth: Option<usize>,
    tx: Option<Sender<Vec<FileInfo>>>,
    lookup: HashMap<PathBuf, FileStat>,
    with_sha: bool,
}

fn strip_prefix<'a>(path: &'a StdPath, prefix: &StdPath) -> Result<&'a StdPath, Error> {
    path.strip_prefix(prefix).map_err(|e| Error::Read {
        what: "strip_prefix".into(),
        how: e.to_string(),
    })
}

impl DirWalker {
    #[allow(clippy::too_many_arguments)]
    pub fn create<P: AsRef<StdPath>>(
        base_dir: P,
        strip_prefix: P,
        layer: Arc<FsLayer>,
        chunk_size: usize,
        max_depth: Option<usize>,
        tx: Option<Sender<Vec<FileInfo>>>,
        lookup: HashMap<PathBuf, FileStat>,
        with_sha: bool,
    ) -> Self {
        Self {
            base_dir: base_dir.as_ref().to_path_buf(),
            strip_prefix: strip_prefix.as_ref().to_path_buf(),
            layer,
            chunk_size,
            max_depth,
            tx,
            lookup,
            with_sha,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn walk_dir<P: AsRef<StdPath>>(
        full_path: P,
        base_dir: P,
        layer: Arc<FsLayer>,
        chunk_size: usize,
        max_depth: Option<usize>,
        with_sha: bool,
    ) -> Result<Vec<FileInfo>, Error> {
        let full_path = full_path.as_ref().to_path_buf();
        let base_dir = base_dir.as_ref().to_path_buf();
        let mut items = Vec::with_capacity(chunk_size);
        let dir_walker = DirWalker::create(
            base_dir.clone(),
            base_dir,
            layer,
            chunk_size,
            max_depth,
            None,
            HashMap::new(),
            with_sha,
        );
        dir_walker.walk_recursive(&full_path, 0, &mut items).await?;
        Ok(items)
    }

    async fn write_chunks(&self, chunks: &mut Vec<FileInfo>) -> Result<(), Error> {
        if let Some(tx) = &self.tx {
            tx.send(std::mem::take(chunks))
                .await
                .map_err(|e| Error::Sync {
                    what: "failed to tx".to_owned(),
                    how: e.to_string(),
                })?;
            if chunks.capacity() < self.chunk_size {
                chunks.reserve(self.chunk_size - chunks.capacity());
            }
        }
        Ok(())
    }

    async fn push_and_send(&self, chunks: &mut Vec<FileInfo>, item: FileInfo) -> Result<(), Error> {
        if self.tx.is_some() {
            chunks.push(item);
            if chunks.len() == self.chunk_size {
                self.write_chunks(chunks).await?;
            }
        } else {
            chunks.push(item);
        }
        Ok(())
    }

    /// Walk a directory tree up to a specified depth
    pub async fn walk_dir_stream<P: AsRef<StdPath>>(&self, full_path: &P) -> Result<(), Error> {
        let mut items = Vec::with_capacity(self.chunk_size);
        self.walk_recursive(full_path.as_ref(), 0, &mut items)
            .await?;
        if !items.is_empty() {
            self.write_chunks(&mut items).await?;
        }
        Ok(())
    }

    #[async_recursion]
    async fn walk_recursive(
        &self,
        dir_path: &StdPath,
        current_depth: usize,
        chunks: &mut Vec<FileInfo>,
    ) -> Result<(), Error> {
        // Stop if we've reached max depth
        if current_depth > *self.max_depth.as_ref().unwrap_or(&usize::MAX) {
            return Ok(());
        }

        // Read directory entries
        let mut entries = async_fs::read_dir(&dir_path)
            .await
            .map_err(|e| Error::Read {
                what: dir_path.to_string_lossy().to_string(),
                how: e.to_string(),
            })?;

        // Process each entry
        while let Some(entry) = entries.next().await {
            let entry = entry.map_err(|e| Error::Read {
                what: "walkdir".into(),
                how: e.to_string(),
            })?;
            let entry_path = entry.path();

            let base_relative_path = strip_prefix(&entry_path, &self.base_dir)?;
            let reported_path = strip_prefix(&entry_path, &self.strip_prefix)?;
            // On Windows a directory can hold names that a `Path` rejects.
            // Skip those rather than failing the whole walk.
            let (cache_key, portable_path) = match (
                Path::try_from(base_relative_path),
                Path::try_from(reported_path),
            ) {
                (Ok(key), Ok(path)) => (key, path),
                (Err(e), _) | (_, Err(e)) => {
                    warn!("skipping {}: {e}", entry_path.display());
                    continue;
                }
            };
            let stats =
                lookup_or_load(self.layer.clone(), &entry_path, &cache_key, self.with_sha).await?;
            let is_dir = stats.is_directory;
            let filter_level = self
                .layer
                .filter_set
                .read()
                .unwrap()
                .matches(base_relative_path, is_dir)
                .unwrap();
            if filter_level == FilterLevel::Deny {
                continue;
            } else if filter_level == FilterLevel::Allow {
                let skip_push = self
                    .lookup
                    .get(reported_path)
                    .map(|s| s == &stats)
                    .unwrap_or(false);
                if !skip_push {
                    self.push_and_send(
                        chunks,
                        FileInfo {
                            path: portable_path,
                            stats,
                        },
                    )
                    .await?;
                }
            }

            if !is_dir {
                continue;
            }

            // Recursively walk subdirectories
            self.walk_recursive(&entry_path, current_depth + 1, chunks)
                .await?;
        }

        if !chunks.is_empty() {
            self.write_chunks(chunks).await?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::num::NonZero;

    use super::*;
    use crate::TestRoot;
    use crate::cache::NullCache;
    use crate::filter::FilterSet;
    async fn setup_test(fset: FilterSet) -> (TestRoot, Vec<FileInfo>) {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let full_path = root.root.path();
        let strip_prefix = full_path;
        let layer = Arc::new(FsLayer::new(
            Box::new(NullCache::new(NonZero::new(100).unwrap())),
            fset,
        ));

        let flist = DirWalker::walk_dir(full_path, strip_prefix, layer, 2, None, true)
            .await
            .unwrap();
        (root, flist)
    }

    #[tokio::test]
    async fn test_selective_allow() {
        let mut fset = FilterSet::new();
        fset.allow_path("dir1");
        let (_root, flist) = setup_test(fset).await;

        for info in flist {
            assert!(
                info.path.to_string().starts_with("dir1"),
                "for {}",
                info.path
            );
        }
    }

    fn check_expected(found: &[FileInfo], expected: &[&str]) {
        let mut expected: HashSet<String> = expected.iter().map(|s| s.to_string()).collect();

        for info in found {
            assert!(expected.remove(&info.path.to_string()), "for {}", info.path);
        }
        assert!(expected.is_empty(), "{:?}", expected);
    }

    #[tokio::test]
    async fn test_selective_deny() {
        let mut fset = FilterSet::new();
        fset.allow_path("dir1");
        fset.allow_extension("txt");
        let (_root, flist) = setup_test(fset).await;

        for info in flist {
            assert!(
                info.path.to_string().starts_with("dir1"),
                "for {}",
                info.path
            );
        }
    }

    #[tokio::test]
    async fn test_allow_ext() {
        let mut fset = FilterSet::new();
        fset.allow_extension("txt");
        fset.allow_extension("rs");
        let (_root, flist) = setup_test(fset).await;

        let expected = [
            "file1.txt",
            "file2.txt",
            "dir1/file3.txt",
            "dir1/dir2/file4.txt",
            "dir3/file6.txt",
            "dir1/file8.rs",
        ];
        check_expected(&flist, &expected);
    }

    #[tokio::test]
    async fn test_selective_deny_with_ext() {
        let mut fset = FilterSet::new();
        fset.allow_extension("txt");
        fset.deny_path("dir3");
        let (_root, flist) = setup_test(fset).await;

        let expected = [
            "file1.txt",
            "file2.txt",
            "dir1/file3.txt",
            "dir1/dir2/file4.txt",
        ];
        check_expected(&flist, &expected);
    }

    #[tokio::test]
    async fn test_allow_and_deny() {
        let mut fset = FilterSet::new();
        fset.allow_path("dir1");
        fset.deny_path("dir1/dir2");

        let (_root, flist) = setup_test(fset).await;

        let expected = ["dir1/file3.txt", "dir1", "dir1/file7.md", "dir1/file8.rs"];
        check_expected(&flist, &expected);
    }

    #[tokio::test]
    async fn test_allow_denied() {
        let mut fset = FilterSet::new();
        fset.allow_path("dir1/dir2");
        fset.deny_path("dir1");

        let (_root, flist) = setup_test(fset).await;

        let expected = [];
        check_expected(&flist, &expected);
    }
}
