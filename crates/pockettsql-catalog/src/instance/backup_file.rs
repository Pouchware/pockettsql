use super::*;
use std::io::Write;

fn io_error(error: std::io::Error) -> SqlError {
    SqlError::internal(format!("Backup file operation failed: {error}"))
}

/// A sibling on the same filesystem so rename publishes one complete file.
/// Also owns plaintext scratch files for encrypted backups and restores.
pub(super) struct StagedFile(PathBuf);

impl StagedFile {
    pub fn new(dest: &Path) -> Result<Self, SqlError> {
        let path = dest.with_file_name(format!(".pql-{}.tmp", Uuid::new_v4()));
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).map_err(io_error)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), SqlError> {
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.0)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(io_error)
    }

    pub fn publish(self, dest: &Path) -> Result<(), SqlError> {
        fs::OpenOptions::new()
            .write(true)
            .open(&self.0)
            .and_then(|f| f.sync_all())
            .map_err(io_error)?;
        fs::rename(&self.0, dest).map_err(io_error)?;
        #[cfg(unix)]
        fs::File::open(parent(dest))
            .and_then(|d| d.sync_all())
            .map_err(io_error)?;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn parent(dest: &Path) -> &Path {
    dest.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

impl Instance {
    pub(super) fn backup_destination(&self, raw: &str) -> Result<PathBuf, SqlError> {
        let policy = self.file_io_policy.read().clone();
        let dest = resolve_sandboxed_path(
            policy.backup_dir.as_deref(),
            raw,
            policy.allow_file_io,
            true,
        )?;
        let invalid = || SqlError::new(3201, 16, 1, "Invalid or reserved backup destination.");
        let name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?
            .to_ascii_lowercase();
        fs::create_dir_all(parent(&dest)).map_err(io_error)?;
        let dir = fs::canonicalize(parent(&dest)).map_err(io_error)?;
        if let StorageMode::Directory(data) = &self.mode
            && dir == fs::canonicalize(data).map_err(io_error)?
            && [".db", ".db-wal", ".db-shm", ".db-journal"]
                .iter()
                .any(|s| name.ends_with(s))
        {
            return Err(invalid());
        }
        if crate::replication::reserved_archive_file(&name)
            && let Some(path) = self.wal_archiver().dir()
            && dir == fs::canonicalize(path).map_err(io_error)?
        {
            return Err(invalid());
        }
        match fs::symlink_metadata(&dest) {
            Ok(meta) if !meta.is_file() => return Err(invalid()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_error(e)),
            _ => {}
        }
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_staging_keeps_last_good_backup_and_cleans_scratch() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let dest = dir.join("last.bak");
        fs::write(&dest, b"good").unwrap();
        {
            let pending = StagedFile::new(&dest).unwrap();
            pending.write(b"partial").unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"good");
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let pending = StagedFile::new(&dest).unwrap();
        pending.write(b"complete").unwrap();
        pending.publish(&dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"complete");
        fs::remove_dir_all(dir).unwrap();
    }
}
