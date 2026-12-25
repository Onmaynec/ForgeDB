//! Публичный API ForgeDB.
//!
//! WAL/LSM storage core с snapshot isolation, индексными SST reads, bounded
//! decoded-block cache, lazy SST readers, безопасной очисткой retired SST и повторяемым close.
//! Default persisted WAL/SSTable/MANIFEST форматы не меняются; SST V2 — opt-in. Каждая именованная
//! Column Family имеет собственный локальный WAL/LSM и registry V1.
//! FQL V1 реализован в `forgedb-cli` поверх публичных API; persisted format не меняется.

mod archive;
#[cfg(test)]
mod catalog_barrier;
mod column_families;
mod database;
mod entry_cursor;
#[cfg(test)]
mod fault;
mod incremental;
mod inventory;
mod iterator;
mod managed_fs;
mod mvcc_memtable;
mod obsolete;
mod options;
mod physical_checkpoint;
mod read_options;
mod recovery_plan;
mod resources;
mod retirement_journal;
mod snapshot;
mod sst_entry_cursor;
mod table_scan;
mod transaction;
mod verify;
mod version_set;
mod write_options;

pub use archive::{
    ArchiveControl, ArchiveDetails, ArchiveFamilyReport, ArchiveLimits, ArchivePhase,
    ArchiveProgress, ArchiveReport, export_archive, export_archive_controlled, export_snapshot,
    export_snapshot_controlled, restore_archive, restore_archive_controlled, verify_archive,
    verify_archive_against, verify_archive_controlled,
};
pub use column_families::{
    ColumnFamilies, ColumnFamiliesSnapshot, ColumnFamilyInfo, FamilyMaintenance,
    FamilyMaintenanceBatchReport, FamilyMaintenanceReport, FamilyResidency,
};
pub use database::coordinated::CatalogTransactionOutcome;
pub use database::{
    BackgroundOptions, BackgroundStats, BackgroundTask, GroupCommitOptions, GroupCommitStats,
    MaintenanceStats, StreamingDatabase as Database, WritePipelineOptions,
};
pub use forgedb_core::{
    BatchOperation, ColumnFamilyId, DatabaseId, Error, InternalKey, InternalKeyCodec,
    InternalKeyComparator, Limits, Result, SequenceNumber, ValueType, WriteBatch,
};
pub use forgedb_sstable::{CacheStats, TableCompression, TableHandleStats, TableMeta};
pub use incremental::pitr::retention::{
    PitrPrunePlan, PitrRetention, PitrSegment, PitrSegments, apply_pitr_prune, list_pitr_segments,
    plan_pitr_prune,
};
pub use incremental::pitr::{
    PitrLimits, PitrPoint, PitrReport, PitrTarget, create_pitr_archive,
    create_segmented_pitr_archive, inspect_pitr, list_pitr_points, restore_pitr,
};
pub use incremental::{
    IncrementalBackupReport, create_incremental_backup, list_incremental_backups,
    restore_incremental_backup, verify_incremental_backup,
};
pub use inventory::FileInventory;
pub use iterator::DbIterator;
pub use obsolete::{CleanupReport, GcPlan};
pub use options::{Options, TuningProfile};
pub use physical_checkpoint::{
    CheckpointFamily, CheckpointLimits, CheckpointReport, PhysicalCheckpointLimits,
    PhysicalCheckpointReport, create_physical_checkpoint,
};
pub use read_options::ReadOptions;
pub use recovery_plan::{RecoveryDiagnostics, RecoveryPlan, WalDiagnostics};
pub use resources::{BudgetStats, ResourceGovernor, ResourceLimits, ResourceStats};
pub use snapshot::Snapshot;
pub use transaction::{
    Transaction, TransactionIsolation, TransactionRow, TransactionSavepoint, TransactionState,
};
pub use verify::{VerifyOptions, VerifyReport};
pub use write_options::{Durability, WriteOptions};
