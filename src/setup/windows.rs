//! Windows half of `setup.copy`: same rules as the Unix half (never follow a
//! symlink or junction, never overwrite), using paths instead of directory
//! descriptors.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path};

use crate::config::CopyMode;
use crate::error::{Error, Result};

/// `ERROR_PRIVILEGE_NOT_HELD`: creating symlinks needs Developer Mode or an
/// elevated process.
const PRIVILEGE_NOT_HELD: i32 = 1314;

pub(super) fn materialize_at(
    main_root: &Path,
    worktree: &Path,
    rel: &Path,
    dest: &Path,
    display: &str,
    mode: CopyMode,
) -> Result<bool> {
    let components: Vec<&OsStr> = dest
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            Component::CurDir => None,
            _ => unreachable!("validated relative path"),
        })
        .collect();
    let (name, parents) = components.split_last().expect("validated non-empty path");

    let mut parent = worktree.to_path_buf();
    for component in parents {
        parent.push(component);
        match fs::symlink_metadata(&parent) {
            Ok(meta) if meta.is_dir() && !is_link(&meta) => {}
            Ok(_) => {
                return Err(Error::Setup(format!(
                    "setup.copy path '{display}' escapes the new worktree through a symlink or non-directory parent"
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&parent)?,
            Err(e) => return Err(Error::Io(e)),
        }
    }

    let dest = parent.join(name);
    match fs::symlink_metadata(&dest) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::Io(e)),
    }

    let source = main_root.join(rel);
    match mode {
        CopyMode::Copy => copy_recursive(&source, &dest)?,
        CopyMode::Symlink => {
            let meta = fs::symlink_metadata(&source)?;
            let target = crate::platform::canonicalize(&source)?;
            if meta.file_type().is_symlink() || !meta.is_file() || !target.starts_with(main_root) {
                return Err(Error::Setup(format!(
                    "setup.copy symlink source '{display}' must be a contained regular file"
                )));
            }
            std::os::windows::fs::symlink_file(&target, &dest).map_err(|e| {
                if e.raw_os_error() == Some(PRIVILEGE_NOT_HELD) {
                    Error::Setup(format!(
                        "setup.copy could not create a symlink for '{display}': Windows only allows this with Developer Mode turned on (or as administrator); turn it on, or use mode = \"copy\""
                    ))
                } else {
                    Error::Io(e)
                }
            })?;
        }
    }
    Ok(true)
}

/// A symlink or a junction. Rust reports only symlinks as `is_symlink`, but a
/// junction redirects reads and writes the same way.
fn is_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_type().is_symlink()
        || (meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

fn copy_recursive(source: &Path, dest: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if is_link(&meta) {
        return Err(Error::Setup(format!(
            "setup.copy source '{}' contains a symlink",
            source.display()
        )));
    }
    if meta.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else if meta.is_file() {
        fs::copy(source, dest)?;
    } else {
        return Err(Error::Setup(format!(
            "setup.copy source '{}' is not a regular file or directory",
            source.display()
        )));
    }
    Ok(())
}
