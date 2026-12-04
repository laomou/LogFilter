//! Buffered, atomic publication shared by configuration saves and log exports.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Writes to an exclusively created sibling, leaving the destination untouched
/// until commit. Callers must propagate write/flush errors and commit only a
/// result they intend to publish (which may be a deliberately partial export).
///
/// Commit flushes buffered data, syncs the file, closes it, then renames it over
/// the destination. Directory sync is best-effort on Unix and unavailable here
/// on other platforms; this is not a guarantee against every power-loss case.
/// The parent directory must exist. Concurrent outputs use independent files;
/// the last successful commit wins, without merging their contents.
///
/// Dropping an uncommitted output attempts to remove its temporary file, including
/// after write, flush, sync or rename errors. Abrupt process termination can leave
/// a temporary file behind; future outputs never truncate or reuse such files.
pub struct AtomicOutput {
    destination: PathBuf,
    temporary: Option<PathBuf>,
    writer: Option<BufWriter<File>>,
}

impl AtomicOutput {
    pub fn create(destination: &Path) -> io::Result<Self> {
        Self::create_with_counter(destination, &NEXT_TEMP)
    }

    fn create_with_counter(destination: &Path, next: &AtomicU64) -> io::Result<Self> {
        // Freeze relative paths before callers start writing.
        let destination = std::path::absolute(destination)?;
        let name = destination.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "output path has no file name")
        })?;
        for _ in 0..128 {
            let mut temporary_name = name.to_os_string();
            let id = next.fetch_add(1, Ordering::Relaxed);
            temporary_name.push(format!(".{}.{id}.tmp", std::process::id()));
            let temporary = destination.with_file_name(temporary_name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => {
                    return Ok(Self {
                        destination,
                        temporary: Some(temporary),
                        writer: Some(BufWriter::new(file)),
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary output file",
        ))
    }

    pub fn commit(mut self) -> io::Result<()> {
        let writer = self
            .writer
            .as_mut()
            .expect("uncommitted output has a writer");
        writer.flush()?;
        writer.get_ref().sync_all()?;
        // Close before renaming or cleaning up, including on Windows.
        drop(self.writer.take());
        fs::rename(self.temporary.as_ref().unwrap(), &self.destination)?;
        self.temporary = None;
        sync_parent_dir(&self.destination);
        Ok(())
    }
}

impl Write for AtomicOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer.as_mut().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.as_mut().unwrap().flush()
    }
}

impl Drop for AtomicOutput {
    fn drop(&mut self) {
        // Do not flush data we are discarding; release the handle before unlinking.
        if let Some(writer) = self.writer.take() {
            drop(writer.into_parts().0);
        }
        if let Some(temporary) = self.temporary.take() {
            let _ = fs::remove_file(temporary);
        }
    }
}

fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lf_atomic_output_{}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn assert_only(&self, expected: &[&str]) {
            let mut names: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            let mut expected = expected.to_vec();
            expected.sort();
            assert_eq!(names, expected);
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn commit_creates_and_replaces_only_after_complete_writes() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        for old in [None, Some(b"old contents".as_slice())] {
            if let Some(old) = old {
                fs::write(&destination, old).unwrap();
            }
            let mut output = AtomicOutput::create(&destination).unwrap();
            output.write_all(b"new\r\n\xffcontents").unwrap();
            output.flush().unwrap();
            assert_eq!(fs::read(&destination).ok().as_deref(), old);
            output.commit().unwrap();
            assert_eq!(fs::read(&destination).unwrap(), b"new\r\n\xffcontents");
            dir.assert_only(&["output"]);
        }
    }

    #[test]
    fn dropping_uncommitted_output_preserves_destination_and_cleans_up() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        for old in [None, Some(b"original".as_slice())] {
            if let Some(old) = old {
                fs::write(&destination, old).unwrap();
            }
            let mut output = AtomicOutput::create(&destination).unwrap();
            output.write_all(b"unpublished").unwrap();
            output.flush().unwrap();
            drop(output);
            assert_eq!(fs::read(&destination).ok().as_deref(), old);
            dir.assert_only(if old.is_some() { &["output"] } else { &[] });
        }
    }

    #[test]
    fn overlapping_outputs_never_share_a_temporary_file() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        let mut first = AtomicOutput::create(&destination).unwrap();
        let mut second = AtomicOutput::create(&destination).unwrap();
        first.write_all(b"first").unwrap();
        second.write_all(b"second").unwrap();
        first.commit().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"first");
        second.commit().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"second");
        dir.assert_only(&["output"]);
    }

    #[test]
    fn aborting_one_output_does_not_remove_another_outputs_data() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        let mut first = AtomicOutput::create(&destination).unwrap();
        let mut second = AtomicOutput::create(&destination).unwrap();
        first.write_all(b"discard").unwrap();
        second.write_all(b"keep").unwrap();
        second.flush().unwrap();
        drop(first);
        second.commit().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"keep");
        dir.assert_only(&["output"]);
    }

    #[test]
    fn rename_failure_cleans_up_and_preserves_existing_directory() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), b"original").unwrap();
        let mut output = AtomicOutput::create(&destination).unwrap();
        output.write_all(b"cannot replace a directory").unwrap();
        assert!(output.commit().is_err());
        assert_eq!(fs::read(destination.join("keep")).unwrap(), b"original");
        dir.assert_only(&["output"]);
    }

    #[test]
    fn creation_failure_does_not_create_missing_parent_directories() {
        let dir = Directory::new();
        assert!(AtomicOutput::create(&dir.0.join("missing/output")).is_err());
        dir.assert_only(&[]);
    }

    #[test]
    fn stale_temporary_files_are_skipped_without_truncation() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        let stale_name = format!("output.{}.0.tmp", std::process::id());
        let stale = dir.0.join(&stale_name);
        fs::write(&stale, b"left by an interrupted process").unwrap();
        let mut output =
            AtomicOutput::create_with_counter(&destination, &AtomicU64::new(0)).unwrap();
        output.write_all(b"new output").unwrap();
        output.commit().unwrap();
        assert_eq!(fs::read(stale).unwrap(), b"left by an interrupted process");
        assert_eq!(fs::read(destination).unwrap(), b"new output");
        dir.assert_only(&["output", &stale_name]);
    }

    #[cfg(unix)]
    #[test]
    fn temporary_file_creation_never_follows_a_preexisting_symlink() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        let protected = dir.0.join("protected");
        fs::write(&protected, b"original").unwrap();
        let link_name = format!("output.{}.0.tmp", std::process::id());
        let link = dir.0.join(&link_name);
        std::os::unix::fs::symlink(&protected, &link).unwrap();
        let mut output =
            AtomicOutput::create_with_counter(&destination, &AtomicU64::new(0)).unwrap();
        output.write_all(b"new output").unwrap();
        output.commit().unwrap();
        assert_eq!(fs::read(protected).unwrap(), b"original");
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(destination).unwrap(), b"new output");
        dir.assert_only(&["output", "protected", &link_name]);
    }

    #[test]
    fn exhausted_temporary_names_preserve_existing_files() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        fs::write(&destination, b"original").unwrap();
        for id in 0..128 {
            fs::write(
                dir.0
                    .join(format!("output.{}.{id}.tmp", std::process::id())),
                b"stale",
            )
            .unwrap();
        }
        let error = AtomicOutput::create_with_counter(&destination, &AtomicU64::new(0))
            .err()
            .expect("all candidate names are occupied");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(destination).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 129);
        for id in 0..128 {
            assert_eq!(
                fs::read(
                    dir.0
                        .join(format!("output.{}.{id}.tmp", std::process::id()))
                )
                .unwrap(),
                b"stale"
            );
        }
    }

    #[test]
    fn unwinding_discards_uncommitted_output() {
        let dir = Directory::new();
        let destination = dir.0.join("output");
        let result = std::panic::catch_unwind(|| {
            let mut output = AtomicOutput::create(&destination).unwrap();
            output.write_all(b"incomplete").unwrap();
            panic!("injected writer panic");
        });
        assert!(result.is_err());
        dir.assert_only(&[]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_flush_and_sync_failures_preserve_destination_and_clean_up() {
        // Private fault injection uses real failing OS handles, without exposing
        // filesystem plumbing in the caller's interface.
        for (device, large_write) in [
            ("/dev/full", true),
            ("/dev/full", false),
            ("/dev/null", false),
        ] {
            let dir = Directory::new();
            let destination = dir.0.join("output");
            fs::write(&destination, b"original").unwrap();
            let mut output = AtomicOutput::create(&destination).unwrap();
            output.writer = Some(BufWriter::new(
                OpenOptions::new().write(true).open(device).unwrap(),
            ));
            if large_write {
                assert!(output.write_all(&[b'x'; 16 * 1024]).is_err());
                drop(output);
            } else {
                output.write_all(b"buffered").unwrap();
                assert!(output.commit().is_err());
            }
            assert_eq!(fs::read(&destination).unwrap(), b"original");
            dir.assert_only(&["output"]);
        }
    }
}
