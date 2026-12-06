use crate::{entry_cursor::EntryCursor, managed_fs::ManagedFs, sst_entry_cursor::SstEntryCursor};
use forgedb_core::{DatabaseId, Limits, Result};
use forgedb_sstable::{TableEntry, TableMeta};
use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TableSnapshotLookup {
    Missing,
    Tombstone,
    Value(Vec<u8>),
}

/// Legacy materialized read, using the same codec as streaming reads.
pub(crate) fn read_entries(
    path: &Path,
    expected_database_id: DatabaseId,
    metadata: &TableMeta,
    limits: &Limits,
    max_file_size: u64,
    verify_checksums: bool,
    filesystem: &ManagedFs,
) -> Result<Vec<TableEntry>> {
    let mut cursor = SstEntryCursor::open_managed(
        path,
        expected_database_id,
        metadata,
        limits,
        max_file_size,
        verify_checksums,
        filesystem,
        false,
        false,
        (None, None),
    )?;
    let mut entries = Vec::new();
    while let Some(entry) = cursor.current() {
        entries.push(entry.clone());
        cursor.advance()?;
    }
    Ok(entries)
}
