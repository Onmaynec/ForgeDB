//! CLI-адаптер единого библиотечного codec LOGICAL_ARCHIVE V1.

use std::path::Path;

use forgedb::{
    ArchiveReport, ColumnFamilies, Limits, Options, Result, export_archive, restore_archive,
    verify_archive,
};

fn print_report(report: ArchiveReport) {
    println!("families: {}", report.families);
    println!("entries: {}", report.entries);
    println!("key bytes: {}", report.key_bytes);
    println!("value bytes: {}", report.value_bytes);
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
    let exported = export_archive(&families, archive_path);
    let closing = families.close();
    let report = exported?;
    closing?;
    println!("logical archive: {}", archive_path.display());
    print_report(report);
    Ok(())
}

pub(crate) fn verify(archive_path: &Path) -> Result<()> {
    let report = verify_archive(archive_path, Limits::default())?;
    println!("logical archive: {}", archive_path.display());
    print_report(report);
    println!("status: OK");
    Ok(())
}

pub(crate) fn restore(archive_path: &Path, target: &Path) -> Result<()> {
    let report = restore_archive(archive_path, target, Options::default())?;
    println!("restored database: {}", target.display());
    print_report(report);
    Ok(())
}
