//! Resolves an application's frontend.

use super::Source;

use url::Url;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use crate::acl::Origin;
use crate::error::RuntimeError;
use crate::fs::CanonicalRoot;
use crate::scheme::ResolveError;

/// Result of frontend resolution.
#[derive(Debug)]
pub struct ResolvedFrontend {
    pub asset_root: Option<CanonicalRoot>,
    pub start_url: String,
}

const APP_URL: &str = "app://app/index.html";

/// Resolves a relative asset root against the enclosing application bundle.
///
/// Relative paths use the bundled resource root when the bundle contains them.
fn resolve_asset_root(dir: &Path) -> PathBuf {
    if dir.is_relative()
        && let Ok(Some(root)) = kurogane_layout::bundled_resource_root()
    {
        let bundled = root.join(dir);

        if bundled.is_dir() {
            return bundled;
        }
    }

    dir.to_path_buf()
}

/// Returns the origin of the start page `source` names without touching the
/// filesystem. A directory gives `app://app`; a URL gives its own origin
/// (opaque for a `file:` or hostless URL).
pub(crate) fn app_origin(source: &Source) -> Origin {
    match source {
        Source::Path(_) => Origin::from_url(APP_URL),
        Source::Url(url) => Origin::from_url(url),
    }
}

/// Resolves the frontend for the browser process.
pub(crate) fn resolve_for_process(source: &Source) -> Result<ResolvedFrontend, RuntimeError> {
    if !crate::runtime::is_browser_process() {
        return Ok(ResolvedFrontend {
            asset_root: None,
            start_url: String::new(),
        });
    }

    resolve(source)
}

/// Resolves the frontend entry point `source` names.
///
/// A URL from `App::url` must parse and loads as given. A directory from
/// `App::new` resolves against the application bundle and serves its
/// `index.html` from `app://app`. Fails when no valid frontend is found.
pub(crate) fn resolve(source: &Source) -> Result<ResolvedFrontend, RuntimeError> {
    match source {
        Source::Url(url) => {
            Url::parse(url).map_err(|source| RuntimeError::InvalidFrontendUrl {
                url: url.clone(),
                source: Box::new(source),
            })?;

            Ok(ResolvedFrontend {
                asset_root: None,
                start_url: url.clone(),
            })
        }

        Source::Path(dir) => {
            let dir = &resolve_asset_root(dir);

            let root = match CanonicalRoot::new(dir) {
                Ok(root) => root,

                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(RuntimeError::AssetRootMissing(dir.clone()));
                }

                Err(e) if e.kind() == ErrorKind::NotADirectory => {
                    return Err(RuntimeError::InvalidAssetRoot(dir.clone()));
                }

                Err(e) => {
                    return Err(RuntimeError::AssetRootUnavailable {
                        path: dir.clone(),
                        source: e,
                    });
                }
            };

            match crate::scheme::validate_asset_root(&root) {
                Ok(()) => {}
                Err(ResolveError::Io(source)) => {
                    return Err(RuntimeError::AssetRootUnavailable {
                        path: root.as_path().join("index.html"),
                        source,
                    });
                }
                // The directory is there but its entry point is missing, a
                // directory or a link out of the root
                Err(_) => {
                    return Err(RuntimeError::EntrypointMissing(
                        root.as_path().to_path_buf(),
                    ));
                }
            }

            Ok(ResolvedFrontend {
                asset_root: Some(root),
                start_url: APP_URL.to_string(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn tmp() -> TempDir {
        tempfile::tempdir().expect("failed to create temp dir")
    }

    // URL resolution tests

    #[test]
    fn resolve_url_returns_direct_url() {
        let source = Source::Url("http://localhost:3000".into());

        let result = resolve(&source).unwrap();

        assert_eq!(result.start_url, "http://localhost:3000");
        assert!(result.asset_root.is_none());
    }

    #[test]
    fn resolve_url_preserves_string_exactly() {
        let url = "https://example.com/app?foo=bar#section";
        let source = Source::Url(url.into());

        let result = resolve(&source).unwrap();

        assert_eq!(result.start_url, url);
    }

    #[test]
    fn the_app_origin_is_the_start_page_s() {
        let cases = [
            (Source::Path("./does-not-exist".into()), "app://app"),
            (
                Source::Url("http://localhost:5173/index.html".into()),
                "http://localhost:5173",
            ),
            (
                Source::Url("https://Example.com/app?x#y".into()),
                "https://example.com",
            ),
        ];
        for (source, expected) in cases {
            assert_eq!(app_origin(&source).to_string(), expected);
        }
        for url in ["file:///frontend/index.html", "about:blank", "not a url"] {
            assert!(app_origin(&Source::Url(url.into())).is_opaque(), "{url}");
        }
    }

    // Bundle resolution tests

    #[test]
    fn absolute_asset_roots_are_never_rebased() {
        let dir = tmp();

        assert_eq!(resolve_asset_root(dir.path()), dir.path());
    }

    #[test]
    fn relative_asset_roots_pass_through_outside_a_bundle() {
        assert_eq!(
            resolve_asset_root(Path::new("content")),
            Path::new("content")
        );
    }

    // Path resolution tests

    #[test]
    fn resolve_absolute_path_success() {
        let dir = tmp();
        fs::write(dir.path().join("index.html"), b"<html></html>").unwrap();

        let source = Source::Path(dir.path().to_path_buf());

        let result = resolve(&source).unwrap();

        assert_eq!(result.start_url, APP_URL);

        let expected = dir.path().canonicalize().unwrap();
        let root = result.asset_root.unwrap();
        assert_eq!(root.as_path(), expected.as_path());
    }

    #[test]
    fn resolve_relative_path_success() {
        let dir = tmp();
        fs::write(dir.path().join("index.html"), b"<html></html>").unwrap();

        let cwd = std::env::current_dir().unwrap();
        let relative = dir.path().strip_prefix(&cwd).unwrap_or(dir.path());

        let source = Source::Path(relative.to_path_buf());

        let result = resolve(&source).unwrap();

        assert_eq!(result.start_url, APP_URL);

        let expected = dir.path().canonicalize().unwrap();
        let root = result.asset_root.unwrap();
        assert_eq!(root.as_path(), expected.as_path());
    }

    #[test]
    fn resolve_returns_canonicalized_path() {
        let dir = tmp();
        fs::write(dir.path().join("index.html"), b"ok").unwrap();

        let nested = dir.path().join(".");
        let source = Source::Path(nested);

        let result = resolve(&source).unwrap();

        let expected = dir.path().canonicalize().unwrap();
        let root = result.asset_root.unwrap();
        assert_eq!(root.as_path(), expected.as_path());
    }

    // Validation failure tests

    #[test]
    fn resolve_fails_when_directory_missing() {
        let dir = tmp();
        let missing = dir.path().join("does_not_exist");

        let source = Source::Path(missing.clone());

        let err = resolve(&source).unwrap_err();

        match err {
            RuntimeError::AssetRootMissing(p) => {
                assert!(p.ends_with("does_not_exist"));
            }
            _ => panic!("expected AssetRootMissing"),
        }
    }

    #[test]
    fn resolve_fails_when_path_is_file() {
        let dir = tmp();
        let file = dir.path().join("file.txt");
        fs::write(&file, b"hello").unwrap();

        let source = Source::Path(file);

        let err = resolve(&source).unwrap_err();

        assert!(matches!(err, RuntimeError::InvalidAssetRoot(_)));
    }

    #[test]
    fn resolve_fails_when_index_missing() {
        let dir = tmp();

        let source = Source::Path(dir.path().to_path_buf());

        let err = resolve(&source).unwrap_err();

        // The directory exists; what is missing is its index.html
        match err {
            RuntimeError::EntrypointMissing(p) => {
                assert_eq!(p, dir.path().canonicalize().unwrap());
            }
            other => panic!("expected EntrypointMissing, got {other:?}"),
        }
    }

    // Edge cases

    #[test]
    fn resolve_fails_when_index_is_directory() {
        let dir = tmp();
        fs::create_dir(dir.path().join("index.html")).unwrap();

        let source = Source::Path(dir.path().to_path_buf());

        let err = resolve(&source).unwrap_err();

        match err {
            RuntimeError::EntrypointMissing(_) => {}
            other => panic!("expected EntrypointMissing, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn startup_validation_rejects_index_outside_asset_root() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().unwrap();

        let root = parent.path().join("assets");
        std::fs::create_dir(&root).unwrap();

        let outside = parent.path().join("outside.html");
        std::fs::write(&outside, b"secret").unwrap();

        symlink(&outside, root.join("index.html")).unwrap();

        let source = Source::Path(root);

        assert!(resolve(&source).is_err());
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn prop_valid_dirs_always_resolve(depth in 0usize..5) {
            let dir = tempfile::tempdir().unwrap();
            let mut path = dir.path().to_path_buf();

            // Create nested structure
            for i in 0..depth {
                path = path.join(format!("dir{}", i));
            }

            std::fs::create_dir_all(&path).unwrap();

            // Must contain index.html
            std::fs::write(path.join("index.html"), b"ok").unwrap();

            let source = Source::Path(path.clone());

            let result = resolve(&source).unwrap();

            let expected = path.canonicalize().unwrap();

            let root = result.asset_root.unwrap();
            prop_assert_eq!(root.as_path(), expected.as_path());
            prop_assert_eq!(result.start_url, APP_URL);
        }
    }

    proptest! {
        #[test]
        fn prop_missing_index_always_fails(depth in 0usize..5) {
            let dir = tempfile::tempdir().unwrap();
            let mut path = dir.path().to_path_buf();

            for i in 0..depth {
                path = path.join(format!("dir{}", i));
            }

            std::fs::create_dir_all(&path).unwrap();

            // No index.html

            let source = Source::Path(path);

            let err = resolve(&source).unwrap_err();

            prop_assert!(matches!(err, RuntimeError::EntrypointMissing(_)));
        }
    }

    proptest! {
        #[test]
        fn prop_file_path_is_invalid_root(name in "[a-z]{1,8}") {
            let dir = tempfile::tempdir().unwrap();
            // The prefix keeps the name off Windows' reserved device names (nul,
            // con, aux, prn). Writing to one succeeds without creating a file and
            // resolve reports it missing
            let file = dir.path().join(format!("f{name}"));

            std::fs::write(&file, b"data").unwrap();

            let source = Source::Path(file);

            let err = resolve(&source).unwrap_err();

            prop_assert!(matches!(err, RuntimeError::InvalidAssetRoot(_)));
        }
    }

    proptest! {
        #[test]
        fn prop_paths_are_always_canonicalized(depth in 0usize..5) {
            let dir = tempfile::tempdir().unwrap();
            let mut path = dir.path().to_path_buf();

            for i in 0..depth {
                path = path.join(format!("dir{}", i));
            }

            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("index.html"), b"ok").unwrap();

            // Introduce weird path
            let weird = path.join(".").join("././");

            let source = Source::Path(weird);

            let result = resolve(&source).unwrap();

            let canonical = path.canonicalize().unwrap();

            let root = result.asset_root.unwrap();
            prop_assert_eq!(root.as_path(), canonical.as_path());
        }
    }

    // URL inputs are always preserved
    proptest! {
        #[test]
        fn prop_url_is_identity(url in "https?://[a-z]{1,10}\\.com(/[a-z]{0,5})?") {
            let source = Source::Url(url.clone());

            let result = resolve(&source).unwrap();

            prop_assert_eq!(result.start_url, url);
            prop_assert!(result.asset_root.is_none());
        }
    }
}
