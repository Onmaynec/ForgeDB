use std::path::{Path, PathBuf};

use forgedb_core::{Error, Result, SequenceNumber};
use forgedb_fs::{FileSystem, NativeFileSystem, read_identity};
use forgedb_manifest::{ManifestState, manifest_file_name, open_manifest};
use forgedb_wal::{WalBatch, replay_wal_numbered, wal_file_name};

use crate::Options;
use crate::inventory::FileInventory;
use crate::version_set::VersionSet;

const LOCK_FILE_NAME: &str = "LOCK";

/// Неразрушающий план normal recovery и безопасной уборки каталога.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryPlan {
    pub database_path: PathBuf,
    pub selected_manifest: String,
    pub replay_wals: Vec<String>,
    pub live_sstables: Vec<String>,
    pub obsolete_files: Vec<String>,
    pub orphan_files: Vec<String>,
    pub temporary_files: Vec<String>,
    pub backup_artifacts: Vec<String>,
    pub user_files: Vec<String>,
    pub unknown_files: Vec<String>,
    pub planned_safe_cleanup: Vec<String>,
    pub warnings: Vec<String>,
    pub blockers: Vec<String>,
}

/// Strict offline diagnostics; physical bytes can exceed valid bytes only on
/// an accepted trailing partial frame. No truncation is performed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalDiagnostics {
    pub name: String,
    pub previous: bool,
    pub physical_bytes: u64,
    pub valid_bytes: u64,
    pub frames: u64,
    pub operations: u64,
    pub first_sequence: Option<SequenceNumber>,
    pub last_sequence: Option<SequenceNumber>,
    pub truncated_tail: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryDiagnostics {
    pub plan: RecoveryPlan,
    pub manifest_bytes: u64,
    pub manifest_valid_bytes: u64,
    pub manifest_edits: u64,
    pub manifest_truncated_tail: bool,
    pub wals: Vec<WalDiagnostics>,
    pub retirement_records: usize,
}

pub(crate) fn sst_sequence_floor(manifest: &ManifestState) -> Option<SequenceNumber> {
    manifest
        .l0_files
        .iter()
        .map(|table| table.largest_sequence)
        .chain(
            manifest
                .level_files
                .iter()
                .map(|level| level.table.largest_sequence),
        )
        .max()
}

pub(crate) fn check_wal_sequence(batch: &WalBatch, floor: Option<SequenceNumber>) -> Result<()> {
    if floor.is_some_and(|floor| batch.sequence_start <= floor) {
        return Err(Error::corruption(
            "WAL generations",
            "WAL sequence overlaps earlier WAL or live SST",
        ));
    }
    Ok(())
}

impl RecoveryPlan {
    /// Анализирует authoritative metadata под process lock, не изменяя файлы базы.
    pub fn inspect(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::inspect_diagnostics(path)?.plan)
    }

    pub fn inspect_diagnostics(path: impl AsRef<Path>) -> Result<RecoveryDiagnostics> {
        let database_path = path.as_ref().to_path_buf();
        if !database_path.exists() {
            return Err(Error::invalid_argument(
                "path",
                "каталог базы не существует",
            ));
        }

        let filesystem = NativeFileSystem;
        let _lock = filesystem.lock_exclusive(&database_path.join(LOCK_FILE_NAME))?;
        let identity = read_identity(&filesystem, &database_path)?;
        let options = Options::default();
        let limits = options.limits()?;
        let opened = open_manifest(&filesystem, &database_path, identity, &limits, true)?;
        let manifest_replay = opened.replay;
        let manifest = opened.state;
        let journal =
            crate::retirement_journal::read_journal(&filesystem, &database_path, identity)?;
        if journal
            .keys()
            .any(|number| *number >= manifest.next_file_number)
        {
            return Err(Error::corruption(
                "retirement journal",
                "record exceeds allocation frontier",
            ));
        }
        let version = VersionSet::open(
            &database_path,
            identity,
            &manifest,
            &limits,
            options.level_count,
            options.max_compaction_bytes,
            (0, options.table_cache_capacity), // recovery inspection не заполняет block cache
        )?;
        let live_numbers = version
            .files_in_read_order()?
            .into_iter()
            .map(|table| table.metadata().file_number)
            .collect::<Vec<_>>();
        let inventory = FileInventory::build(&database_path, &manifest, live_numbers)?;

        let mut replay_wals = Vec::with_capacity(2);
        if let Some(previous) = manifest.previous_log_number {
            replay_wals.push(wal_file_name(previous));
        }
        replay_wals.push(wal_file_name(manifest.log_number));

        let selected_manifest = manifest_file_name(manifest.manifest_number);
        let mut plan = Self::from_inventory(
            database_path.clone(),
            selected_manifest.clone(),
            replay_wals,
            inventory,
        );
        // Missing referenced files are reported as blockers (rather than
        // silently pretending the inventory alone proves recovery).
        let mut wals = Vec::new();
        let mut floor = sst_sequence_floor(&manifest);
        if plan.blockers.is_empty() {
            for (number, previous) in manifest
                .previous_log_number
                .map(|n| (n, true))
                .into_iter()
                .chain(std::iter::once((manifest.log_number, false)))
            {
                let name = wal_file_name(number);
                let path = database_path.join(&name);
                let mut first = None;
                let replay =
                    replay_wal_numbered(&filesystem, &path, identity, number, &limits, |batch| {
                        check_wal_sequence(&batch, floor)?;
                        first.get_or_insert(batch.sequence_start);
                        Ok(())
                    })?;
                floor = floor.max(replay.last_sequence);
                if replay.truncated_tail {
                    plan.warnings.push(format!(
                        "{name}: trailing partial frame; writable open may truncate"
                    ));
                }
                wals.push(WalDiagnostics {
                    name,
                    previous,
                    physical_bytes: filesystem.file_size(&path)?,
                    valid_bytes: replay.valid_bytes,
                    frames: replay.frame_count,
                    operations: replay.operation_count,
                    first_sequence: first,
                    last_sequence: replay.last_sequence,
                    truncated_tail: replay.truncated_tail,
                });
            }
        }
        if manifest_replay.truncated_tail {
            plan.warnings.push("MANIFEST: trailing partial edit".into());
        }
        // Inventory-based guesses are NOT deletion authority. Only the journal
        // and an exact fingerprint can authorize SST cleanup.
        plan.planned_safe_cleanup.clear();
        for (&number, proof) in &journal {
            if !plan.blockers.is_empty() || version.is_live_file(number) {
                continue;
            }
            let name = forgedb_sstable::sst_file_name(number);
            match crate::retirement_journal::fingerprint(
                &filesystem,
                &database_path.join(&name),
                proof.size,
            ) {
                Ok(Some(actual)) if actual == *proof => plan.planned_safe_cleanup.push(name),
                Ok(None) => {}
                Ok(Some(_)) => plan
                    .warnings
                    .push(format!("{name}: retirement fingerprint mismatch")),
                Err(error) => plan.warnings.push(format!("{name}: {error}")),
            }
        }
        Ok(RecoveryDiagnostics {
            plan,
            manifest_bytes: filesystem.file_size(&database_path.join(selected_manifest))?,
            manifest_valid_bytes: manifest_replay.valid_bytes,
            manifest_edits: manifest_replay.edit_count,
            manifest_truncated_tail: manifest_replay.truncated_tail,
            wals,
            retirement_records: journal.len(),
        })
    }

    fn from_inventory(
        database_path: PathBuf,
        selected_manifest: String,
        replay_wals: Vec<String>,
        inventory: FileInventory,
    ) -> Self {
        let planned_safe_cleanup = Vec::new();

        let mut warnings = Vec::new();
        if !inventory.orphan_sst.is_empty() {
            warnings.push("обнаружены orphan SSTables; они не входят в live state".to_owned());
        }
        if !inventory.backup_artifacts.is_empty() {
            warnings
                .push("обнаружены backup artifacts; normal recovery их не использует".to_owned());
        }
        if !inventory.user_files.is_empty() {
            warnings.push(
                "обнаружены явно помеченные user files; cleanup их не затрагивает".to_owned(),
            );
        }
        if !inventory.unknown.is_empty() {
            warnings.push("обнаружены unknown files; автоматическое удаление запрещено".to_owned());
        }

        Self {
            database_path,
            selected_manifest,
            replay_wals,
            live_sstables: inventory.live_sst,
            obsolete_files: inventory.obsolete,
            orphan_files: inventory.orphan_sst,
            temporary_files: inventory.temporary,
            backup_artifacts: inventory.backup_artifacts,
            user_files: inventory.user_files,
            unknown_files: inventory.unknown,
            planned_safe_cleanup,
            warnings,
            blockers: inventory.blockers,
        }
    }

    /// Возвращает true, если inventory не содержит blockers normal recovery.
    #[must_use]
    pub fn can_open_normally(&self) -> bool {
        self.blockers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::{Database, WriteOptions};

    use super::*;

    #[test]
    fn plan_reports_manifest_wal_and_sstable_without_mutation() -> Result<()> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "forgedb-recovery-plan-{}-{unique}",
            std::process::id()
        ));
        let database = Database::open(&directory, Options::default())?;
        database.put(b"key", b"value", WriteOptions::sync())?;
        database.flush()?;
        database.close()?;

        let before = fs::read_dir(&directory)
            .map_err(|source| Error::io("read_test_directory", Some(directory.clone()), source))?
            .count();
        let plan = RecoveryPlan::inspect(&directory)?;
        let after = fs::read_dir(&directory)
            .map_err(|source| Error::io("read_test_directory", Some(directory.clone()), source))?
            .count();

        assert!(plan.selected_manifest.starts_with("MANIFEST-"));
        assert_eq!(plan.replay_wals.len(), 1);
        assert_eq!(plan.live_sstables.len(), 1);
        assert!(plan.can_open_normally());
        assert_eq!(before, after);

        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
