//! CLI-адаптер единого библиотечного codec LOGICAL_ARCHIVE V1.

use std::path::Path;

use forgedb::{
    ArchiveControl, ArchiveDetails, ColumnFamilies, Limits, Options, Result,
    export_archive_controlled, restore_archive_controlled, verify_archive_controlled,
};

fn print_report(details: ArchiveDetails) {
    let report = details.totals;
    println!("families: {}", report.families);
    println!("entries: {}", report.entries);
    println!("key bytes: {}", report.key_bytes);
    println!("value bytes: {}", report.value_bytes);
    println!("archive bytes: {}", details.file_bytes);
    for family in details.families {
        println!(
            "family {}: entries={} key_bytes={} value_bytes={} crc32c={:08x}",
            family.name,
            family.entries,
            family.key_bytes,
            family.value_bytes,
            family.logical_crc32c
        );
    }
}

pub(crate) fn export(database_path: &Path, archive_path: &Path) -> Result<()> {
    let families = ColumnFamilies::open(
        database_path,
        Options {
            read_only: true,
            create_if_missing: false,
            ..Options::default()
        },
    )?;
    let exported =
        export_archive_controlled(&families, archive_path, &mut ArchiveControl::default());
    let closing = families.close();
    let report = exported?;
    closing?;
    println!("logical archive: {}", archive_path.display());
    print_report(report);
    Ok(())
}

pub(crate) fn verify(archive_path: &Path) -> Result<()> {
    let report = verify_archive_controlled(
        archive_path,
        Limits::default(),
        &mut ArchiveControl::default(),
    )?;
    println!("logical archive: {}", archive_path.display());
    print_report(report);
    println!("status: OK");
    Ok(())
}

pub(crate) fn restore(archive_path: &Path, target: &Path) -> Result<()> {
    let report = restore_archive_controlled(
        archive_path,
        target,
        Options::default(),
        &mut ArchiveControl::default(),
    )?;
    println!("restored database: {}", target.display());
    print_report(report);
    Ok(())
}
