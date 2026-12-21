use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TemporaryPath(PathBuf);

impl TemporaryPath {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TemporaryPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn temporary_sibling(destination: &Path) -> io::Result<(TemporaryPath, File)> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for _ in 0..100 {
        let candidate = parent.join(format!(
            ".primer-scout-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((TemporaryPath(candidate), file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary output",
    ))
}

pub(crate) fn publish_new_output(
    path: &Path,
    write_report: impl FnOnce(&mut BufWriter<File>) -> Result<()>,
) -> Result<()> {
    let (temporary, file) = temporary_sibling(path)
        .with_context(|| format!("cannot prepare output '{}'", path.display()))?;
    let mut writer = BufWriter::new(file);
    write_report(&mut writer)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    // A same-directory hard link publishes the complete file without replacing
    // an existing destination, even if another process created it during the scan.
    fs::hard_link(temporary.path(), path)
        .with_context(|| format!("cannot publish new output '{}'", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_report_never_leaves_a_partial_destination() {
        let root = std::env::temp_dir().join(format!("primer_output_{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let target = root.join("report.tsv");
        let result = publish_new_output(&target, |writer| {
            writer.write_all(b"partial")?;
            anyhow::bail!("simulated failure")
        });
        assert!(result.is_err());
        assert!(!target.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::write(&target, b"existing").unwrap();
        assert!(
            publish_new_output(&target, |writer| {
                writer.write_all(b"new")?;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&target).unwrap(), b"existing");
        fs::remove_file(target).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
