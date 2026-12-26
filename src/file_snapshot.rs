//! writer と install 復元で共有する、ファイルの識別情報と検証付きアトミック書き込み。
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub(crate) struct FileGuard {
    pub alias: PathBuf,
    pub target: PathBuf,
    links: Vec<(PathBuf, Option<PathBuf>)>,
}

#[derive(Debug, Clone)]
pub(crate) struct FileState {
    pub bytes: Option<Vec<u8>>,
    pub permissions: Option<Permissions>,
}

impl FileState {
    pub fn read(path: &Path) -> io::Result<Self> {
        match fs::read(path) {
            Ok(bytes) => Ok(Self {
                bytes: Some(bytes),
                permissions: Some(fs::metadata(path)?.permissions()),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // 切れた symlink は、不在のファイルとは異なる。
                match fs::symlink_metadata(path) {
                    Ok(_) => return Err(error),
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
                    Err(other) => return Err(other),
                }
                Ok(Self {
                    bytes: None,
                    permissions: None,
                })
            }
            Err(error) => Err(error),
        }
    }
    pub fn matches(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && permissions_equal(self.permissions.as_ref(), other.permissions.as_ref())
    }
}

fn permissions_equal(a: Option<&Permissions>, b: Option<&Permissions>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                a.mode() == b.mode()
            }
            #[cfg(not(unix))]
            {
                a.readonly() == b.readonly()
            }
        }
        _ => false,
    }
}

fn link_at(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => fs::read_link(path).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn link_paths(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let mut prefix = PathBuf::new();
    path.components().filter_map(move |part| {
        prefix.push(part);
        // Windows の Prefix は、ルート区切りを加えるまで完全なパスにならない。
        (!matches!(part, Component::Prefix(_))).then(|| prefix.clone())
    })
}

pub(crate) fn resolved_path(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Ok(_) => return Err(error),
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
                Err(other) => return Err(other),
            }
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("File has no parent"))?;
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::other("File has no name"))?;
            Ok(resolved_path(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

impl FileGuard {
    pub fn capture(path: &Path) -> io::Result<Self> {
        let alias = std::path::absolute(path)?;
        let target = resolved_path(&alias)?;
        let mut links = Vec::new();
        for prefix in link_paths(&alias) {
            links.push((prefix.clone(), link_at(&prefix)?));
        }
        Ok(Self {
            alias,
            target,
            links,
        })
    }
    pub fn check(&self) -> io::Result<()> {
        for (path, expected) in &self.links {
            if &link_at(path)? != expected {
                return Err(io::Error::other("File or parent symlink changed"));
            }
        }
        if resolved_path(&self.alias)? != self.target {
            return Err(io::Error::other("File target changed"));
        }
        Ok(())
    }
    pub fn read(&self) -> io::Result<FileState> {
        self.check()?;
        FileState::read(&self.target)
    }
}

/// rename の直前に、guard と期待する状態を再確認する。
pub(crate) fn write_checked(
    guard: &FileGuard,
    expected: &FileState,
    bytes: &[u8],
    permissions: Option<&Permissions>,
) -> io::Result<()> {
    let parent = guard
        .target
        .parent()
        .ok_or_else(|| io::Error::other("File has no parent"))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = temporary_path(parent, nonce);
    replace_checked(guard, expected, bytes, permissions, &tmp)
}

fn temporary_path(parent: &Path, nonce: u128) -> PathBuf {
    // Windows では、同時に書き込む処理が時計から同じ値を得ることがある。
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".depup-tmp-{}-{nonce}-{sequence}",
        std::process::id()
    ))
}

fn replace_checked(
    guard: &FileGuard,
    expected: &FileState,
    bytes: &[u8],
    permissions: Option<&Permissions>,
    tmp: &Path,
) -> io::Result<()> {
    guard.check()?;
    if !expected.matches(&FileState::read(&guard.target)?) {
        return Err(io::Error::other("File changed before writing"));
    }
    if expected.bytes.is_some() {
        fs::OpenOptions::new().write(true).open(&guard.target)?;
    }
    // create_new に失敗した場合は、ほかの書き込み処理が作ったファイルを削除しない。
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)?;
    let result = (|| {
        let mut file = file;
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions.clone())?;
        }
        file.sync_all()?;
        guard.check()?;
        if !expected.matches(&FileState::read(&guard.target)?) {
            return Err(io::Error::other("File changed before replacement"));
        }
        fs::rename(tmp, &guard.target)?;
        if let Some(parent) = guard.target.parent()
            && let Ok(directory) = fs::File::open(parent)
        {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// 既存のファイルを置き換えず、元のバイト列と権限を保存する。
pub(crate) fn save_recovery_copy(state: &FileState) -> Result<PathBuf, String> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("depup-recovery-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(test))]
    let directory = builder.tempdir();
    #[cfg(test)]
    let directory = {
        // テスト中は報告したパスから復旧を確認できるようにし、スレッド終了時にまとめて片付ける。
        thread_local! {
            static ROOT: tempfile::TempDir = tempfile::tempdir().unwrap();
        }
        ROOT.with(|root| builder.tempdir_in(root.path()))
    };
    let directory =
        directory.map_err(|error| format!("Cannot create recovery directory: {error}"))?;
    let path = directory.path().join(if state.bytes.is_some() {
        "before"
    } else {
        "originally-absent"
    });
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        if let Some(bytes) = &state.bytes {
            file.write_all(bytes)?;
        }
        if let Some(permissions) = &state.permissions {
            file.set_permissions(permissions.clone())?;
        }
        file.sync_all()
    })();
    result.map_err(|error| format!("Cannot save recovery copy: {error}"))?;
    // 手動復旧が必要なため、書き込みに成功したコピーだけを終了後も残す。
    let _ = directory.keep();
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_copies_live_only_for_the_test_thread() {
        let directory = std::thread::spawn(|| {
            let state = FileState {
                bytes: None,
                permissions: None,
            };
            let receipt = save_recovery_copy(&state).unwrap();
            assert_eq!(receipt.file_name().unwrap(), "originally-absent");
            assert!(receipt.is_file());
            receipt.parent().unwrap().to_owned()
        })
        .join()
        .unwrap();
        assert!(!directory.exists(), "{}", directory.display());
    }

    #[test]
    fn link_paths_observe_complete_root_and_each_descendant() {
        let alias = std::path::absolute("project/member/Cargo.lock").unwrap();
        let paths: Vec<_> = link_paths(&alias).collect();
        let root = alias.ancestors().last().unwrap();
        assert_eq!(paths.first().unwrap(), root);
        assert_eq!(paths.last().unwrap(), &alias);
        assert!(paths.iter().all(|path| path.is_absolute()));
        assert!(
            paths
                .windows(2)
                .all(|pair| pair[1].parent() == Some(pair[0].as_path()))
        );
    }

    #[test]
    #[cfg(windows)]
    fn windows_link_paths_preserve_drive_verbatim_and_unc_roots() {
        for root in [
            r"C:\",
            r"\\?\C:\",
            r"\\server\share\",
            r"\\?\UNC\server\share\",
        ] {
            let root = Path::new(root);
            let directory = root.join("project");
            let file = directory.join("Cargo.lock");
            assert_eq!(
                link_paths(&file).collect::<Vec<_>>(),
                vec![root.to_path_buf(), directory, file]
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn windows_guard_captures_canonical_existing_and_absent_locks() {
        for exists in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let directory = fs::canonicalize(temp.path()).unwrap();
            assert!(matches!(
                directory.components().next(),
                Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
            ));
            let path = directory.join("Cargo.lock");
            if exists {
                fs::write(&path, "original lock").unwrap();
            }
            let guard = FileGuard::capture(&path).unwrap();
            assert_eq!(guard.alias, path);
            assert_eq!(guard.target, path);
            assert!(guard.links.iter().all(|(path, _)| path.is_absolute()));
            guard.check().unwrap();
            assert_eq!(
                guard.read().unwrap().bytes,
                exists.then(|| b"original lock".to_vec())
            );
            fs::write(&path, "new lock").unwrap();
            guard.check().unwrap();
            assert_eq!(guard.read().unwrap().bytes, Some(b"new lock".to_vec()));
        }
    }

    #[test]
    fn temporary_files_coexist_when_the_clock_does_not_advance() {
        let temp = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..16).map(|_| temporary_path(temp.path(), 42)).collect();
        for (index, path) in paths.iter().enumerate() {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            write!(file, "writer-{index}").unwrap();
        }
        for (index, path) in paths.iter().enumerate() {
            assert_eq!(fs::read_to_string(path).unwrap(), format!("writer-{index}"));
        }
    }

    #[test]
    fn create_failure_preserves_the_other_writers_temporary_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("Cargo.toml");
        fs::write(&path, b"original\n").unwrap();
        let guard = FileGuard::capture(&path).unwrap();
        let before = guard.read().unwrap();
        let tmp = temp.path().join(".depup-tmp-existing");
        fs::write(&tmp, b"another writer owns these bytes\n").unwrap();

        let error = replace_checked(
            &guard,
            &before,
            b"updated\n",
            before.permissions.as_ref(),
            &tmp,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&tmp).unwrap(),
            b"another writer owns these bytes\n"
        );
        assert!(before.matches(&guard.read().unwrap()));
    }

    #[test]
    fn concurrent_replacements_keep_each_files_bytes_with_a_fixed_clock() {
        let temp = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let path = temp.path().join(format!("manifest-{writer}.toml"));
                scope.spawn(move || {
                    fs::write(&path, b"original\n").unwrap();
                    let guard = FileGuard::capture(&path).unwrap();
                    for iteration in 0..16 {
                        let before = guard.read().unwrap();
                        let content = format!("# writer {writer}\nversion = '{iteration}'\n");
                        let tmp = temporary_path(guard.target.parent().unwrap(), 42);
                        replace_checked(
                            &guard,
                            &before,
                            content.as_bytes(),
                            before.permissions.as_ref(),
                            &tmp,
                        )
                        .unwrap();
                        assert_eq!(
                            guard.read().unwrap().bytes.as_deref(),
                            Some(content.as_bytes())
                        );
                        assert!(!tmp.exists());
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 8);
    }
}
