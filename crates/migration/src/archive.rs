//! Pack a COGX archive directory into `.cogx.tar.gz` for transport.
//!
//! Python's `POST /api/v1/remember` with `content_type=cogx-archive` takes a
//! single tarball, not a directory, so this is the encoding a Rust `push`
//! needs. It is the sending half of Python's `archive.py`; the receiving half
//! (`unpack_archive`) lives there.

use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::error::{MigrationError, MigrationResult};

/// Suffix Python's `pack_archive` uses. Kept identical so an uploaded file
/// name looks the same coming from either SDK.
pub const ARCHIVE_SUFFIX: &str = ".cogx.tar.gz";

/// Tar and gzip an archive directory so its files sit at the tarball root.
///
/// Root placement matters: Python's `find_archive_root` accepts `manifest.json`
/// at the tarball root or inside a *single* subdirectory, and nothing else.
pub fn pack_archive(
    archive_dir: impl AsRef<Path>,
    tar_path: impl Into<PathBuf>,
) -> MigrationResult<PathBuf> {
    let archive_dir = archive_dir.as_ref();
    let tar_path = tar_path.into();

    let file = create_output(&tar_path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = tar::Builder::new(encoder);

    // Only the writer's own files, never everything in the directory.
    // `-o` is caller-supplied, so a user pointing it at a populated directory
    // (`export -o ~/notes --pack`) would otherwise ship the rest of that
    // directory inside a tarball they hand to someone else. Python's
    // equivalent rglobs the whole tree, but only ever over a directory
    // `push()` just created for the purpose.
    let mut names: Vec<&str> = crate::cogx::OWNED_FILES.to_vec();
    names.sort_unstable();

    for name in names {
        let path = archive_dir.join(name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(MigrationError::io(&path, error)),
        };
        // An owned name that is a symlink (or anything but a regular file)
        // would otherwise ship its target's bytes under the owned name.
        // Python's `tar.add` never reads a link target (dereference=False) and
        // its `unpack_archive` drops link members
        // (topoteretes/cognee@351fc3274 cognee/modules/migration/archive.py:24-45),
        // so a receiver never gets the target either way; aborting surfaces
        // the tampering instead of silently dropping the file (SDK-2006).
        if !meta.file_type().is_file() {
            return Err(refuse(
                &path,
                "refusing to archive a symlink or non-regular file",
            ));
        }
        let mut file = open_no_follow(&path)?;
        let opened = file
            .metadata()
            .map_err(|error| MigrationError::io(&path, error))?;
        if !opened.file_type().is_file() {
            return Err(refuse(
                &path,
                "refusing to archive a symlink or non-regular file",
            ));
        }
        builder
            .append_file(name, &mut file)
            .map_err(|error| MigrationError::io(&path, error))?;
    }

    builder
        .into_inner()
        .map_err(|error| MigrationError::io(&tar_path, error))?
        .finish()
        .map_err(|error| MigrationError::io(&tar_path, error))?;

    Ok(tar_path)
}

fn refuse(path: &Path, reason: &'static str) -> MigrationError {
    MigrationError::io(path, std::io::Error::new(ErrorKind::InvalidInput, reason))
}

/// Open an owned input for reading without following a final symlink.
fn open_no_follow(path: &Path) -> MigrationResult<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: a FIFO swapped in after the lstat must not hang.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
        .open(path)
        .map_err(|error| MigrationError::io(path, error))
}

/// Create (or truncate) the output tarball, refusing a symlinked path.
///
/// Rust-only hardening (SDK-2006): Python's `tarfile.open(tar_path, "w:gz")`
/// follows a symlink there. No legitimate export targets a symlinked
/// `.cogx.tar.gz`; a caller can pass the resolved path instead.
fn create_output(tar_path: &Path) -> MigrationResult<File> {
    match std::fs::symlink_metadata(tar_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(refuse(
                tar_path,
                "refusing to write the archive through a symlink",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(MigrationError::io(tar_path, error)),
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options
        .open(tar_path)
        .map_err(|error| MigrationError::io(tar_path, error))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::cogx::MANIFEST_FILE;
    use flate2::read::GzDecoder;

    #[test]
    fn manifest_lands_at_the_tarball_root() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join(MANIFEST_FILE), "{}").unwrap();
        std::fs::write(archive.join("entities.jsonl"), "{}\n").unwrap();

        let tar_path = pack_archive(&archive, dir.path().join("out.cogx.tar.gz")).unwrap();

        let names: Vec<String> = tar::Archive::new(GzDecoder::new(File::open(&tar_path).unwrap()))
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect();

        assert!(
            names.contains(&MANIFEST_FILE.to_string()),
            "manifest is not at the tarball root: {names:?}"
        );
        assert!(names.contains(&"entities.jsonl".to_string()));
    }
    #[cfg(unix)]
    #[test]
    fn a_symlinked_owned_file_aborts_the_pack() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join(MANIFEST_FILE), "{}").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "TOPSECRET").unwrap();
        std::os::unix::fs::symlink(&secret, archive.join("entities.jsonl")).unwrap();

        let err = pack_archive(&archive, dir.path().join("out.cogx.tar.gz"))
            .expect_err("a symlinked owned file must abort the pack");
        assert!(
            err.to_string().contains("entities.jsonl"),
            "error names the path: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_output_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join(MANIFEST_FILE), "{}").unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        let out = dir.path().join("out.cogx.tar.gz");
        std::os::unix::fs::symlink(&victim, &out).unwrap();

        pack_archive(&archive, &out).expect_err("a symlinked output path must be refused");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[test]
    fn repacking_over_an_existing_regular_output_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join(MANIFEST_FILE), "{}").unwrap();
        let out = dir.path().join("out.cogx.tar.gz");
        std::fs::write(&out, "stale").unwrap();

        pack_archive(&archive, &out).unwrap();
        let mut tar = tar::Archive::new(GzDecoder::new(File::open(&out).unwrap()));
        let mut entry = tar.entries().unwrap().next().unwrap().unwrap();
        let mut body = String::new();
        std::io::Read::read_to_string(&mut entry, &mut body).unwrap();
        assert_eq!(body, "{}");
    }
}
