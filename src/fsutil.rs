// 文件写入工具：flock 串行化 + 原子替换，尽量保留权限与 symlink 目标。
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 与目标文件同目录的锁文件路径：`foo.json` → `foo.json.lock`。
pub fn lock_path_for(path: &Path) -> PathBuf {
    match path.file_name() {
        Some(name) => path.with_file_name(format!("{}.lock", name.to_string_lossy())),
        None => path.with_extension("lock"),
    }
}

/// 解析 symlink：写入应落到真实目标，而不是把软链替换成普通文件。
/// 目标不存在（悬空链接）时也按 read_link 解析，保证链接本身不被覆盖。
pub fn resolve_target(path: &Path) -> PathBuf {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return path.to_path_buf();
    };
    if !meta.file_type().is_symlink() {
        return path.to_path_buf();
    }
    if let Ok(target) = fs::canonicalize(path) {
        return target;
    }
    // Dangling symlink (or loop): resolve link text relative to its directory.
    let mut target = path.to_path_buf();
    for _ in 0..40 {
        let Ok(meta) = fs::symlink_metadata(&target) else {
            break;
        };
        if !meta.file_type().is_symlink() {
            break;
        }
        let Ok(link) = fs::read_link(&target) else {
            break;
        };
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        target = if link.is_absolute() {
            link
        } else {
            parent.join(link)
        };
    }
    target
}

/// 目标所在目录（目标没有父目录时退回 `.`）；尚不存在时才创建。
/// 每次落盘都会走到这里：目录早已存在时只花一次 stat，不去发注定 EEXIST 的 mkdir。
fn ensure_parent(target: &Path) -> io::Result<PathBuf> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if !fs::metadata(&parent).is_ok_and(|m| m.is_dir()) {
        fs::create_dir_all(&parent)?;
    }
    Ok(parent)
}

/// 获取目标文件（解析 symlink 后）的排他 flock；锁随返回的 File 关闭释放。
pub fn lock_exclusive(path: &Path) -> io::Result<File> {
    let target = resolve_target(path);
    ensure_parent(&target)?;
    let lock_path = lock_path_for(&target);
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: fd 有效；flock 阻塞直到拿到排他锁。
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(f)
}

/// 原子写入：同目录临时文件 → 保留既有权限（新文件 0600）→ rename。
/// 若目标是 symlink，则实际写入其解析后的目标文件。
pub fn write_atomic(path: &Path, data: &[u8], sync: bool) -> io::Result<()> {
    let target = resolve_target(path);
    let parent = ensure_parent(&target)?;
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());

    let write = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        if let Some(perms) = existing_perms {
            f.set_permissions(perms)?;
        }
        f.write_all(data)?;
        if sync {
            f.sync_all().ok();
        }
        Ok(())
    })()
    .and_then(|_| fs::rename(&tmp, &target));
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cnav-fsutil-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_creates_and_overwrites() {
        let dir = unique_dir("write");
        let path = dir.join("data.json");
        write_atomic(&path, b"v1", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"v1");
        let _lock = lock_exclusive(&path).unwrap();
        write_atomic(&path, b"v2", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"v2");
        drop(_lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_permissions_and_symlink_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = unique_dir("symlink");
        let real = dir.join("real.yaml");
        let link = dir.join("link.yaml");
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real, &link).unwrap();

        let _lock = lock_exclusive(&link).unwrap();
        write_atomic(&link, b"new", true).unwrap();
        drop(_lock);

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_keeps_link_and_creates_target() {
        use std::os::unix::fs::symlink;
        let dir = unique_dir("dangling");
        let real = dir.join("target.json");
        let link = dir.join("link.json");
        symlink(&real, &link).unwrap();
        let _lock = lock_exclusive(&link).unwrap();
        write_atomic(&link, b"new", true).unwrap();
        drop(_lock);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        let _ = fs::remove_dir_all(&dir);
    }
}
