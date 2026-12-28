//! Files an agent may hand to a page: only those in the upload folder of its session.

use crate::resources::private_dir;
use sonde_proto::{SondeError, SondeResult};
use std::{
    io::Write,
    path::{Component, Path, PathBuf},
};

const MAX_FILES: usize = 20;
/// All files of one session together.
const MAX_BYTES: u64 = 256 << 20;

/// The folder inside a session's own directory. It goes away with the session.
pub(crate) fn dir(session: &Path) -> PathBuf {
    session.join("uploads")
}

/// `dir` relative to the data directory. Clients never learn where that is.
pub(crate) fn shown(dir: &Path) -> String {
    // browser/run/<run>/downloads/<browser>/uploads
    const DEPTH: usize = 6;
    let parts: Vec<_> = dir.iter().map(|p| p.to_string_lossy()).collect();
    parts[parts.len().saturating_sub(DEPTH)..].join("/")
}

/// Write a file that a client sent.
pub(crate) fn store(dir: &Path, name: &str, content: &[u8]) -> SondeResult<()> {
    let mut parts = Path::new(name).components();
    let plain = matches!(parts.next(), Some(Component::Normal(only)) if only == name);
    if !plain || name.len() > 255 || name.contains('\0') {
        return Err(SondeError::invalid("this is not a plain file name")
            .with_fix("Leave out folders, e.g. cv.pdf."));
    }
    private_dir(dir)?;
    let mut total = content.len() as u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() != name {
            total += entry.metadata()?.len();
        }
    }
    if total > MAX_BYTES {
        return Err(
            SondeError::invalid("the files of this session are too large")
                .with_fix("A session takes 256 MB in total. Use a new session for more."),
        );
    }
    let path = dir.join(name);
    // Removes a symlink itself, and `create_new` does not follow one.
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let mut file = std::fs::File::create_new(path)?;
    Ok(file.write_all(content)?)
}

/// Absolute paths of `files`. Refuses anything that is not a plain file inside `dir`.
pub(crate) fn resolve(dir: &Path, files: &[String]) -> SondeResult<Vec<String>> {
    if files.is_empty() || files.len() > MAX_FILES {
        return Err(SondeError::invalid("upload takes 1 to 20 files"));
    }
    private_dir(dir)?;
    let dir = dir.canonicalize()?;
    files.iter().map(|f| resolve_one(&dir, f)).collect()
}

fn resolve_one(dir: &Path, file: &str) -> SondeResult<String> {
    let place = || format!("Use a file in {} of the data directory.", shown(dir));
    let outside = || SondeError::invalid("the file is not in the upload folder").with_fix(place());
    let given = Path::new(file);
    let inside = given.strip_prefix(dir).unwrap_or(given);
    let plain = inside
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    if !plain || inside.as_os_str().is_empty() {
        return Err(outside());
    }
    let path = dir.join(inside);
    let real = path
        .canonicalize()
        .map_err(|_| SondeError::not_found("upload file", file).with_fix(place()))?;
    // They differ if a symlink is on the way.
    if real != path {
        return Err(outside());
    }
    if !real.is_file() {
        return Err(SondeError::invalid("only regular files can be uploaded").with_fix(place()));
    }
    real.into_os_string()
        .into_string()
        .map_err(|_| SondeError::invalid("the file name is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use sonde_proto::ErrorCode;
    use std::os::unix::fs::symlink;

    fn one(dir: &Path, file: &str) -> SondeResult<Vec<String>> {
        resolve(dir, &[file.to_owned()])
    }

    #[test]
    fn only_files_inside_the_folder() {
        let root = tempfile::tempdir().unwrap();
        let session = root.path().canonicalize().unwrap();
        let up = dir(&session);
        std::fs::create_dir_all(up.join("sub")).unwrap();
        std::fs::write(session.join("secret"), "s").unwrap();
        std::fs::write(up.join("cv.pdf"), "x").unwrap();
        std::fs::write(up.join("sub/b.txt"), "x").unwrap();
        symlink(session.join("secret"), up.join("link")).unwrap();
        symlink(&session, up.join("way")).unwrap();

        let cv = up.join("cv.pdf").to_str().unwrap().to_owned();
        assert_eq!(one(&up, "cv.pdf").unwrap(), [cv.as_str()]);
        assert_eq!(one(&up, &cv).unwrap(), [cv.as_str()]);
        one(&up, "sub/b.txt").unwrap();
        let secret = session.join("secret");
        for bad in [
            "../secret",
            "sub/../../secret",
            "link",
            "way/secret",
            "",
            ".",
            "sub",
            "/etc/passwd",
            secret.to_str().unwrap(),
        ] {
            let e = one(&up, bad).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "{bad}");
        }
        let e = one(&up, "missing").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert!(resolve(&up, &[]).is_err());
    }

    #[test]
    fn stored_files_can_be_uploaded_and_stay_inside() {
        let root = tempfile::tempdir().unwrap();
        let session = root.path().canonicalize().unwrap();
        let up = dir(&session);
        store(&up, "cv.pdf", b"old").unwrap();
        store(&up, "cv.pdf", b"new").unwrap();
        let path = one(&up, "cv.pdf").unwrap().remove(0);
        assert_eq!(std::fs::read(path).unwrap(), b"new");

        std::fs::write(session.join("secret"), "s").unwrap();
        symlink(session.join("secret"), up.join("link")).unwrap();
        store(&up, "link", b"x").unwrap();
        assert_eq!(std::fs::read(session.join("secret")).unwrap(), b"s");
        for bad in ["", ".", "..", "a/b", "/a", "../a", "a/", "./a", "a\0b"] {
            let e = store(&up, bad, b"x").unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "{bad:?}");
        }
    }

    #[test]
    fn the_folder_is_shown_relative_to_the_data_directory() {
        let d = dir(Path::new("/home/me/data/browser/run/run_1/downloads/b_1"));
        assert_eq!(shown(&d), "browser/run/run_1/downloads/b_1/uploads");
    }

    proptest! {
        #[test]
        fn nothing_outside_is_ever_returned(path in "(\\.\\./|a/|/|\\./|link/|b){0,6}") {
            let root = tempfile::tempdir().unwrap();
            let session = root.path().canonicalize().unwrap();
            let up = dir(&session);
            std::fs::create_dir_all(up.join("a")).unwrap();
            for f in [session.join("b"), up.join("b"), up.join("a/b")] {
                std::fs::write(f, "x").unwrap();
            }
            symlink(&session, up.join("link")).unwrap();
            if let Ok(found) = one(&up, &path) {
                prop_assert!(Path::new(&found[0]).starts_with(&up), "{path}");
                prop_assert!(!path.contains("..") && !path.contains("link"));
            }
        }
    }
}
