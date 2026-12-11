use rayon::prelude::*;
use serde::Serialize;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Arc;

mod ffi;
pub mod projects;
pub mod tui;

pub use projects::{
    analyze, clean, dir_size, scan, Project, ProjectAnalysis, ProjectType, ScanError, ScanOptions,
};

#[derive(Serialize, Clone)]
pub struct DiskItem {
    pub name: String,
    pub disk_size: u64,
    pub children: Option<Vec<DiskItem>>,
}

impl DiskItem {
    pub fn from_analyze(
        path: &Path,
        apparent: bool,
        root_dev: u64,
    ) -> Result<Self, Box<dyn Error>> {
        // One shared hardlink-dedup set spans the whole tree, so a file linked
        // under multiple paths (Cargo's target/ does this for every build
        // script and binary) is counted once — matching `du`/`df`, not once per
        // link. Without this the tree's per-directory and total sizes overshoot
        // what is actually on disk.
        let counter = Arc::new(projects::FileSizeCounter::new(apparent));
        Self::from_analyze_inner(path, root_dev, &counter)
    }

    fn from_analyze_inner(
        path: &Path,
        root_dev: u64,
        counter: &Arc<projects::FileSizeCounter>,
    ) -> Result<Self, Box<dyn Error>> {
        let name = path
            .file_name()
            .unwrap_or(OsStr::new("."))
            .to_string_lossy()
            .to_string();

        let md = path.symlink_metadata()?;
        if md.is_dir() {
            let volume_id = volume_id_of(&md, path)?;
            if volume_id != root_dev {
                return Err("Filesystem boundary crossed".into());
            }

            let sub_entries = fs::read_dir(path)?
                .filter_map(Result::ok)
                .collect::<Vec<_>>();

            let mut sub_items = sub_entries
                .par_iter()
                .filter_map(|entry| {
                    DiskItem::from_analyze_inner(&entry.path(), root_dev, counter).ok()
                })
                .collect::<Vec<_>>();

            sub_items.sort_unstable_by(|a, b| a.disk_size.cmp(&b.disk_size).reverse());

            Ok(DiskItem {
                name,
                disk_size: sub_items.iter().map(|di| di.disk_size).sum(),
                children: Some(sub_items),
            })
        } else {
            // Files: count through the shared counter so hardlinks are deduped.
            let size = counter.add(&md, path);
            Ok(DiskItem {
                name,
                disk_size: size,
                children: None,
            })
        }
    }

    /// Build a fully-recursive `DiskItem` tree for `path`.
    ///
    /// Despite the historical name, this is *not* a shallow scan: it performs a
    /// complete recursive analysis of the entire subtree, identical to
    /// [`DiskItem::from_analyze`]. The separate entry point is kept only so the
    /// TUI's `do_shallow_scan` call site reads naturally. New code should call
    /// [`DiskItem::from_analyze`] directly.
    pub fn from_shallow_scan(
        path: &Path,
        apparent: bool,
        root_dev: u64,
    ) -> Result<Self, Box<dyn Error>> {
        Self::from_analyze(path, apparent, root_dev)
    }
}

/// The device/volume id of `md`'s filesystem, used to detect filesystem
/// boundaries during a recursive walk. On Unix this is `st_dev` from the same
/// `symlink_metadata` call [`DiskItem::from_analyze`] already made; on Windows
/// the volume serial number requires reopening the path, so it is fetched only
/// for directories (files don't need a boundary check).
fn volume_id_of(md: &fs::Metadata, path: &Path) -> Result<u64, Box<dyn Error>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Ok(md.dev())
    }
    #[cfg(windows)]
    {
        use winapi_util::{file, Handle};
        let _ = md;
        let info = file::information(Handle::from_path_any(path)?)?;
        Ok(info.volume_serial_number())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (md, path);
        Ok(0)
    }
}

pub enum FileInfo {
    File { size: u64, volume_id: u64 },
    Directory { volume_id: u64 },
}

impl FileInfo {
    #[cfg(unix)]
    pub fn from_path(path: &Path, apparent: bool) -> Result<Self, Box<dyn Error>> {
        use std::os::unix::fs::MetadataExt;

        let md = path.symlink_metadata()?;
        if md.is_dir() {
            Ok(FileInfo::Directory {
                volume_id: md.dev(),
            })
        } else {
            let size = if apparent {
                md.len()
            } else {
                md.blocks() * 512
            };
            Ok(FileInfo::File {
                size,
                volume_id: md.dev(),
            })
        }
    }

    #[cfg(windows)]
    pub fn from_path(path: &Path, apparent: bool) -> Result<Self, Box<dyn Error>> {
        use winapi_util::{file, Handle};
        const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x10;

        let h = Handle::from_path_any(path)?;
        let md = file::information(h)?;

        if md.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            Ok(FileInfo::Directory {
                volume_id: md.volume_serial_number(),
            })
        } else {
            let size = if apparent {
                md.file_size()
            } else {
                ffi::compressed_size(path)?
            };
            Ok(FileInfo::File {
                size,
                volume_id: md.volume_serial_number(),
            })
        }
    }
}

/// df-style snapshot of the filesystem (volume) containing a path.
///
/// Filled in before the directory scan starts so the CLI can show how full
/// the disk is while the (potentially slow) walk is running.
#[derive(Debug, Clone)]
pub struct FsUsage {
    /// Total capacity of the filesystem in bytes.
    pub total: u64,
    /// Used bytes (total minus free), including any pool reserved for root.
    pub used: u64,
    /// Bytes actually usable by the current user — `statvfs`'s `f_bavail` on
    /// Unix (excludes the root reserve), `GetDiskFreeSpaceExW`'s
    /// free-bytes-available-to-caller on Windows.
    pub free: u64,
    /// Mount point of the filesystem containing the target path. Best-effort:
    /// `None` when the platform can't provide it or a parent is unreadable.
    pub mount_point: Option<String>,
}

impl FsUsage {
    /// Fraction of the filesystem in use, in `0.0..=1.0`, using df semantics:
    /// `used / (used + free)`. Free here is what's actually available, so the
    /// root-only reserve on Unix doesn't inflate the percentage.
    pub fn used_fraction(&self) -> f64 {
        // Sum in f64: two u64s can overflow u64 arithmetic, but their sum is
        // far below f64::MAX, so the ratio stays mathematically correct even
        // for absurd inputs.
        let used = self.used as f64;
        let denom = used + self.free as f64;
        if denom <= 0.0 {
            return 0.0;
        }
        (used / denom).clamp(0.0, 1.0)
    }

    /// Snapshot usage of the volume containing `path`. The path may be a file
    /// or a directory; both report the volume they live on.
    #[cfg(unix)]
    pub fn from_path(path: &Path) -> Result<Self, Box<dyn Error>> {
        use std::os::unix::ffi::OsStrExt;

        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // All-zero is a valid initial state for statvfs (plain integer
        // fields), and avoids naming platform-specific spare fields.
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` outlives the call and `vfs` is a valid local buffer.
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut vfs) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }

        // f_frsize is the fundamental block size (POSIX); fall back to
        // f_bsize where a filesystem reports it as 0.
        let block = if vfs.f_frsize > 0 {
            vfs.f_frsize
        } else {
            vfs.f_bsize
        } as u64;

        let total = vfs.f_blocks as u64 * block;
        let free_total = vfs.f_bfree as u64 * block;
        let free = vfs.f_bavail as u64 * block;
        Ok(FsUsage {
            total,
            used: total.saturating_sub(free_total),
            free,
            mount_point: mount_point_unix(path),
        })
    }

    /// Snapshot usage of the volume containing `path`. The path may be a file
    /// or a directory; both report the volume they live on.
    #[cfg(windows)]
    pub fn from_path(path: &Path) -> Result<Self, Box<dyn Error>> {
        use std::os::windows::ffi::OsStrExt;
        use winapi::um::fileapi::GetDiskFreeSpaceExW;
        use winapi::um::winnt::ULARGE_INTEGER;

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_to_caller = ULARGE_INTEGER::default();
        let mut total = ULARGE_INTEGER::default();
        let mut total_free = ULARGE_INTEGER::default();
        // SAFETY: `wide` is a NUL-terminated buffer that outlives the call and
        // the three integers are valid locals.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_to_caller,
                &mut total,
                &mut total_free,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let read =
            |u: &ULARGE_INTEGER| -> u64 { ((u.HighPart as i64) as u64) << 32 | u.LowPart as u64 };

        Ok(FsUsage {
            total: read(&total),
            used: read(&total).saturating_sub(read(&total_free)),
            free: read(&free_to_caller),
            mount_point: mount_point_windows(path),
        })
    }
}

/// Best-effort mount point of `path` on Unix: walk up the ancestor chain
/// until the containing device changes — the last same-device directory is
/// the mount point. `None` when a parent can't be stat'ed (restricted path)
/// or the path is relative with no absolute ancestors.
#[cfg(unix)]
fn mount_point_unix(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    let mut dev = fs::metadata(path).ok()?.dev();
    let mut mount = path.to_path_buf();
    while let Some(parent) = mount.parent() {
        let parent_dev = fs::metadata(parent).ok()?.dev();
        if parent_dev != dev {
            break;
        }
        dev = parent_dev;
        mount = parent.to_path_buf();
    }
    Some(mount.to_string_lossy().into_owned())
}

/// Best-effort mount point of `path` on Windows: the path's root ancestor
/// (`C:\`, `\\server\share\`). `None` for relative paths.
#[cfg(windows)]
fn mount_point_windows(path: &Path) -> Option<String> {
    path.ancestors()
        .last()
        .filter(|root| !root.as_os_str().is_empty())
        .map(|root| root.to_string_lossy().into_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::{DiskItem, FileInfo, FsUsage};
    use std::error::Error;
    use std::fs::{self, File};
    use std::os::unix::fs::MetadataExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn apparent_size_uses_logical_file_length() -> Result<(), Box<dyn Error>> {
        let dir = std::env::temp_dir().join(format!(
            "disk-cleaner-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("sparse.bin");
        let file = File::create(&path)?;
        let sparse_len = 1024 * 1024;
        file.set_len(sparse_len)?;
        drop(file);

        let apparent_size = match FileInfo::from_path(&path, true)? {
            FileInfo::File { size, .. } => size,
            FileInfo::Directory { .. } => panic!("test path should be a file"),
        };
        let disk_size = match FileInfo::from_path(&path, false)? {
            FileInfo::File { size, .. } => size,
            FileInfo::Directory { .. } => panic!("test path should be a file"),
        };

        fs::remove_file(&path)?;
        fs::remove_dir(&dir)?;

        assert_eq!(apparent_size, sparse_len);
        assert!(disk_size <= apparent_size);
        Ok(())
    }

    /// The `du`-style tree must count a hardlinked file once per inode, not once
    /// per directory entry. Without this the tree (and the TUI disk view built
    /// from it) reports inflated sizes for Cargo `target/` directories, where
    /// every build script and binary is hardlinked under two paths.
    #[test]
    fn disk_item_dedups_hardlinked_files() -> Result<(), Box<dyn Error>> {
        let dir = std::env::temp_dir().join(format!(
            "disk-cleaner-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&dir)?;

        // A 1 MiB file, then a second name (hardlink) pointing at the same inode.
        let primary = dir.join("a.bin");
        let linked = dir.join("b.bin");
        let f = File::create(&primary)?;
        f.set_len(1024 * 1024)?;
        drop(f);
        fs::hard_link(&primary, &linked)?;

        // Sanity: one inode, two links.
        assert_eq!(fs::metadata(&primary)?.nlink(), 2);

        let dev = fs::metadata(&dir)?.dev();
        let item = DiskItem::from_analyze(&dir, true, dev)?;

        // Counted once: 1 MiB apparent, not 2 MiB.
        assert_eq!(item.disk_size, 1024 * 1024);

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // FsUsage
    // ------------------------------------------------------------------

    /// `used_fraction` follows df semantics: `used / (used + free)`, clamped
    /// to `0.0..=1.0`, with a zero denominator (empty filesystem) → 0.
    #[test]
    fn used_fraction_df_semantics() {
        let usage = |used: u64, free: u64| FsUsage {
            total: used.saturating_add(free),
            used,
            free,
            mount_point: None,
        };

        // 70 used, 25 available (5 root-reserved): df ignores the reserve.
        assert!((usage(70, 25).used_fraction() - 70.0 / 95.0).abs() < 1e-12);
        // Full disk.
        assert_eq!(usage(100, 0).used_fraction(), 1.0);
        // Empty disk.
        assert_eq!(usage(0, 100).used_fraction(), 0.0);
        // Degenerate zero-total filesystem must not divide by zero.
        assert_eq!(usage(0, 0).used_fraction(), 0.0);
        // Saturating denominator: u64::MAX used + u64::MAX free must not panic.
        assert_eq!(usage(u64::MAX, u64::MAX).used_fraction(), 0.5);
    }

    /// A real `statvfs` call on a temp dir yields a coherent snapshot, and the
    /// mount point (best-effort) is an absolute prefix of the target path.
    #[test]
    fn fs_usage_from_path_reports_sane_values() -> Result<(), Box<dyn Error>> {
        let dir = std::env::temp_dir().join(format!(
            "disk-cleaner-fsusage-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&dir)?;

        let usage = FsUsage::from_path(&dir)?;
        assert!(usage.total > 0, "total must be positive");
        assert!(usage.used <= usage.total, "used must not exceed total");
        assert!(usage.free <= usage.total, "free must not exceed total");

        let mount = usage
            .mount_point
            .as_deref()
            .expect("mount point should be detectable for a temp path");
        assert!(
            dir.starts_with(mount),
            "mount point {mount:?} must be a prefix of {dir:?}"
        );
        // Walking up must land on an absolute directory.
        assert!(
            std::path::Path::new(mount).is_absolute(),
            "mount point must be absolute, got {mount:?}"
        );

        fs::remove_dir(&dir)?;
        Ok(())
    }
}
