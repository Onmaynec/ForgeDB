use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::PathBuf;

mod archive;
mod diagnostics_json;
mod fql;
mod pitr;

use forgedb::{
    ColumnFamilies, ColumnFamilyId, Database, Error, FileInventory, Options,
    PhysicalCheckpointLimits, ReadOptions, RecoveryPlan, Result, VerifyOptions, WriteOptions,
};

fn main() {
    let exit_code = match run() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Ошибка ForgeDB: {error}");
            exit_code_for_error(&error)
        }
    };
    std::process::exit(exit_code);
}

fn run() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let command = arguments
        .next()
        .ok_or_else(|| Error::invalid_argument("command", usage()))?;
    match command.as_str() {
        "version" | "--version" | "-V" => {
            ensure_no_extra(arguments)?;
            println!("ForgeDB {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "export" => {
            let database = PathBuf::from(required(&mut arguments, "database")?);
            let output = PathBuf::from(required(&mut arguments, "archive")?);
            ensure_no_extra(arguments)?;
            archive::export(&database, &output)
        }
        "archive-verify" => {
            let input = PathBuf::from(required(&mut arguments, "archive")?);
            ensure_no_extra(arguments)?;
            archive::verify(&input)
        }
        "restore" => {
            let input = PathBuf::from(required(&mut arguments, "archive")?);
            let target = PathBuf::from(required(&mut arguments, "new_database")?);
            ensure_no_extra(arguments)?;
            archive::restore(&input, &target)
        }
        "pitr-init" | "pitr-info" | "pitr-log" | "pitr-restore" | "pitr-segments"
        | "pitr-prune" => pitr::run(&command, arguments),
        "backup-list" => {
            let repository = required(&mut arguments, "repository")?;
            ensure_no_extra(arguments)?;
            for report in
                forgedb::list_incremental_backups(repository, forgedb::CheckpointLimits::default())?
            {
                print_backup(&report);
            }
            Ok(())
        }
        "backup-create" | "backup-verify" | "backup-restore" => {
            let source = if command == "backup-create" {
                Some(required(&mut arguments, "database")?)
            } else {
                None
            };
            let repository = required(&mut arguments, "repository")?;
            let generation = required(&mut arguments, "generation")?
                .parse::<u32>()
                .map_err(|_| Error::invalid_argument("generation", "ожидается номер поколения"))?;
            let target = if command == "backup-restore" {
                Some(required(&mut arguments, "new_database")?)
            } else {
                None
            };
            ensure_no_extra(arguments)?;
            let limits = forgedb::CheckpointLimits::default();
            let report = if let Some(path) = source {
                forgedb::create_incremental_backup(
                    path,
                    repository,
                    generation,
                    Options::default(),
                    limits,
                )?
            } else if let Some(path) = target {
                forgedb::restore_incremental_backup(
                    repository,
                    generation,
                    path,
                    Options::default(),
                    limits,
                )?
            } else {
                forgedb::verify_incremental_backup(repository, generation, limits)?
            };
            print_backup(&report);
            Ok(())
        }
        "physical-checkpoint" => {
            let path = PathBuf::from(required(&mut arguments, "database")?);
            let target = PathBuf::from(required(&mut arguments, "new_database")?);
            let max_bytes = arguments
                .next()
                .map(|value| {
                    value.parse::<u64>().map_err(|_| {
                        Error::invalid_argument("max_bytes", "ожидается целое число байтов")
                    })
                })
                .transpose()?
                .unwrap_or(u64::MAX);
            ensure_no_extra(arguments)?;
            let group = ColumnFamilies::open(
                path,
                Options {
                    read_only: true,
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            let report = group.physical_checkpoint(
                target,
                PhysicalCheckpointLimits {
                    max_bytes,
                    ..PhysicalCheckpointLimits::default()
                },
            )?;
            group.close()?;
            println!(
                "physical checkpoint: families={} files={} bytes={}",
                report.families.len(),
                report.files,
                report.bytes
            );
            Ok(())
        }
        "delete-range" => {
            let path = PathBuf::from(required(&mut arguments, "path")?);
            let start = required(&mut arguments, "start")?.into_bytes();
            let end = required(&mut arguments, "end_exclusive")?.into_bytes();
            let max_keys = required(&mut arguments, "max_keys")?
                .parse::<usize>()
                .map_err(|_| Error::invalid_argument("max_keys", "ожидается целое число"))?;
            ensure_no_extra(arguments)?;
            let db = Database::open(
                path,
                Options {
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            let count = db.delete_range_bounded(start..end, max_keys, WriteOptions::sync())?;
            db.close()?;
            println!("deleted={count}");
            Ok(())
        }
        "maintenance-all" => {
            let path = required(&mut arguments, "path")?;
            let action = match required(&mut arguments, "action")?.as_str() {
                "flush" => forgedb::FamilyMaintenance::Flush,
                "compact" => forgedb::FamilyMaintenance::Compact,
                "checkpoint-manifest" => forgedb::FamilyMaintenance::CheckpointManifest,
                _ => {
                    return Err(Error::invalid_argument(
                        "action",
                        "flush | compact | checkpoint-manifest",
                    ));
                }
            };
            ensure_no_extra(arguments)?;
            let families = ColumnFamilies::open(
                path,
                Options {
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            let reports = families.maintain_all(action, 1025)?;
            let mut first_error = None;
            for report in reports {
                match report.result {
                    Ok(stats) => println!(
                        "{}\t{}\tOK\tlive_sst_bytes={}",
                        report.family.id.get(),
                        report.family.name,
                        stats.live_sst_bytes
                    ),
                    Err(error) => {
                        eprintln!(
                            "{}\t{}\tERROR: {error}",
                            report.family.id.get(),
                            report.family.name
                        );
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
            families.close()?;
            if let Some(error) = first_error {
                return Err(error);
            }
            Ok(())
        }
        "doctor" => {
            let path = PathBuf::from(required(&mut arguments, "path")?);
            let mut deep = false;
            let mut json = false;
            for argument in arguments {
                match argument.as_str() {
                    "--deep" if !deep => deep = true,
                    "--json" if !json => json = true,
                    _ => return Err(Error::invalid_argument("doctor_option", usage())),
                }
            }
            if json {
                diagnostics_json::doctor(&path, deep)
            } else {
                run_doctor(path, deep)
            }
        }
        "put" => {
            let path = required(&mut arguments, "path")?;
            let key = required(&mut arguments, "key")?;
            let value = required(&mut arguments, "value")?;
            let flag = arguments.next();
            if flag.as_deref() == Some("--pitr") {
                let archive = required(&mut arguments, "archive")?;
                ensure_no_extra(arguments)?;
                let group = pitr::open(path, false, Some(archive))?;
                group.default_database().put(
                    key.as_bytes(),
                    value.as_bytes(),
                    WriteOptions::sync(),
                )?;
                return group.close();
            }
            let write_options = parse_write_options(flag.as_deref())?;
            ensure_no_extra(arguments)?;
            let database = Database::open(PathBuf::from(path), Options::default())?;
            database.put(key.as_bytes(), value.as_bytes(), write_options)?;
            database.close()
        }
        "get" => {
            let path = required(&mut arguments, "path")?;
            let key = required(&mut arguments, "key")?;
            ensure_no_extra(arguments)?;
            // GET должен быть read-only: опечатка в пути не создаёт новую базу.
            let database = Database::open(
                PathBuf::from(path),
                Options {
                    read_only: true,
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            if let Some(value) = database.get(key.as_bytes())? {
                write_bytes_line(&value)?;
            }
            database.close()
        }
        "delete" => {
            let path = required(&mut arguments, "path")?;
            let key = required(&mut arguments, "key")?;
            let flag = arguments.next();
            if flag.as_deref() == Some("--pitr") {
                let archive = required(&mut arguments, "archive")?;
                ensure_no_extra(arguments)?;
                let group = pitr::open(path, false, Some(archive))?;
                group
                    .default_database()
                    .delete(key.as_bytes(), WriteOptions::sync())?;
                return group.close();
            }
            let write_options = parse_write_options(flag.as_deref())?;
            ensure_no_extra(arguments)?;
            let database = Database::open(PathBuf::from(path), Options::default())?;
            database.delete(key.as_bytes(), write_options)?;
            database.close()
        }
        "transaction" | "tx" => run_transaction_command(arguments),
        "cf" => run_column_family_command(arguments),
        "fql" => run_fql_once(arguments),
        "shell" => run_fql_shell(arguments),
        "scan" => {
            let path = required(&mut arguments, "path")?;
            let start = arguments.next().map(String::into_bytes);
            let end = arguments.next().map(String::into_bytes);
            ensure_no_extra(arguments)?;
            let database = Database::open(
                PathBuf::from(path),
                Options {
                    read_only: true,
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            let iterator = match (start, end) {
                (None, None) => database.scan(.., ReadOptions::default())?,
                (Some(start), None) => database.scan(start.., ReadOptions::default())?,
                (None, Some(end)) => database.scan(..end, ReadOptions::default())?,
                (Some(start), Some(end)) => database.scan(start..end, ReadOptions::default())?,
            };
            let mut stdout = std::io::stdout().lock();
            for row in iterator {
                let (key, value) = row?;
                stdout
                    .write_all(&key)
                    .and_then(|_| stdout.write_all(b"\t"))
                    .and_then(|_| stdout.write_all(&value))
                    .and_then(|_| stdout.write_all(b"\n"))
                    .map_err(|source| Error::io("write_stdout", None, source))?;
            }
            drop(stdout);
            database.close()
        }
        "compact" => {
            let path = required(&mut arguments, "path")?;
            let start = arguments.next().map(String::into_bytes);
            let end = arguments.next().map(String::into_bytes);
            ensure_no_extra(arguments)?;
            let database = Database::open(PathBuf::from(path), Options::default())?;
            database.compact_range(start.as_deref(), end.as_deref())?;
            let cleanup = database.cleanup_obsolete_sstables()?;
            for name in cleanup.removed {
                println!("removed obsolete SST: {name}");
            }
            for name in cleanup.deferred {
                eprintln!("deferred obsolete SST: {name}");
            }
            for name in cleanup.failed {
                eprintln!("obsolete SST cleanup failed: {name}");
            }
            database.close()
        }
        "stats" | "recovery-plan" => {
            let path = PathBuf::from(required(&mut arguments, "path")?);
            ensure_no_extra(arguments)?;
            let diagnostics = RecoveryPlan::inspect_diagnostics(path)?;
            print_recovery_plan(&diagnostics.plan);
            print_recovery_diagnostics(&diagnostics);
            if !diagnostics.plan.can_open_normally() {
                return Err(Error::corruption("recovery plan", "database has blockers"));
            }
            Ok(())
        }
        "gc" => {
            let path = PathBuf::from(required(&mut arguments, "path")?);
            let apply = match required(&mut arguments, "gc_mode")?.as_str() {
                "--dry-run" => false,
                "--apply" => true,
                _ => {
                    return Err(Error::invalid_argument(
                        "gc_mode",
                        "explicit --dry-run or --apply required",
                    ));
                }
            };
            ensure_no_extra(arguments)?;
            let database = Database::open(
                path,
                Options {
                    read_only: !apply,
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            let plan = database.gc_plan()?;
            print_group("eligible SST", &plan.eligible);
            print_group("deferred SST", &plan.deferred);
            print_group("still live SST", &plan.still_live);
            print_group("absent SST", &plan.absent);
            print_group("blocked SST", &plan.blocked);
            if apply {
                let report = database.cleanup_obsolete_sstables()?;
                print_group("removed SST", &report.removed);
                print_group("failed SST", &report.failed);
                database.close()?;
                if !report.failed.is_empty() {
                    return Err(Error::corruption(
                        "gc",
                        "some candidates were blocked or could not be removed",
                    ));
                }
            } else {
                println!("dry-run: no files removed");
                database.close()?;
            }
            Ok(())
        }
        "checkpoint" => {
            let path = PathBuf::from(required(&mut arguments, "path")?);
            ensure_no_extra(arguments)?;
            let database = Database::open(
                path,
                Options {
                    create_if_missing: false,
                    ..Options::default()
                },
            )?;
            let number = database.checkpoint_manifest()?;
            println!("MANIFEST checkpoint: {number}");
            database.close()
        }
        "inventory" => {
            let path = required(&mut arguments, "path")?;
            ensure_no_extra(arguments)?;
            let options = Options {
                read_only: true,
                ..Options::default()
            };
            let database = Database::open(PathBuf::from(path), options)?;
            print_inventory(&database.file_inventory()?);
            database.close()
        }
        "inspect" => {
            let subcommand = required(&mut arguments, "inspect_command")?;
            if subcommand != "recovery-plan" {
                return Err(Error::invalid_argument("inspect_command", usage()));
            }
            let path = required(&mut arguments, "path")?;
            ensure_no_extra(arguments)?;
            let diagnostics = RecoveryPlan::inspect_diagnostics(PathBuf::from(path))?;
            print_recovery_plan(&diagnostics.plan);
            print_recovery_diagnostics(&diagnostics);
            Ok(())
        }
        "verify" => {
            let path = required(&mut arguments, "path")?;
            let verify_options = match arguments.next().as_deref() {
                None => VerifyOptions::quick(),
                Some("--deep") => VerifyOptions::deep(),
                Some(_) => return Err(Error::invalid_argument("verify_mode", usage())),
            };
            ensure_no_extra(arguments)?;
            let options = Options {
                read_only: true,
                ..Options::default()
            };
            let database = Database::open(PathBuf::from(path), options)?;
            let report = database.verify(verify_options)?;
            println!("deep: {}", report.deep);
            println!("levels: {}", report.level_count);
            println!("live SSTables: {}", report.live_sstables);
            println!("entries checked: {}", report.entries_checked);
            println!(
                "oldest active snapshot: {:?}",
                report.oldest_active_snapshot
            );
            for warning in report.warnings {
                println!("warning: {warning}");
            }
            print_inventory(&report.inventory);
            database.close()
        }
        "help" | "--help" | "-h" => {
            println!("{}", usage());
            Ok(())
        }
        _ => Err(Error::invalid_argument("command", usage())),
    }
}

/// Read-only health check: отдельный RecoveryPlan lock освобождается до
/// открытия Database в read-only режиме. Никаких cleanup/migration/flush.
fn run_doctor(path: PathBuf, deep: bool) -> Result<()> {
    let diagnostics = RecoveryPlan::inspect_diagnostics(&path)?;
    let plan = &diagnostics.plan;
    println!("ForgeDB {}", env!("CARGO_PKG_VERSION"));
    println!("database: {}", path.display());
    println!("manifest: {}", plan.selected_manifest);
    println!("WAL replay files: {}", plan.replay_wals.len());
    println!("live SST: {}", plan.live_sstables.len());
    print_recovery_diagnostics(&diagnostics);
    for warning in &plan.warnings {
        eprintln!("warning: {warning}");
    }
    for blocker in &plan.blockers {
        eprintln!("blocker: {blocker}");
    }
    if !plan.can_open_normally() {
        return Err(Error::corruption(
            "doctor recovery plan",
            format!(
                "обнаружено {} blockers; исправления и удаление не выполнялись",
                plan.blockers.len()
            ),
        ));
    }
    let families = ColumnFamilies::open(
        &path,
        Options {
            read_only: true,
            create_if_missing: false,
            ..Options::default()
        },
    )?;
    let result = (|| -> Result<()> {
        let options = if deep {
            VerifyOptions::deep()
        } else {
            VerifyOptions::quick()
        };
        println!("verification: {}", if deep { "deep" } else { "quick" });
        for family in families.list()? {
            println!("family {}: {}", family.id.get(), family.name);
            let report = families.verify(family.id, options).map_err(|error| {
                eprintln!(
                    "blocker: family {} ({}): {error}",
                    family.id.get(),
                    family.name
                );
                error
            })?;
            println!("levels: {}", report.level_count);
            println!("live SSTables: {}", report.live_sstables);
            println!("entries checked: {}", report.entries_checked);
            for warning in &report.warnings {
                eprintln!(
                    "warning: family {} ({}): {warning}",
                    family.id.get(),
                    family.name
                );
            }
        }
        Ok(())
    })();
    // Закрываем группу даже при ошибке проверки дочерней family.
    let closing = families.close();
    result?;
    closing?;
    println!("status: OK");
    Ok(())
}

fn run_fql_once(mut arguments: impl Iterator<Item = String>) -> Result<()> {
    let path = required(&mut arguments, "path")?;
    let statement_text = required(&mut arguments, "statement")?;
    let (readonly, archive) = match arguments.next().as_deref() {
        None => (false, None),
        Some("--read-only") => (true, None),
        Some("--pitr") => (false, Some(required(&mut arguments, "archive")?)),
        Some(_) => return Err(Error::invalid_argument("fql_option", usage())),
    };
    ensure_no_extra(arguments)?;
    // Parse the entire statement before opening/creating the database.
    let statement = fql::parse(&statement_text)?
        .ok_or_else(|| Error::invalid_argument("fql", "пустой statement"))?;
    let database = pitr::open(path, readonly, archive)?;
    let mut session = fql::Session::new(database, readonly);
    let result = session.execute(statement, &mut io::stdout().lock());
    let closing = session.close();
    result.and(closing)
}

fn run_fql_shell(mut arguments: impl Iterator<Item = String>) -> Result<()> {
    let path = required(&mut arguments, "path")?;
    let mut archive = None;
    let mut readonly = false;
    let mut script: Option<PathBuf> = None;
    while let Some(option) = arguments.next() {
        match option.as_str() {
            "--read-only" if !readonly => readonly = true,
            "--pitr" if archive.is_none() => archive = Some(required(&mut arguments, "archive")?),
            "--file" if script.is_none() => {
                script = Some(PathBuf::from(required(&mut arguments, "script_file")?));
            }
            _ => return Err(Error::invalid_argument("shell_option", usage())),
        }
    }

    // Check script path before initializing an empty database.
    let file = if let Some(path) = script.as_ref() {
        Some(
            File::open(path)
                .map_err(|source| Error::io("open_fql_script", Some(path.clone()), source))?,
        )
    } else {
        None
    };

    let database = pitr::open(path, readonly, archive)?;
    let mut session = fql::Session::new(database, readonly);
    let result = if let Some(file) = file {
        execute_fql_script(BufReader::new(file), &mut session)
    } else {
        execute_fql_repl(&mut session)
    };
    // Close also performs rollback of a pending BEGIN on errors, EOF and EXIT.
    let closing = session.close();
    result.and(closing)
}

/// Читает не более 64 KiB на строку, дочитывая oversized statement до newline.
/// Содержимое oversized строки не сохраняется и не выполняется даже в REPL.
fn read_bounded_fql_line(reader: &mut impl BufRead, line: &mut String) -> Result<usize> {
    line.clear();
    let mut bytes = Vec::new();
    let mut total = 0_usize;
    let mut oversized = false;
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|source| Error::io("read_fql_input", None, source))?;
        if chunk.is_empty() {
            break;
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let length = newline.map_or(chunk.len(), |index| index + 1);
        total = total.saturating_add(length);
        if !oversized && bytes.len().saturating_add(length) <= fql::MAX_STATEMENT_BYTES {
            bytes.extend_from_slice(&chunk[..length]);
        } else {
            oversized = true;
        }
        reader.consume(length);
        if newline.is_some() {
            break;
        }
    }
    if oversized {
        return Err(Error::ResourceLimit {
            resource: "fql_statement_bytes",
            limit: u64::try_from(fql::MAX_STATEMENT_BYTES).unwrap_or(u64::MAX),
            observed: u64::try_from(total).unwrap_or(u64::MAX),
        });
    }
    *line = String::from_utf8(bytes)
        .map_err(|_| Error::invalid_argument("fql", "входная строка не UTF-8"))?;
    Ok(total)
}

fn execute_fql_script(mut reader: impl BufRead, session: &mut fql::Session) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut index = 0_usize;
    loop {
        index = index.saturating_add(1);
        let mut line = String::new();
        let result = (|| {
            if read_bounded_fql_line(&mut reader, &mut line)? == 0 {
                return Ok(fql::Flow::Exit);
            }
            if let Some(statement) = fql::parse(&line)? {
                session.execute(statement, &mut stdout)
            } else {
                Ok(fql::Flow::Continue)
            }
        })();
        match result {
            Ok(fql::Flow::Continue) => {}
            Ok(fql::Flow::Exit) => return Ok(()),
            Err(error) => {
                eprintln!("FQL: строка {index}: {error}");
                return Err(error);
            }
        }
    }
}

fn execute_fql_repl(session: &mut fql::Session) -> Result<()> {
    let interactive = io::stdin().is_terminal();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut stdout = io::stdout().lock();
    if interactive {
        eprintln!(
            "ForgeDB FQL v{}. HELP — список команд, EXIT — выход.",
            env!("CARGO_PKG_VERSION")
        );
    }
    loop {
        if interactive {
            write!(io::stderr(), "forgedb[{}]> ", session.active_name()?)
                .and_then(|()| io::stderr().flush())
                .map_err(|source| Error::io("write_fql_prompt", None, source))?;
        }
        let mut line = String::new();
        let read = read_bounded_fql_line(&mut input, &mut line);
        if matches!(&read, Ok(0)) {
            return Ok(());
        }
        let result = (|| {
            read?;
            if let Some(statement) = fql::parse(&line)? {
                session.execute(statement, &mut stdout)
            } else {
                Ok(fql::Flow::Continue)
            }
        })();
        match result {
            Ok(fql::Flow::Continue) => {
                stdout
                    .flush()
                    .map_err(|source| Error::io("flush_fql_stdout", None, source))?;
            }
            Ok(fql::Flow::Exit) => return Ok(()),
            Err(error) => {
                eprintln!("FQL: {error}");
                // In interactive mode a failed statement is NOT retried or committed.
                // Existing BEGIN remains active until explicit ROLLBACK/COMMIT.
            }
        }
    }
}

fn run_column_family_command(mut arguments: impl Iterator<Item = String>) -> Result<()> {
    let subcommand = required(&mut arguments, "cf_command")?;
    let path = required(&mut arguments, "path")?;
    let arguments: Vec<_> = arguments.collect();
    if matches!(subcommand.as_str(), "put" | "delete")
        && arguments
            .last()
            .is_some_and(|value| value == "--disable-wal")
    {
        // Only reject if this is an option, not the key/value itself.
        let expected = if subcommand == "put" { 4 } else { 3 };
        if arguments.len() == expected {
            parse_write_options(Some("--disable-wal"))?;
        }
    }
    let mut arguments = arguments.into_iter();
    let readonly = matches!(subcommand.as_str(), "list" | "get" | "scan");
    let options = Options {
        create_if_missing: !readonly,
        read_only: readonly,
        ..Options::default()
    };
    let families = ColumnFamilies::open(PathBuf::from(path), options)?;

    match subcommand.as_str() {
        "list" => {
            ensure_no_extra(arguments)?;
            for family in families.list()? {
                println!("{}\t{}", family.id.get(), family.name);
            }
        }
        "create" => {
            let name = required(&mut arguments, "name")?;
            ensure_no_extra(arguments)?;
            let id = families.create(&name)?;
            println!("{}", id.get());
        }
        "drop" => {
            let id = parse_column_family_id(&mut arguments)?;
            ensure_no_extra(arguments)?;
            families.drop_family(id)?;
        }
        "put" => {
            let id = parse_column_family_id(&mut arguments)?;
            let key = required(&mut arguments, "key")?;
            let value = required(&mut arguments, "value")?;
            let write_options = parse_write_options(arguments.next().as_deref())?;
            ensure_no_extra(arguments)?;
            families.put(id, key.as_bytes(), value.as_bytes(), write_options)?;
        }
        "delete" => {
            let id = parse_column_family_id(&mut arguments)?;
            let key = required(&mut arguments, "key")?;
            let write_options = parse_write_options(arguments.next().as_deref())?;
            ensure_no_extra(arguments)?;
            families.delete(id, key.as_bytes(), write_options)?;
        }
        "get" => {
            let id = parse_column_family_id(&mut arguments)?;
            let key = required(&mut arguments, "key")?;
            ensure_no_extra(arguments)?;
            if let Some(value) = families.get(id, key.as_bytes())? {
                write_bytes_line(&value)?;
            }
        }
        "scan" => {
            let id = parse_column_family_id(&mut arguments)?;
            let start = arguments.next().map(String::into_bytes);
            let end = arguments.next().map(String::into_bytes);
            ensure_no_extra(arguments)?;
            let iterator = match (start, end) {
                (None, None) => families.scan(id, .., ReadOptions::default())?,
                (Some(start), None) => families.scan(id, start.., ReadOptions::default())?,
                (None, Some(end)) => families.scan(id, ..end, ReadOptions::default())?,
                (Some(start), Some(end)) => {
                    families.scan(id, start..end, ReadOptions::default())?
                }
            };
            let mut stdout = std::io::stdout().lock();
            for row in iterator {
                let (key, value) = row?;
                stdout
                    .write_all(&key)
                    .and_then(|_| stdout.write_all(b"\t"))
                    .and_then(|_| stdout.write_all(&value))
                    .and_then(|_| stdout.write_all(b"\n"))
                    .map_err(|source| Error::io("write_stdout", None, source))?;
            }
        }
        _ => return Err(Error::invalid_argument("cf_command", usage())),
    }
    families.close()
}

fn parse_column_family_id(arguments: &mut impl Iterator<Item = String>) -> Result<ColumnFamilyId> {
    let raw = required(arguments, "column_family_id")?;
    let id = raw.parse::<u32>().map_err(|_| {
        Error::invalid_argument("column_family_id", "ожидается числовой ID из 'cf list'")
    })?;
    Ok(ColumnFamilyId::new(id))
}

fn run_transaction_command(arguments: impl Iterator<Item = String>) -> Result<()> {
    let mut arguments = arguments.peekable();
    let path = required(&mut arguments, "path")?;
    let database = Database::open(PathBuf::from(path), Options::default())?;
    let isolation = if arguments
        .peek()
        .is_some_and(|argument| argument == "--serializable")
    {
        let _ = arguments.next();
        forgedb::TransactionIsolation::Serializable
    } else {
        forgedb::TransactionIsolation::Snapshot
    };
    let mut transaction = database.begin_transaction_with_isolation(isolation)?;
    let mut write_options = WriteOptions::sync();

    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--sync" => write_options = WriteOptions::sync(),
            "--no-sync" => write_options = WriteOptions::no_sync(),
            "--put" => {
                let key = required(&mut arguments, "key")?;
                let value = required(&mut arguments, "value")?;
                transaction.put(key.as_bytes(), value.as_bytes())?;
            }
            "--delete" => {
                let key = required(&mut arguments, "key")?;
                transaction.delete(key.as_bytes())?;
            }
            "--get" => {
                let key = required(&mut arguments, "key")?;
                if let Some(value) = transaction.get(key.as_bytes())? {
                    write_bytes_line(&value)?;
                }
            }
            "--rollback" => {
                ensure_no_extra(arguments)?;
                transaction.rollback()?;
                return database.close();
            }
            "--disable-wal" => {
                return Err(Error::invalid_argument(
                    "durability",
                    "--disable-wal запрещён для transaction; используйте --sync или --no-sync",
                ));
            }
            _ => return Err(Error::invalid_argument("transaction_operation", usage())),
        }
    }

    transaction.commit(write_options)?;
    database.close()
}

fn required(arguments: &mut impl Iterator<Item = String>, field: &'static str) -> Result<String> {
    arguments
        .next()
        .ok_or_else(|| Error::invalid_argument(field, usage()))
}

fn parse_write_options(argument: Option<&str>) -> Result<WriteOptions> {
    match argument {
        None | Some("--sync") => Ok(WriteOptions::sync()),
        Some("--no-sync") => Ok(WriteOptions::no_sync()),
        Some("--disable-wal") => Err(Error::invalid_argument(
            "durability",
            "--disable-wal запрещён для одноразовых CLI-команд: используйте --sync или --no-sync",
        )),
        Some(_) => Err(Error::invalid_argument("durability", usage())),
    }
}

fn ensure_no_extra(mut arguments: impl Iterator<Item = String>) -> Result<()> {
    if arguments.next().is_some() {
        return Err(Error::invalid_argument("arguments", usage()));
    }
    Ok(())
}

fn exit_code_for_error(error: &Error) -> i32 {
    match error {
        Error::InvalidArgument { .. } | Error::ResourceLimit { .. } | Error::ReadOnly => 2,
        Error::UnsupportedFormat { .. } => 4,
        Error::Busy { .. } => 5,
        Error::Io { .. } => 6,
        Error::Corruption { .. } => 7,
        Error::Conflict { .. } => 9,
        Error::BackgroundFailure { .. } | Error::InternalInvariant { .. } => 12,
        Error::Closed => 1,
    }
}

fn write_bytes_line(bytes: &[u8]) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(bytes)
        .and_then(|_| stdout.write_all(b"\n"))
        .map_err(|source| Error::io("write_stdout", None, source))
}

fn print_recovery_diagnostics(report: &forgedb::RecoveryDiagnostics) {
    println!(
        "manifest bytes: {} valid: {} edits: {} trailing partial: {}",
        report.manifest_bytes,
        report.manifest_valid_bytes,
        report.manifest_edits,
        report.manifest_truncated_tail
    );
    for wal in &report.wals {
        println!(
            "WAL {} previous={} bytes={} valid={} frames={} operations={} first={:?} last={:?} trailing partial={}",
            wal.name,
            wal.previous,
            wal.physical_bytes,
            wal.valid_bytes,
            wal.frames,
            wal.operations,
            wal.first_sequence,
            wal.last_sequence,
            wal.truncated_tail
        );
    }
    println!("retirement records: {}", report.retirement_records);
}

fn print_recovery_plan(plan: &RecoveryPlan) {
    println!("database: {}", plan.database_path.display());
    println!("selected MANIFEST: {}", plan.selected_manifest);
    for value in &plan.replay_wals {
        println!("replay WAL: {value}");
    }
    print_group("live SST", &plan.live_sstables);
    print_group("obsolete", &plan.obsolete_files);
    print_group("orphan SST", &plan.orphan_files);
    print_group("temporary", &plan.temporary_files);
    print_group("backup artifact", &plan.backup_artifacts);
    print_group("user file", &plan.user_files);
    print_group("unknown", &plan.unknown_files);
    print_group("planned safe cleanup", &plan.planned_safe_cleanup);
    print_group("warning", &plan.warnings);
    print_group("blocker", &plan.blockers);
    println!("normal open possible: {}", plan.can_open_normally());
}

fn print_inventory(inventory: &FileInventory) {
    print_group("live metadata", &inventory.live_metadata);
    print_group("live WAL", &inventory.live_wal);
    print_group("live SST", &inventory.live_sst);
    print_group("obsolete", &inventory.obsolete);
    print_group("orphan SST", &inventory.orphan_sst);
    print_group("temporary", &inventory.temporary);
    print_group("backup artifact", &inventory.backup_artifacts);
    print_group("user file", &inventory.user_files);
    print_group("unknown", &inventory.unknown);
    print_group("blockers", &inventory.blockers);
}

fn print_group(name: &str, values: &[String]) {
    for value in values {
        println!("{name}: {value}");
    }
}

fn print_backup(report: &forgedb::IncrementalBackupReport) {
    println!(
        "generation={} families={} files={} bytes={} reused_files={} reused_bytes={} stored_bytes={}",
        report.generation,
        report.families,
        report.files,
        report.bytes,
        report.reused_files,
        report.reused_bytes,
        report.bytes - report.reused_bytes
    );
    print!("manifest_sha256=");
    for byte in report.manifest_sha256 {
        print!("{byte:02x}");
    }
    println!();
}

fn usage() -> String {
    [
        "Использование:",
        "  forgedb version",
        "  forgedb doctor <каталог> [--deep] [--json]",
        "  forgedb export <каталог> <new-archive.fdbk>",
        "  forgedb archive-verify <archive.fdbk>",
        "  forgedb restore <archive.fdbk> <new-каталог>",
        "  forgedb pitr-init <каталог> <новый-архив> [--segment-points N]",
        "  forgedb pitr-segments <архив>",
        "  forgedb pitr-prune <архив> --keep-segments K [--before-ms MS] [--expect-plan SHA256] [--apply]",
        "  forgedb pitr-info <архив>",
        "  forgedb pitr-log <архив> [после-точки] [число-записей]",
        "  forgedb pitr-restore <архив> <новый-каталог> (--latest|--point N|--time-ms MS|--sequence ID SEQ)",
        "  forgedb backup-create <каталог> <репозиторий> <поколение 1..128>",
        "  forgedb backup-list <репозиторий>",
        "  forgedb backup-verify <репозиторий> <поколение>",
        "  forgedb backup-restore <репозиторий> <поколение> <новый-каталог>",
        "  forgedb physical-checkpoint <каталог> <new-каталог> [max-bytes]",
        "  forgedb maintenance-all <каталог> <flush|compact|checkpoint-manifest>",
        "  forgedb delete-range <каталог> <start> <end-exclusive> <max-keys>",
        "  forgedb put <каталог> <ключ> <значение> [--sync|--no-sync|--pitr <архив>]",
        "  forgedb get <каталог> <ключ>",
        "  forgedb fql <каталог> \"<одна FQL команда>\" [--read-only|--pitr <архив>]",
        "  forgedb shell <каталог> [--read-only|--pitr <архив>] [--file <script.fql>]",
        "  forgedb cf list <каталог>",
        "  forgedb cf create <каталог> <имя>",
        "  forgedb cf drop <каталог> <id>",
        "  forgedb cf put <каталог> <id> <ключ> <значение> [--sync|--no-sync]",
        "  forgedb cf get <каталог> <id> <ключ>",
        "  forgedb cf delete <каталог> <id> <ключ> [--sync|--no-sync]",
        "  forgedb cf scan <каталог> <id> [start] [end-exclusive]",
        "  forgedb delete <каталог> <ключ> [--sync|--no-sync|--pitr <архив>]",
        "  forgedb transaction <каталог> [--serializable] [--sync|--no-sync] [--put <ключ> <значение>] [--delete <ключ>] [--get <ключ>] [--rollback] ...",
        "  forgedb scan <каталог> [start] [end-exclusive]",
        "  forgedb compact <каталог> [start] [end-exclusive]",
        "  forgedb inventory <каталог>",
        "  forgedb stats <каталог>",
        "  forgedb recovery-plan <каталог>",
        "  forgedb gc <каталог> --dry-run|--apply",
        "  forgedb checkpoint <каталог>",
        "  forgedb inspect recovery-plan <каталог>",
        "  forgedb verify <каталог> [--deep]",
        "",
        "CLI: doctor проверяет состояние read-only, без очистки/исправлений.",
        "FQL поддерживает binary literals, транзакции и отдельные Column Families.",
        "Transaction commit запрещает --disable-wal и использует optimistic snapshot isolation.",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_exit_code_is_stable() {
        let error = Error::Conflict {
            keys: vec![b"key".to_vec()],
        };
        assert_eq!(exit_code_for_error(&error), 9);
    }

    #[test]
    fn transaction_usage_is_documented() {
        assert!(usage().contains("forgedb transaction"));
        assert!(usage().contains("--disable-wal"));
    }
}
