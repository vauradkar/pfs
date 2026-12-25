use std::path::Path as StdPath;
use std::sync::Arc;

use log::debug;
use log::error;
use tokio::sync::MutexGuard;
use tokio::sync::mpsc::Sender;

use super::dir_walker::DirWalker;
use crate::Directory;
use crate::Error;
use crate::FileInfo;
use crate::FileStat;
use crate::Path;
use crate::PortableFs;
use crate::RecursiveDirList;
use crate::cache::Cache;
use crate::filter::FilterLevel;
use crate::portable_fs::FsLayer;

pub(crate) async fn lookup_or_load(
    layer: Arc<FsLayer>,
    path: &StdPath,
    portable_path: &Path,
    with_sha: bool,
) -> Result<FileStat, Error> {
    // A cached entry satisfies the request if it's a directory (which never
    // has a sha), the caller doesn't need a sha, or it already has one.
    fn satisfies(stats: &FileStat, with_sha: bool) -> bool {
        stats.is_directory || !with_sha || stats.sha256.is_some()
    }

    {
        let mut cache = layer.cache.lock().await;
        if cache.contains_key(portable_path)
            && let Some(stats) = cache.get(portable_path)
            && satisfies(stats, with_sha)
        {
            return Ok(stats.clone());
        }
    }

    use crate::FileStat;
    let stats = FileStat::from_path(path, with_sha).await?;

    let mut cache = layer.cache.lock().await;
    if let Some(existing) = cache.get(portable_path)
        && satisfies(existing, with_sha)
    {
        return Ok(existing.clone());
    }
    // Either not cached yet, or cached without a sha256 that we now have -
    // update the cache entry.
    cache.put(portable_path.clone(), stats.clone());
    Ok(stats)
}

impl PortableFs {
    /// Read the contents of the given directory path and returns its
    /// entries.
    ///
    /// # Arguments
    /// * `path` - The path to the directory to browse.
    /// * `with_sha` - Whether to compute a sha256 digest for files. When
    ///   `false`, file entries are returned with `sha256` set to `None`.
    ///
    /// # Returns
    /// * `Result<Directory, Error>` - The directory entries or an error
    ///   message.
    pub async fn read_dir(&self, path: &Path, with_sha: bool) -> Result<Directory, Error> {
        let full_path = self.as_abs_path(path);
        let mut items = Vec::new();
        for item in DirWalker::walk_dir(
            full_path,
            self.base_dir.clone(),
            self.layer.clone(),
            20,
            Some(0),
            with_sha,
        )
        .await?
        {
            use crate::DirectoryEntry;

            items.push(DirectoryEntry::try_from(&item)?);
        }

        // Sort: directories first, then files, both alphabetically
        items.sort_by(|a, b| match (a.stats.is_directory, b.stats.is_directory) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        });

        Ok(Directory {
            current_path: path.clone(),
            items,
        })
    }

    /// Recursively walks directory `path` and returns files and their metadata
    /// under the directory tree.
    ///
    /// # Arguments
    /// * `path` - The path to the directory to browse.
    /// * `with_sha` - Whether to compute a sha256 digest for files. When
    ///   `false`, file entries are returned with `sha256` set to `None`.
    ///
    /// # Returns
    /// * `Result<Vec<FileInfo>, Error>` - The directory entries or an error
    ///   message.
    pub async fn read_dir_recurse(
        &self,
        path: &Path,
        with_sha: bool,
    ) -> Result<Vec<FileInfo>, Error> {
        DirWalker::walk_dir(
            self.as_abs_path(path),
            self.base_dir.clone(),
            self.layer.clone(),
            20,
            None,
            with_sha,
        )
        .await
    }

    /// Exchanges file deltas by sending FileInfo objects for the given
    /// destination path over the provided channel.
    ///
    /// # Arguments
    /// * `tx` - The channel sender to transmit FileInfo objects.
    /// * `delta` - The DeltaRequest containing the destination path to recurse.
    /// * `chunk_size` - max size of a chunk before it is sent across the
    ///   channel
    pub async fn exchange_deltas(
        &self,
        tx: Sender<Vec<FileInfo>>,
        delta: RecursiveDirList,
        chunk_size: usize,
    ) {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let full_path = self.as_abs_path(&delta.base_dir);
        let strip_prefix = if let Some(parent) = delta.base_dir.parent() {
            self.as_abs_path(&parent)
        } else {
            full_path.clone()
        };
        let mut lookup: HashMap<PathBuf, FileStat> = HashMap::new();
        for item in delta.deltas {
            let stats = item.stats;
            lookup.insert(self.as_relative_path(&item.path), stats);
        }
        debug!(
            "exchange_deltas base_dir: {} full_path:{} dest:{}",
            self.base_dir.display(),
            full_path.display(),
            delta.base_dir
        );
        let dir_walker = DirWalker::create(
            self.base_dir.clone(),
            strip_prefix,
            self.layer.clone(),
            chunk_size,
            None,
            Some(tx),
            lookup,
            true,
        );
        if let Err(e) = dir_walker.walk_dir_stream(&full_path).await {
            error!("exchange_deltas error: {}", e);
        }
    }

    /// Returns `Error::InvalidPath` unless the filters allow the file `path`.
    ///
    /// Must be called before touching the filesystem, so that callers cannot
    /// learn whether a denied file exists.
    fn check_file_allowed(&self, path: &Path) -> Result<(), Error> {
        let level = self
            .layer
            .filter_set
            .read()
            .unwrap()
            .matches(self.as_relative_path(path), false)?;
        if level == FilterLevel::Allow {
            Ok(())
        } else {
            Err(Error::InvalidPath {
                what: format!("path is denied by filters: {path}"),
            })
        }
    }

    async fn create_all(&self, path: &Path) -> Result<(), String> {
        let full_path = self.as_abs_path(path);
        tokio::fs::create_dir_all(&full_path).await.map_err(|e| {
            error!("Failed to create directory {} {}", e, full_path.display());
            format!("Failed to create directories: {e}")
        })?;
        Ok(())
    }

    /// Writes data to a file at the specified path, optionally overwriting if
    /// the file exists. Fails with `Error::InvalidPath` if the filters deny
    /// the path.
    ///
    /// # Arguments
    /// * `path` - The path to the file to write.
    /// * `data` - The data to write to the file.
    /// * `overwrite` - Whether to overwrite the file if it already exists.
    /// * `stats` - value to update the file stats to
    ///
    /// # Returns
    /// * `Result<(), String>` - Ok if successful, or an error message.
    pub async fn write(
        &self,
        path: &Path,
        data: &[u8],
        overwrite: bool,
        stats: &FileStat,
    ) -> Result<(), Error> {
        use crate::utils::parse_system_time;

        self.check_file_allowed(path)?;
        let full_path = self.as_abs_path(path);
        if full_path.exists() && !overwrite {
            return Err(Error::FileExists(full_path.to_string_lossy().to_string()));
        }

        if let Some(parent) = path.parent() {
            self.create_all(&parent).await.map_err(|e| Error::Create {
                what: path.parent().unwrap().to_string(),
                how: e,
            })?;
        }
        tokio::fs::write(&full_path, data)
            .await
            .map_err(|e| Error::Write {
                what: full_path.to_str().unwrap().into(),
                how: e.to_string(),
            })?;
        let mtime = parse_system_time(&stats.mtime)?;
        let full_path_clone = full_path.clone();
        // Update mtime of the file if stats provided
        let ret = tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            let file = std::fs::File::options()
                .append(true)
                .open(&full_path_clone)?;
            file.set_modified(mtime)
        })
        .await
        .map_err(|e| Error::Write {
            what: full_path.to_str().unwrap().into(),
            how: e.to_string(),
        })?
        .map_err(|e| Error::Write {
            what: full_path.to_str().unwrap().into(),
            how: e.to_string(),
        });
        if ret.is_ok() {
            let mut cache = self.get_cache().await;
            cache.put(path.clone(), stats.clone());
        }
        ret
    }

    /// Deletes the file at the specified path.
    ///
    /// Fails with `Error::InvalidPath` if the filters deny the path.
    pub async fn delete_file(&self, path: &Path) -> Result<(), Error> {
        self.check_file_allowed(path)?;
        let full_path = self.as_abs_path(path);
        let metadata = if let Ok(m) = full_path.metadata() {
            m
        } else {
            return Err(Error::InvalidArgument("File does not exist".to_string()));
        };
        if metadata.is_dir() {
            return Err(Error::InvalidArgument("Path is a directory".to_string()));
        }
        let ret = tokio::fs::remove_file(&full_path)
            .await
            .map_err(|e| Error::Delete {
                what: full_path.to_str().unwrap().into(),
                how: e.to_string(),
            });
        if ret.is_ok() {
            let mut cache = self.get_cache().await;
            cache.pop(path);
        }
        ret
    }

    /// Reads the contents of the file at the specified path.
    ///
    /// Fails with `Error::InvalidPath` if the filters deny the path.
    pub async fn read_file(&self, path: &Path) -> Result<Vec<u8>, Error> {
        self.check_file_allowed(path)?;
        let full_path = self.as_abs_path(path);
        let metadata = if let Ok(m) = full_path.metadata() {
            m
        } else {
            return Err(Error::InvalidArgument("File does not exist".to_string()));
        };
        if metadata.is_dir() {
            return Err(Error::InvalidArgument("Path is a directory".to_string()));
        }
        tokio::fs::read(&full_path).await.map_err(|e| Error::Read {
            what: full_path.to_str().unwrap().into(),
            how: e.to_string(),
        })
    }

    pub(crate) async fn get_cache(&'_ self) -> MutexGuard<'_, Box<dyn Cache>> {
        self.layer.cache.lock().await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::SystemTime;

    use tokio::sync::mpsc;

    use super::*;
    use crate::FileInfo;
    use crate::FileStat;
    use crate::RecursiveDirList;
    use crate::TestRoot;
    use crate::cache::CacheStats;
    use crate::hash::Sha256Builder;
    use crate::hash::Sha256String;
    use crate::utils::format_system_time;
    use crate::utils::parse_system_time;

    fn temp_files(root: &TestRoot) -> Vec<String> {
        root.files
            .keys()
            .map(|e| e.as_os_str().to_string_lossy().to_string())
            .collect()
    }

    #[tokio::test]
    async fn test_recurse_path() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        let r = fs
            .read_dir_recurse(&Path::try_from(&StdPath::new("").to_owned()).unwrap(), true)
            .await
            .unwrap();

        println!("r: {r:#?}");
        root.are_synced(&fs, &r).await.unwrap();
    }

    #[tokio::test]
    async fn test_browse_path() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        // Browse the directory
        let portable_path = Path::try_from(&StdPath::new("").to_owned()).unwrap();
        let directory = fs.read_dir(&portable_path, true).await.unwrap();

        // Assert the directory contains the file
        let mut entries: HashSet<String> = ["file1.txt", "file2.txt", "dir1", "dir3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(directory.items.len(), 4);
        for entry in &directory.items {
            println!("entry name: {}", entry.name);
            assert!(entries.remove(&entry.name));
        }
        assert!(entries.is_empty());
        root.match_entries(&fs, &directory);
    }

    async fn get_deltas(
        path: &str,
        sync_items: Vec<FileInfo>,
    ) -> (HashSet<String>, Vec<FileInfo>, Vec<String>) {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());
        let (a, b) = get_deltas_with(path, sync_items, &fs).await;
        (a, b, temp_files(&root))
    }

    async fn get_deltas_with(
        path: &str,
        sync_items: Vec<FileInfo>,
        fs: &PortableFs,
    ) -> (HashSet<String>, Vec<FileInfo>) {
        // Set up the channel
        let (tx, mut rx) = mpsc::channel(10);
        let delta = RecursiveDirList {
            base_dir: Path::try_from(&StdPath::new(path).to_owned()).unwrap(),
            deltas: sync_items,
        };

        // Call exchange_deltas
        fs.exchange_deltas(tx, delta, 10).await;

        // Assert the channel received the correct FileInfo
        let mut received_items = Vec::new();
        while let Some(items) = rx.recv().await {
            received_items.extend(items);
        }
        println!("received_items: {:#?}", received_items);
        let mut received_files = HashSet::new();
        received_items.iter().for_each(|i| {
            received_files.insert(i.path.to_string());
        });
        (received_files, received_items)
    }

    #[tokio::test]
    async fn test_exchange_deltas_rootdir() {
        let (expected_files, _, temp_files) = get_deltas("", vec![]).await;
        let mut files_found = 0;
        for file in &temp_files {
            files_found += 1;
            assert!(
                expected_files.contains(file),
                "{:?} Missing file: {} ",
                expected_files,
                file
            );
        }
        assert_eq!(
            files_found,
            expected_files.len(),
            "Expected files: {:?}",
            expected_files
        );
    }

    #[tokio::test]
    async fn test_exchange_deltas_subdir() {
        let (expected_files, _, temp_files) = get_deltas("dir1", vec![]).await;
        let mut files_found = 0;
        for file in &temp_files {
            if file.contains("dir1") && file != "dir1" {
                files_found += 1;
                assert!(
                    expected_files.contains(file),
                    "{:?} Missing file: {} ",
                    expected_files,
                    file
                );
            }
        }
        assert_eq!(
            files_found,
            expected_files.len(),
            "Expected files: {:?}",
            expected_files
        );
    }

    #[tokio::test]
    async fn test_exchange_deltas_sends_empty() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());
        let (expected_files, sync_items) = get_deltas_with("dir1", vec![], &fs).await;
        let mut files_found = 0;
        for file in &temp_files(&root) {
            if file.contains("dir1") && file != "dir1" {
                files_found += 1;
                assert!(
                    expected_files.contains(file),
                    "{:?} Missing file: {} ",
                    expected_files,
                    file
                );
            }
        }
        assert_eq!(
            files_found,
            expected_files.len(),
            "Expected files: {:?}",
            expected_files
        );
        let (expected_files, sync_items) = get_deltas_with("dir1", sync_items, &fs).await;
        assert!(expected_files.is_empty());
        assert!(sync_items.is_empty());
    }

    #[tokio::test]
    async fn test_exchange_deltas_nested_respects_deny() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.deny_path("dir1/dir2");

        let (files, _) = get_deltas_with("dir1/dir2", vec![], &fs).await;
        assert!(files.is_empty(), "denied files returned: {files:?}");
    }

    #[tokio::test]
    async fn test_exchange_deltas_nested_respects_allow() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.allow_path("dir1/dir2");

        // Reported paths are relative to the parent of the requested directory.
        let (files, items) = get_deltas_with("dir1/dir2", vec![], &fs).await;
        let expected: HashSet<String> = ["dir2/file4.txt", "dir2/dir_empty1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(files, expected);

        // Sending the same items back matches everything on disk.
        let (files, _) = get_deltas_with("dir1/dir2", items, &fs).await;
        assert!(files.is_empty(), "unchanged files resent: {files:?}");
    }

    #[tokio::test]
    async fn test_exchange_deltas_nested_does_not_mix_cache_entries() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let base = root.root.path();
        std::fs::create_dir(base.join("dir2")).unwrap();
        std::fs::write(base.join("dir2/file4.txt"), b"top level").unwrap();
        let fs = PortableFs::with_cache(base.to_path_buf());

        // Caches dir1/dir2/file4.txt (empty), reported as dir2/file4.txt.
        get_deltas_with("dir1/dir2", vec![], &fs).await;

        let path = Path::try_from(["dir2"].as_slice()).unwrap();
        let dir = fs.read_dir(&path, true).await.unwrap();
        assert_eq!(dir.items.len(), 1);
        assert_eq!(dir.items[0].stats.size, 9);
    }

    #[tokio::test]
    async fn test_exchange_deltas_none_sha_in_delta() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        let fpath: &[&str] = &["dir1", "delta_none_sha.txt"];
        let portable_path = Path::try_from(fpath).unwrap();
        let data: &[u8] = b"hello delta";
        let stats = write_file(&fs, &portable_path, data).await;
        assert!(stats.sha256.is_some());

        // First pass with an empty delta: everything in dir1, including our
        // new file with a real sha256, comes back.
        let (files, items) = get_deltas_with("dir1", vec![], &fs).await;
        assert!(files.contains(&portable_path.to_string()));
        let first_pass = items
            .iter()
            .find(|i| i.path == portable_path)
            .expect("file should be present in first pass");
        assert_eq!(first_pass.stats, stats);

        // Simulate a caller whose prior listing was fetched with
        // with_sha=false: every entry it sends back as the "delta" has
        // sha256 set to None even though size/mtime/is_directory are
        // otherwise an exact match for what's on disk.
        let delta_items: Vec<FileInfo> = items
            .into_iter()
            .map(|mut item| {
                item.stats.sha256 = None;
                item
            })
            .collect();

        // Nothing on disk actually changed, but a None sha256 must not be
        // treated as "matches whatever the real sha is" - files should
        // still be reported back (with their real sha256 recomputed, not
        // left as None), while directories (which never carry a sha) are
        // still correctly recognized as unchanged and skipped.
        let (files2, items2) = get_deltas_with("dir1", delta_items, &fs).await;
        assert!(files2.contains(&portable_path.to_string()));
        let second_pass = items2
            .iter()
            .find(|i| i.path == portable_path)
            .expect("file should still be reported when incoming sha is None");
        assert_eq!(second_pass.stats, stats);

        for item in &items2 {
            assert!(
                !item.stats.is_directory,
                "unchanged directory {} should not be resent",
                item.path
            );
            assert!(
                item.stats.sha256.is_some(),
                "resent file {} should carry a real sha256",
                item.path
            );
        }
    }

    async fn write_file(fs: &PortableFs, portable_path: &Path, data: &[u8]) -> FileStat {
        let modified = SystemTime::now();
        let stats = FileStat {
            size: data.len() as u64,
            mtime: format_system_time(modified),
            is_directory: false,
            sha256: Some(
                data.sha256_build()
                    .await
                    .unwrap()
                    .sha256_string()
                    .await
                    .unwrap(),
            ),
        };

        fs.write(portable_path, data, true, &stats).await.unwrap();
        stats
    }

    #[tokio::test]
    async fn test_write() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        let fpath: &[&str] = &["test_file.txt"];
        let portable_path = Path::try_from(fpath).unwrap();
        let data: &[u8] = b"Hello, world!";
        let stats = write_file(&fs, &portable_path, data).await;

        // Assert the file exists and contains the correct data
        let full_path = fs.as_abs_path(&portable_path);
        assert!(full_path.exists());
        let contents = tokio::fs::read(&full_path).await.unwrap();
        assert_eq!(contents, data);
        let metadata = tokio::fs::metadata(&full_path).await.unwrap();
        assert_eq!(metadata.len(), data.len() as u64);
        assert_eq!(
            parse_system_time(&stats.mtime).unwrap(),
            metadata.modified().unwrap()
        );
        assert_eq!(
            stats.sha256.as_ref().unwrap(),
            &data
                .sha256_build()
                .await
                .unwrap()
                .sha256_string()
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn test_delete_file() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        // Create a test file
        let portable_path = Path::try_from(&StdPath::new("test_file.txt").to_owned()).unwrap();
        let full_path = fs.as_abs_path(&portable_path);
        tokio::fs::write(&full_path, b"Hello, world!")
            .await
            .unwrap();

        // Delete the file
        fs.delete_file(&portable_path).await.unwrap();

        // Assert the file no longer exists
        assert!(!full_path.exists());
    }

    #[tokio::test]
    async fn test_write_without_overwrite() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());
        let path = Path::try_from(["dir1", "new.txt"].as_slice()).unwrap();
        let full_path = fs.as_abs_path(&path);
        let stats = FileStat {
            size: 5,
            mtime: format_system_time(SystemTime::now()),
            is_directory: false,
            sha256: None,
        };

        // A new file can be created, but not replaced.
        fs.write(&path, b"first", false, &stats).await.unwrap();
        assert_eq!(std::fs::read(&full_path).unwrap(), b"first");
        let err = fs.write(&path, b"other", false, &stats).await.unwrap_err();
        assert!(matches!(err, Error::FileExists(_)), "{err}");
        assert_eq!(std::fs::read(&full_path).unwrap(), b"first");

        fs.write(&path, b"other", true, &stats).await.unwrap();
        assert_eq!(std::fs::read(&full_path).unwrap(), b"other");
    }

    #[tokio::test]
    async fn test_read_and_delete_reject_missing_file_and_directory() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        for (name, message) in [
            ("missing.txt", "File does not exist"),
            ("dir1", "Path is a directory"),
        ] {
            let path = Path::try_from([name].as_slice()).unwrap();
            let expected = Error::InvalidArgument(message.to_string());
            assert_eq!(fs.read_file(&path).await.unwrap_err(), expected);
            assert_eq!(fs.delete_file(&path).await.unwrap_err(), expected);
        }
        assert!(root.root.path().join("dir1/file3.txt").exists());
    }

    /// Asserts that read, write and delete of the existing file `path` are all
    /// rejected by the filters and leave the file untouched.
    async fn assert_file_ops_denied(fs: &PortableFs, path: &Path) {
        let full_path = fs.as_abs_path(path);
        std::fs::write(&full_path, b"original").unwrap();
        let stats = FileStat::from_path(&full_path, true).await.unwrap();

        let denied = |e: Error| matches!(e, Error::InvalidPath { .. });
        assert!(denied(fs.read_file(path).await.unwrap_err()));
        assert!(denied(
            fs.write(path, b"changed", true, &stats).await.unwrap_err()
        ));
        assert!(denied(fs.delete_file(path).await.unwrap_err()));
        assert_eq!(std::fs::read(&full_path).unwrap(), b"original");
    }

    async fn assert_file_ops_allowed(fs: &PortableFs, path: &Path) {
        write_file(fs, path, b"data").await;
        assert_eq!(fs.read_file(path).await.unwrap(), b"data");
        fs.delete_file(path).await.unwrap();
        assert!(!fs.as_abs_path(path).exists());
    }

    #[tokio::test]
    async fn test_file_ops_respect_denied_path() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.deny_path("dir1/dir2");

        let denied = Path::try_from(["dir1", "dir2", "file4.txt"].as_slice()).unwrap();
        assert_file_ops_denied(&fs, &denied).await;
        let allowed = Path::try_from(["dir1", "file3.txt"].as_slice()).unwrap();
        assert_file_ops_allowed(&fs, &allowed).await;
    }

    #[tokio::test]
    async fn test_file_ops_respect_allowed_path() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.allow_path("dir1");

        let denied = Path::try_from(["dir3", "file6.txt"].as_slice()).unwrap();
        assert_file_ops_denied(&fs, &denied).await;
        let allowed = Path::try_from(["dir1", "file3.txt"].as_slice()).unwrap();
        assert_file_ops_allowed(&fs, &allowed).await;
    }

    #[tokio::test]
    async fn test_file_ops_respect_extension_and_filename() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let denied = Path::try_from(["dir1", "file7.md"].as_slice()).unwrap();
        let allowed = Path::try_from(["dir1", "file3.txt"].as_slice()).unwrap();

        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.allow_extension("txt");
        assert_file_ops_denied(&fs, &denied).await;
        assert_file_ops_allowed(&fs, &allowed).await;

        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.allow_filename("file3.txt");
        assert_file_ops_denied(&fs, &denied).await;
        assert_file_ops_allowed(&fs, &allowed).await;
    }

    #[tokio::test]
    async fn test_denied_write_creates_nothing() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let mut fs = PortableFs::with_cache(root.root.path().to_path_buf());
        fs.deny_path("private");

        let path = Path::try_from(["private", "sub", "new.txt"].as_slice()).unwrap();
        let stats = FileStat {
            size: 4,
            mtime: format_system_time(SystemTime::now()),
            is_directory: false,
            sha256: None,
        };
        assert!(fs.write(&path, b"data", false, &stats).await.is_err());
        assert!(!root.root.path().join("private").exists());
    }

    fn check_len(cache: &dyn Cache, expected_len: u64) {
        let len = cache.len();
        if len != expected_len {
            cache.dump_keys();
        }
        assert_eq!(len, expected_len);
    }

    #[tokio::test]
    async fn test_cache() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        let mut cstats = CacheStats::default();
        check_len(fs.get_cache().await.as_ref(), 0);
        check_len(fs.get_cache().await.as_ref(), 0);
        assert_eq!(fs.get_cache().await.stats(), &cstats);

        let fpath: &[&str] = &["test_file.txt"];
        let portable_path = Path::try_from(fpath).unwrap();
        let data: &[u8] = b"Hello, world!";
        let stats = write_file(&fs, &portable_path, data).await;
        assert_eq!(fs.get_cache().await.stats(), &cstats);

        assert_eq!(fs.get_cache().await.get(&portable_path).unwrap(), &stats);
        check_len(fs.get_cache().await.as_ref(), 1);
        cstats.hits += 1;
        assert_eq!(fs.get_cache().await.stats(), &cstats);

        fs.delete_file(&portable_path).await.unwrap();
        check_len(fs.get_cache().await.as_ref(), 0);
        assert_eq!(fs.get_cache().await.stats(), &cstats);
        assert_eq!(fs.get_cache().await.get(&portable_path), None);
        cstats.misses += 1;
        assert_eq!(fs.get_cache().await.stats(), &cstats);

        let _ = fs
            .read_dir(&Path::try_from(&PathBuf::from("")).unwrap(), true)
            .await;
        check_len(fs.get_cache().await.as_ref(), 4);
        cstats.misses += 4;
        assert_eq!(fs.get_cache().await.stats(), &cstats);

        let old_len = fs.get_cache().await.len();
        let _ = fs
            .read_dir_recurse(&Path::try_from(&PathBuf::from("")).unwrap(), true)
            .await
            .unwrap();
        check_len(fs.get_cache().await.as_ref(), root.files.len() as u64);
        cstats.hits += old_len;
        cstats.misses += root.files.len() as u64 - old_len;
        assert_eq!(fs.get_cache().await.stats(), &cstats);
    }

    #[tokio::test]
    async fn test_filtering() {
        let mut pfs = PortableFs::without_cache("./".into());
        pfs.allow_extension("toml");
        let dir = pfs.read_dir(&Path::empty(), true).await.unwrap();
        let toml_files = ["Cargo.toml", "rustfmt.toml"];
        for entry in &dir.items {
            assert!(toml_files.contains(&entry.name.as_str()));
        }
        assert_eq!(dir.items.len(), toml_files.len());
    }

    #[tokio::test]
    async fn test_read_dir_without_sha_skips_digest() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        let dir = fs.read_dir(&Path::empty(), false).await.unwrap();

        assert!(!dir.items.is_empty());
        for entry in &dir.items {
            assert_eq!(entry.stats.sha256, None, "for {}", entry.name);
        }
    }

    #[tokio::test]
    async fn test_read_dir_recurse_without_sha_skips_digest() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        let items = fs.read_dir_recurse(&Path::empty(), false).await.unwrap();

        assert!(!items.is_empty());
        for item in &items {
            assert_eq!(item.stats.sha256, None, "for {}", item.path);
        }
    }

    #[tokio::test]
    async fn test_read_dir_recurse_with_sha_updates_cached_entry() {
        let root = TestRoot::new(std::thread::current().name()).await.unwrap();
        let fs = PortableFs::with_cache(root.root.path().to_path_buf());

        // First pass without sha: cache entries are populated, but files
        // have no digest.
        let without_sha = fs.read_dir_recurse(&Path::empty(), false).await.unwrap();
        let cached_len = fs.get_cache().await.len();
        assert_eq!(cached_len, without_sha.len() as u64);
        for item in &without_sha {
            if !item.stats.is_directory {
                assert_eq!(
                    fs.get_cache().await.get(&item.path).unwrap().sha256,
                    None,
                    "for {}",
                    item.path
                );
            }
        }

        // Second pass with sha: existing cache entries are updated in
        // place, not duplicated, and now carry the correct digest.
        let with_sha = fs.read_dir_recurse(&Path::empty(), true).await.unwrap();
        assert_eq!(fs.get_cache().await.len(), cached_len);
        assert_eq!(with_sha.len(), without_sha.len());

        for item in &with_sha {
            let full_path = fs.as_abs_path(&item.path);
            if item.stats.is_directory {
                assert_eq!(item.stats.sha256, None, "for {}", item.path);
                continue;
            }
            let expected = full_path
                .as_path()
                .sha256_build()
                .await
                .unwrap()
                .sha256_string()
                .await
                .unwrap();
            assert_eq!(item.stats.sha256.as_deref(), Some(expected.as_str()));
            assert_eq!(
                fs.get_cache().await.get(&item.path).unwrap().sha256,
                item.stats.sha256,
                "for {}",
                item.path
            );
        }
    }
}
