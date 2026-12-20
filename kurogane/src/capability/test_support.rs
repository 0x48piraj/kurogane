//! Fixtures shared by the capability test suites.

use std::path::Path;

/// Creates a temporary directory whose path may be used in a request. Windows
/// runners expose `TEMP` through an 8.3 alias (`C:\Users\RUNNER~1\..`) and
/// requests reject 8.3-shaped path components. The directory takes the
/// canonical long-name spelling.
pub(crate) fn tempdir() -> tempfile::TempDir {
    #[cfg(unix)]
    return tempfile::tempdir().unwrap();
    #[cfg(windows)]
    {
        let canonical = std::env::temp_dir()
            .canonicalize()
            .expect("canonicalize the temp directory");
        // Requests also refuse the verbatim path canonicalize returns
        let text = canonical.to_str().expect("the temp directory is Unicode");
        let long = text
            .strip_prefix(r"\\?\")
            .expect("a canonical path is verbatim");
        tempfile::tempdir_in(long).unwrap()
    }
}

/// Creates a directory link at `link` pointing to `target`. The link is a
/// Unix symlink or a Windows junction (junctions need no privilege).
pub(crate) fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("create a directory symlink");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "mklink /J failed for {}", link.display());
    }
}

/// Creates a file symlink when this process may and returns whether it did.
/// Windows requires Developer Mode or elevation.
pub(crate) fn link_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, link).is_ok();
}
