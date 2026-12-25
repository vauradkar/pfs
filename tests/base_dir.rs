//! Changing the working directory affects the whole process, so this lives in
//! its own test binary, with a single test.
#![cfg(not(target_arch = "wasm32"))]

use std::path::Path as StdPath;

use pfs::Path;
use pfs::PortableFs;

#[tokio::test]
async fn relative_base_dir_survives_working_directory_change() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    for (dir, contents) in [(&first, "first"), (&second, "second")] {
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file.txt"), contents).unwrap();
        std::fs::write(dir.join("sub/file.txt"), contents).unwrap();
    }
    let original = std::env::current_dir().unwrap();
    let file = Path::try_from(["file.txt"].as_slice()).unwrap();

    std::env::set_current_dir(&first).unwrap();
    let filesystems: Vec<PortableFs> = ["", ".", "./", "sub"]
        .iter()
        .flat_map(|dir| {
            [
                PortableFs::with_cache(dir.into()),
                PortableFs::without_cache(dir.into()),
            ]
        })
        .collect();

    std::env::set_current_dir(&second).unwrap();
    for fs in &filesystems {
        let path = fs.as_abs_path(&file);
        assert!(path.is_absolute(), "{}", path.display());
        assert_eq!(fs.read_file(&file).await.unwrap(), b"first");
        assert!(
            !fs.read_dir(&Path::empty(), false)
                .await
                .unwrap()
                .items
                .is_empty()
        );
    }

    // An absolute base directory is used as given.
    let fs = PortableFs::without_cache(second.clone());
    assert_eq!(fs.as_abs_path(&Path::empty()), StdPath::new(&second));

    // Leave the temporary directory so that it can be removed on Windows.
    std::env::set_current_dir(original).unwrap();
}
