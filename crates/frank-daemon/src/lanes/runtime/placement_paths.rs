use std::path::{Path, PathBuf};

/// Whether `a` and `b` name one file. A pair with no `..` in either path is first compared by its lexically
/// normalised absolute forms, with no filesystem call: a lane's transcript before its first persist has no
/// canonical path, and its directory may not exist yet either. A `..` is folded by the filesystem, not by text
/// (after a symlinked directory it names another file), so such a pair is judged by the canonical paths only.
/// A symlink or another spelling of an existing file still matches; a file that does not exist has its
/// directory canonicalized and its name joined to it.
pub(super) fn same_file(a: &Path, b: &Path) -> bool {
    if !has_parent_dir(a)
        && !has_parent_dir(b)
        && let (Some(a_key), Some(b_key)) = (lexical_key(a), lexical_key(b))
        && a_key == b_key
    {
        return true;
    }
    fn canonical(path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok().or_else(|| {
            let name = path.file_name()?;
            let dir = path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Some(std::fs::canonicalize(dir).ok()?.join(name))
        })
    }
    matches!((canonical(a), canonical(b)), (Some(a), Some(b)) if a == b)
}

/// `path` made absolute against the current dir, with `.` and `..` folded by frank-fs. Reads no file.
fn lexical_key(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    Some(frank_fs::path_utils::lexical_normalize(&absolute))
}

/// Whether `path` has a `..` component.
fn has_parent_dir(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
}
