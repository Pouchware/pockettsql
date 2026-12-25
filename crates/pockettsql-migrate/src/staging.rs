use crate::model::{MigratedDatabase, TableMigrationSummary};
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::SqlError;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Import {
    stage: Arc<Instance>,
    _scratch: Scratch,
    name: String,
    replace: bool,
}

impl Import {
    pub fn begin(
        dir: &Path,
        target: &Instance,
        db: &MigratedDatabase,
        replace: bool,
    ) -> Result<(Self, Session), SqlError> {
        if !replace && target.resolve_database_name(&db.name)?.is_some() {
            return Err(SqlError::database_already_exists(&db.name));
        }
        let path = dir.join(format!(".import-{}", uuid::Uuid::new_v4()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let scratch = Scratch(path);
        let stage = Instance::open_dir(&scratch.0)?;
        let session = crate::loader::install_schema(&Engine::new(stage.clone()), db)?;
        Ok((
            Self {
                stage,
                _scratch: scratch,
                name: db.name.clone(),
                replace,
            },
            session,
        ))
    }

    pub fn publish(
        self,
        target: &Instance,
        session: Session,
        tables: &[TableMigrationSummary],
    ) -> Result<(), SqlError> {
        drop(session);
        for table in tables {
            if let Some(v) = &table.verification
                && !v.rows_matched
            {
                return Err(SqlError::internal(format!(
                    "Verification failed for {}.{}: {}",
                    table.schema,
                    table.name,
                    v.sample_mismatch.as_deref().unwrap_or("row mismatch")
                )));
            }
        }
        target.install_migration(&self.name, &self.stage, self.replace)
    }
}
