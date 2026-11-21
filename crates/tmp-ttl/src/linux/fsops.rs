use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{CString, OsStr},
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};

pub const MARKER: &str = ".tmp-ttl-lease";
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}
fn cstr(s: &OsStr) -> Result<CString> {
    Ok(CString::new(s.as_bytes())?)
}
pub fn open_at(parent: i32, path: &Path, flags: i32, mode: u32, confined: bool) -> Result<File> {
    let name = cstr(path.as_os_str())?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
        mode: mode as u64,
        resolve: 0x04 | if confined { 0x01 | 0x08 } else { 0 },
    };
    // Linux openat2 makes symlink and mount traversal restrictions part of resolution.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent,
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("open {}", path.display()));
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}
pub fn absolute(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "path must be absolute");
    ensure!(
        !path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir)),
        "path must not contain . or .."
    );
    Ok(())
}
pub fn dir(path: &Path) -> Result<File> {
    absolute(path)?;
    open_at(
        libc::AT_FDCWD,
        path,
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
        false,
    )
}
pub fn child_dir(parent: &File, name: &Path) -> Result<File> {
    open_at(
        parent.as_raw_fd(),
        if name.as_os_str().is_empty() {
            Path::new(".")
        } else {
            name
        },
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
        true,
    )
}
pub fn owned(file: &File) -> Result<()> {
    ensure!(
        file.metadata()?.uid() == unsafe { libc::geteuid() },
        "directory must be owned by current user"
    );
    Ok(())
}
pub fn marker(dir: &File) -> Result<String> {
    let mut s = String::new();
    open_at(
        dir.as_raw_fd(),
        Path::new(MARKER),
        libc::O_RDONLY | libc::O_NONBLOCK,
        0,
        true,
    )?
    .take(129)
    .read_to_string(&mut s)?;
    Ok(s)
}
pub fn put_marker(dir: &File, token: &str) -> Result<()> {
    let mut f = open_at(
        dir.as_raw_fd(),
        Path::new(MARKER),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
        true,
    )?;
    f.write_all(token.as_bytes())?;
    f.sync_all()?;
    dir.sync_all()?;
    Ok(())
}
pub fn unlink(parent: &File, name: &OsStr, directory: bool) -> Result<()> {
    let name = cstr(name)?;
    let rc = unsafe {
        libc::unlinkat(
            parent.as_raw_fd(),
            name.as_ptr(),
            if directory { libc::AT_REMOVEDIR } else { 0 },
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("unlink entry");
    }
    Ok(())
}
pub fn rename(parent: &File, from: &OsStr, to: &OsStr) -> Result<()> {
    let from = cstr(from)?;
    let to = cstr(to)?;
    let rc = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("quarantine rename");
    }
    parent.sync_all()?;
    Ok(())
}
pub fn clear(dir: &File, keep_marker: bool, depth: usize) -> Result<()> {
    ensure!(depth < 256, "directory nesting exceeds safe limit");
    // /proc supplies enumeration only; every mutation is relative to a pinned descriptor.
    for item in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        let item = item?;
        let name = item.file_name();
        if keep_marker && name == MARKER {
            continue;
        }
        match child_dir(dir, Path::new(&name)) {
            Ok(child) => {
                clear(&child, false, depth + 1)?;
                unlink(dir, &name, true)?;
            }
            Err(e) => {
                let errno = e
                    .downcast_ref::<std::io::Error>()
                    .and_then(|e| e.raw_os_error());
                match errno {
                    Some(libc::ENOENT) => continue,
                    Some(libc::ENOTDIR) | Some(libc::ELOOP) => unlink(dir, &name, false)?,
                    _ => bail!(
                        "refusing inaccessible directory or mount {}: {e:#}",
                        name.to_string_lossy()
                    ),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mount_boundaries_are_refused() {
        let root = dir(Path::new("/")).unwrap();
        let error = child_dir(&root, Path::new("proc")).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::EXDEV)
        );
    }
}
