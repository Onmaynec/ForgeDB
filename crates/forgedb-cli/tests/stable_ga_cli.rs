use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use forgedb::{ColumnFamilies, ColumnFamilyId, Database, Options, WriteOptions};

fn root(name: &str) -> std::io::Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "forgedb-v100-cli-{name}-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir(&path)?;
    Ok(path)
}

fn cli(args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_forgedb"))
        .args(args)
        .output()
}

fn message(output: &Output) -> String {
    format!(
        "stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn as_text(path: &Path) -> &str {
    path.to_str().unwrap_or("")
}

#[test]
fn version_readonly_doctor_and_missing_get_never_create_database()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("doctor")?;
    let missing = root.join("nonexistent");
    let version = cli(&["version"])?;
    assert!(version.status.success(), "{}", message(&version));
    assert_eq!(
        version.stdout,
        format!("ForgeDB {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
    );

    let nonexistent_get = cli(&["get", as_text(&missing), "key"])?;
    assert!(!nonexistent_get.status.success());
    assert!(!missing.exists());

    let nonexistent_scan = cli(&["scan", as_text(&missing)])?;
    assert!(!nonexistent_scan.status.success());
    assert!(!missing.exists());

    let nonexistent_doctor = cli(&["doctor", as_text(&missing), "--deep"])?;
    assert!(!nonexistent_doctor.status.success());
    assert!(!missing.exists());

    let path = root.join("database");
    let database = Database::open(&path, Options::default())?;
    database.put(b"key", b"value", WriteOptions::sync())?;
    database.flush()?;
    database.close()?;
    drop(database);

    let before = fs::read_dir(&path)?
        .map(|entry| entry.map(|value| value.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    let doctor = cli(&["doctor", as_text(&path), "--deep"])?;
    assert!(doctor.status.success(), "{}", message(&doctor));
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("status: OK"));
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("verification: deep"));

    let after = fs::read_dir(&path)?
        .map(|entry| entry.map(|value| value.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(before, after);
    assert_eq!(cli(&["get", as_text(&path), "key"])?.stdout, b"value\n");

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn export_restore_roundtrip_all_families_binary_and_large_values()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("roundtrip")?;
    let source = root.join("source");
    let restored = root.join("restored");
    let output = root.join("copy.fdbk");

    let families = ColumnFamilies::open(&source, Options::default())?;
    let named = families.create("users")?;
    let numeric = families.create("123")?;
    let binary_key = b"\x00\xff\x0a".to_vec();
    let large = vec![0x73_u8; 128 * 1024];
    families.put(
        ColumnFamilyId::DEFAULT,
        &binary_key,
        &large,
        WriteOptions::sync(),
    )?;
    families.put(named, b"shared", b"alice", WriteOptions::sync())?;
    families.put(numeric, b"shared", b"number", WriteOptions::sync())?;
    families.put(named, b"removed", b"old", WriteOptions::sync())?;
    families.delete(named, b"removed", WriteOptions::sync())?;
    families.close()?;
    drop(families);

    let export = cli(&["export", as_text(&source), as_text(&output)])?;
    assert!(export.status.success(), "{}", message(&export));
    assert!(fs::metadata(&output)?.len() > 128 * 1024);
    let original = fs::read(&output)?;
    let checked = cli(&["archive-verify", as_text(&output)])?;
    assert!(checked.status.success(), "{}", message(&checked));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("entries: 3"));
    assert_eq!(fs::read(&output)?, original);
    let restore = cli(&["restore", as_text(&output), as_text(&restored)])?;
    assert!(restore.status.success(), "{}", message(&restore));

    let reopened = ColumnFamilies::open(
        &restored,
        Options {
            read_only: true,
            create_if_missing: false,
            ..Options::default()
        },
    )?;
    let names = reopened.list()?;
    assert_eq!(names.len(), 3);
    let users = names
        .iter()
        .find(|x| x.name == "users")
        .ok_or("users missing")?;
    let number = names
        .iter()
        .find(|x| x.name == "123")
        .ok_or("123 missing")?;
    assert_eq!(
        reopened.get(ColumnFamilyId::DEFAULT, &binary_key)?,
        Some(large)
    );
    assert_eq!(reopened.get(users.id, b"shared")?, Some(b"alice".to_vec()));
    assert_eq!(
        reopened.get(number.id, b"shared")?,
        Some(b"number".to_vec())
    );
    assert_eq!(reopened.get(users.id, b"removed")?, None);
    reopened.close()?;
    drop(reopened);

    let existing = cli(&["restore", as_text(&output), as_text(&restored)])?;
    assert!(!existing.status.success());
    let overwrite = cli(&["export", as_text(&source), as_text(&output)])?;
    assert!(!overwrite.status.success());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn restore_rejects_corruption_truncation_and_future_format_without_publishing()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("corruption")?;
    let source = root.join("source");
    let archive = root.join("valid.fdbk");
    let database = Database::open(&source, Options::default())?;
    database.put(b"hello", b"world", WriteOptions::sync())?;
    database.close()?;
    drop(database);
    assert!(
        cli(&["export", as_text(&source), as_text(&archive)])?
            .status
            .success()
    );
    let valid = fs::read(&archive)?;

    let corrupted = root.join("corrupted.fdbk");
    let mut modified = valid.clone();
    let index = modified.len() - 6;
    modified[index] ^= 1;
    fs::write(&corrupted, modified)?;
    let destination = root.join("invalid-restore");
    assert!(
        !cli(&["archive-verify", as_text(&corrupted)])?
            .status
            .success()
    );
    let wrong_checksum = cli(&["restore", as_text(&corrupted), as_text(&destination)])?;
    assert!(!wrong_checksum.status.success());
    assert!(!destination.exists());

    let truncated = root.join("truncated.fdbk");
    fs::write(&truncated, &valid[..valid.len() - 3])?;
    let target = root.join("truncated-restore");
    assert!(
        !cli(&["restore", as_text(&truncated), as_text(&target)])?
            .status
            .success()
    );
    assert!(!target.exists());

    let unknown_version = root.join("future.fdbk");
    let mut modified = valid.clone();
    modified[8..12].copy_from_slice(&2_u32.to_le_bytes());
    fs::write(&unknown_version, modified)?;
    let target = root.join("future-restore");
    let result = cli(&["restore", as_text(&unknown_version), as_text(&target)])?;
    assert_eq!(result.status.code(), Some(4));
    assert!(!target.exists());

    // A failed restore must not leak partial staging directories.
    for item in fs::read_dir(&root)? {
        let name = item?.file_name().to_string_lossy().to_string();
        assert!(!name.starts_with(".forgedb-restore-"), "leaked {name}");
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn archive_seeded_mutations_never_publish_partial_database()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("archive-mutations")?;
    let source = root.join("source");
    let archive = root.join("original.fdbk");
    let database = Database::open(&source, Options::default())?;
    database.put(b"alpha", b"value", WriteOptions::sync())?;
    database.put(b"beta", b"another", WriteOptions::sync())?;
    database.close()?;
    drop(database);
    let exported = cli(&["export", as_text(&source), as_text(&archive)])?;
    assert!(exported.status.success(), "{}", message(&exported));
    let bytes = fs::read(&archive)?;
    let mut seed = 0x2910_2026_u64;
    for n in 0..48 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let index = (seed % bytes.len() as u64) as usize;
        let mut mutated = bytes.clone();
        if n % 2 == 0 {
            mutated[index] ^= 1 << ((seed >> 32) % 8);
        } else {
            mutated.truncate(index);
        }
        let input = root.join(format!("mutated-{n}.fdbk"));
        let target = root.join(format!("restored-{n}"));
        fs::write(&input, mutated)?;
        let output = cli(&["restore", as_text(&input), as_text(&target)])?;
        assert!(
            !output.status.success(),
            "mutation {n}: {}",
            message(&output)
        );
        assert!(
            !target.exists(),
            "mutation {n} published a partial database"
        );
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn durable_gc_dry_run_apply_checkpoint_and_stats() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("durable-gc")?;
    let path = root.join("database");
    let database = Database::open(&path, Options::default())?;
    database.put(b"key", b"old", WriteOptions::sync())?;
    database.flush()?;
    let pinned = database.scan(.., forgedb::ReadOptions::default())?;
    database.put(b"key", b"new", WriteOptions::sync())?;
    database.flush()?;
    database.compact_range(None, None)?;
    let retired = database.gc_plan()?.deferred;
    assert!(!retired.is_empty());
    database.close()?;
    drop(pinned);
    drop(database);
    let sentinel = path.join("SST-999999.sst");
    fs::write(&sentinel, b"not a database-owned retired SST")?;
    for command in ["stats", "recovery-plan"] {
        let output = cli(&[command, as_text(&path)])?;
        assert!(output.status.success(), "{}", message(&output));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("manifest bytes:"));
        assert!(stdout.contains("retirement records:"));
        assert!(stdout.contains("normal open possible: true"));
        assert!(stdout.contains(&retired[0]));
    }
    let dry = cli(&["gc", as_text(&path), "--dry-run"])?;
    assert!(dry.status.success(), "{}", message(&dry));
    assert!(String::from_utf8_lossy(&dry.stdout).contains(&retired[0]));
    assert!(path.join(&retired[0]).exists());
    let applied = cli(&["gc", as_text(&path), "--apply"])?;
    assert!(applied.status.success(), "{}", message(&applied));
    assert!(!path.join(&retired[0]).exists());
    assert_eq!(fs::read(&sentinel)?, b"not a database-owned retired SST");
    let before = fs::read(path.join("CURRENT"))?;
    let checkpoint = cli(&["checkpoint", as_text(&path)])?;
    assert!(checkpoint.status.success(), "{}", message(&checkpoint));
    assert_ne!(fs::read(path.join("CURRENT"))?, before);
    let doctor = cli(&["doctor", as_text(&path), "--deep"])?;
    assert!(doctor.status.success(), "{}", message(&doctor));
    assert_eq!(cli(&["get", as_text(&path), "key"])?.stdout, b"new\n");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn doctor_checks_named_families_and_export_rejects_missing_registry()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = root("doctor-families")?;
    let path = dir.join("database");
    let families = ColumnFamilies::open(&path, Options::default())?;
    let id = families.create("users")?;
    families.put(id, b"key", b"value", WriteOptions::sync())?;
    families.close()?;
    drop(families);

    let checked = cli(&["doctor", as_text(&path), "--deep"])?;
    assert!(checked.status.success(), "{}", message(&checked));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("family 1: users"));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("status: OK"));
    let registry = path.join(".forgedb-column-families");
    fs::remove_file(registry.join("CF-0000000001/WAL-000001.log"))?;
    for args in [
        vec!["doctor", as_text(&path)],
        vec!["doctor", as_text(&path), "--deep"],
    ] {
        let output = cli(&args)?;
        assert!(!output.status.success(), "{}", message(&output));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("status: OK"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("users"));
    }
    fs::remove_file(registry.join("REGISTRY"))?;
    let archive = dir.join("incomplete.fdbk");
    let exported = cli(&["export", as_text(&path), as_text(&archive)])?;
    assert!(!exported.status.success(), "{}", message(&exported));
    assert!(!archive.exists());
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn one_shot_disable_wal_is_rejected_without_losing_existing_data()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("one-shot-disable-wal")?;
    let db = root.join("db");
    let db_path = as_text(&db);
    assert!(cli(&["put", db_path, "key", "persisted"])?.status.success());
    assert!(cli(&["cf", "create", db_path, "named"])?.status.success());
    assert!(
        cli(&["cf", "put", db_path, "1", "key", "named-value"])?
            .status
            .success()
    );
    for args in [
        vec!["put", db_path, "key", "unsafe", "--disable-wal"],
        vec!["delete", db_path, "key", "--disable-wal"],
        vec!["cf", "put", db_path, "1", "key", "unsafe", "--disable-wal"],
        vec!["cf", "delete", db_path, "1", "key", "--disable-wal"],
    ] {
        let result = cli(&args)?;
        assert_eq!(result.status.code(), Some(2), "{}", message(&result));
    }
    assert_eq!(cli(&["get", db_path, "key"])?.stdout, b"persisted\n");
    assert_eq!(
        cli(&["cf", "get", db_path, "1", "key"])?.stdout,
        b"named-value\n"
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn doctor_json_is_one_object_on_success_and_failure() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("doctor-json")?;
    let db = root.join("unicode-Ж");
    let path = as_text(&db);
    assert!(cli(&["put", path, "key", "value"])?.status.success());
    assert!(cli(&["cf", "create", path, "named"])?.status.success());
    let good = cli(&["doctor", path, "--deep", "--json"])?;
    assert!(good.status.success(), "{}", message(&good));
    let output = String::from_utf8(good.stdout)?;
    assert_eq!(output.lines().count(), 1);
    assert!(output.contains("\"status\":\"OK\""));
    assert!(output.contains("\"name\":\"named\""));
    assert!(output.contains("\"schema_version\":1"));
    let bad = cli(&["doctor", as_text(&root.join("missing")), "--json"])?;
    assert!(!bad.status.success());
    let output = String::from_utf8(bad.stdout)?;
    assert_eq!(output.lines().count(), 1);
    assert!(output.contains("\"status\":\"ERROR\""));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn physical_checkpoint_and_bounded_delete_cli() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("physical-checkpoint")?;
    let path = root.join("source");
    let target = root.join("checkpoint");
    for key in ["a", "b", "c"] {
        let out = cli(&["put", as_text(&path), key, "value"])?;
        assert!(out.status.success(), "{}", message(&out));
    }
    let out = cli(&["delete-range", as_text(&path), "a", "c", "1"])?;
    assert!(!out.status.success());
    assert_eq!(cli(&["get", as_text(&path), "a"])?.stdout, b"value\n");
    let out = cli(&["physical-checkpoint", as_text(&path), as_text(&target), "1"])?;
    assert!(!out.status.success() && !target.exists());
    let out = cli(&["physical-checkpoint", as_text(&path), as_text(&target)])?;
    assert!(out.status.success(), "{}", message(&out));
    let out = cli(&["delete-range", as_text(&path), "a", "c", "2"])?;
    assert!(out.status.success(), "{}", message(&out));
    assert!(cli(&["get", as_text(&path), "a"])?.stdout.is_empty());
    assert_eq!(cli(&["get", as_text(&target), "a"])?.stdout, b"value\n");
    let out = cli(&["physical-checkpoint", as_text(&path), as_text(&target)])?;
    assert!(!out.status.success());
    assert_eq!(cli(&["get", as_text(&target), "b"])?.stdout, b"value\n");
    fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn advanced_storage_cli_preserves_legacy_checkpoint_and_new_commands()
-> Result<(), Box<dyn std::error::Error>> {
    let root = root("advanced-storage")?;
    let source = root.join("source");
    let target = root.join("backup");
    for key in ["a", "b", "c"] {
        let put = cli(&["put", as_text(&source), key, "value"])?;
        assert!(put.status.success(), "{}", message(&put));
    }
    let maintenance = cli(&["maintenance-all", as_text(&source), "flush"])?;
    assert!(maintenance.status.success(), "{}", message(&maintenance));
    let legacy = cli(&["checkpoint", as_text(&source)])?;
    assert!(legacy.status.success(), "{}", message(&legacy));
    let checkpoint = cli(&["physical-checkpoint", as_text(&source), as_text(&target)])?;
    assert!(checkpoint.status.success(), "{}", message(&checkpoint));
    let rejected = cli(&["delete-range", as_text(&source), "a", "c", "1"])?;
    assert!(!rejected.status.success());
    assert_eq!(cli(&["get", as_text(&source), "a"])?.stdout, b"value\n");
    let deletion = cli(&["delete-range", as_text(&source), "a", "c", "2"])?;
    assert!(deletion.status.success(), "{}", message(&deletion));
    assert_eq!(deletion.stdout, b"deleted=2\n");
    assert!(cli(&["get", as_text(&source), "a"])?.stdout.is_empty());
    assert_eq!(cli(&["get", as_text(&source), "c"])?.stdout, b"value\n");
    assert_eq!(cli(&["get", as_text(&target), "a"])?.stdout, b"value\n");
    assert!(
        !cli(&["physical-checkpoint", as_text(&source), as_text(&target)])?
            .status
            .success()
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn backup_generation_cli_roundtrip_and_argument_checks() -> Result<(), Box<dyn std::error::Error>> {
    let root = root("incremental")?;
    let db = root.join("source");
    let repo = root.join("repository");
    let target = root.join("restored");
    let source = as_text(&db);
    let repository = as_text(&repo);
    let destination = as_text(&target);
    for args in [
        vec!["backup-create", source, repository, "1"],
        vec!["backup-verify", repository, "0"],
        vec!["backup-restore", repository, "invalid", destination],
        vec!["backup-list", repository, "extra"],
    ] {
        assert!(!cli(&args)?.status.success());
    }
    assert!(!db.exists() && !repo.exists() && !target.exists());
    for args in [
        vec!["put", source, "key", "first", "--sync"],
        vec!["compact", source],
        vec!["backup-create", source, repository, "1"],
        vec!["put", source, "key", "second", "--sync"],
        vec!["backup-create", source, repository, "2"],
        vec!["backup-verify", repository, "2"],
        vec!["backup-restore", repository, "2", destination],
    ] {
        let out = cli(&args)?;
        assert!(out.status.success(), "{}", message(&out));
    }
    let listed = cli(&["backup-list", repository])?;
    assert!(listed.status.success(), "{}", message(&listed));
    let listing = String::from_utf8(listed.stdout)?;
    assert!(listing.contains("generation=1") && listing.contains("generation=2"));
    assert!(listing.contains("reused_files=1"));
    assert_eq!(listing.matches("manifest_sha256=").count(), 2);
    assert!(
        !cli(&["backup-restore", repository, "1", destination])?
            .status
            .success()
    );
    assert_eq!(cli(&["get", destination, "key"])?.stdout, b"second\n");
    fs::rename(repo.join("GEN-000001"), repo.join("moved"))?;
    assert!(!cli(&["backup-list", repository])?.status.success());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn pitr_shell_transaction_is_one_point_and_invalid_targets_never_publish()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = root("pitr")?;
    let source = dir.join("db");
    let history = dir.join("history");
    let target = dir.join("copy");
    let script = dir.join("update.fql");
    fs::write(&script, "BEGIN\nPUT name alice\nPUT color green\nCOMMIT\n")?;
    let (db, archive, dest) = (as_text(&source), as_text(&history), as_text(&target));
    for args in [
        vec!["put", db, "name", "old", "--sync"],
        vec!["pitr-init", db, archive],
        vec!["shell", db, "--file", as_text(&script), "--pitr", archive],
        vec!["put", db, "name", "secret", "--pitr", archive],
        vec!["fql", db, "PUT color blue", "--pitr", archive],
        vec!["delete", db, "name", "--pitr", archive],
    ] {
        let out = cli(&args)?;
        assert!(out.status.success(), "{}", message(&out));
    }
    for args in [
        vec!["pitr-restore", archive, dest, "--sequence", "0", "2"],
        vec!["pitr-restore", archive, dest, "--latest", "--point", "1"],
        vec!["pitr-restore", archive, dest, "--time-ms", "-1"],
        vec!["pitr-log", archive, "0", "0"],
        vec!["put", db, "bad", "value", "--pitr", archive, "--no-sync"],
        vec!["shell", db, "--pitr", archive, "--read-only"],
    ] {
        assert!(!cli(&args)?.status.success(), "{args:?}");
        assert!(!target.exists());
    }
    let info = cli(&["pitr-info", archive])?;
    assert!(info.status.success() && info.stdout.starts_with(b"point=4 "));
    let log = cli(&["pitr-log", archive, "0", "2"])?;
    let listing = std::str::from_utf8(&log.stdout)?;
    assert!(log.status.success() && listing.starts_with("point=1 "));
    assert_eq!(listing.lines().count(), 2);
    assert!(listing.contains("first_sequence=2 last_sequence=3"));
    assert!(!listing.contains("secret"));
    let out = cli(&["pitr-restore", archive, dest, "--point", "1"])?;
    assert!(out.status.success(), "{}", message(&out));
    assert!(
        !cli(&["pitr-restore", archive, dest, "--latest"])?
            .status
            .success()
    );
    assert_eq!(cli(&["get", dest, "name"])?.stdout, b"alice\n");
    assert_eq!(cli(&["get", dest, "color"])?.stdout, b"green\n");
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn segmented_pitr_cli_defaults_to_preview_and_rejects_bad_flags_before_removal()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = root("rotate")?;
    let source = dir.join("db");
    let history = dir.join("h");
    let dest = dir.join("copy");
    let (db, h, copy) = (as_text(&source), as_text(&history), as_text(&dest));
    assert!(
        cli(&["put", db, "order", "new", "--sync"])?
            .status
            .success()
    );
    assert!(
        !cli(&["pitr-init", db, h, "--segment-points", "0"])?
            .status
            .success()
    );
    assert!(!history.exists());
    assert!(
        cli(&["pitr-init", db, h, "--segment-points", "1"])?
            .status
            .success()
    );
    for value in ["paid", "shipped", "lost"] {
        assert!(
            cli(&["put", db, "order", value, "--pitr", h])?
                .status
                .success()
        );
    }
    let head = fs::read(history.join("HEAD"))?;
    let preview = cli(&["pitr-prune", h, "--keep-segments", "1"])?;
    assert!(preview.status.success() && preview.stdout.starts_with(b"mode=dry-run "));
    assert!(message(&preview).contains("remove_segments=2"));
    for flags in [
        vec!["--apply"],
        vec!["--keep-segments", "1", "--apply", "--expect-plan", "bad"],
        vec!["--keep-segments", "0", "--apply"],
        vec!["--apply", "--keep-segments", "1", "--apply"],
        vec!["--keep-segments", "1", "--apply", "--before-ms", "bad"],
        vec!["--keep-segments", "1", "--apply", "--typo"],
    ] {
        let mut cmd = vec!["pitr-prune", h];
        cmd.extend(flags);
        assert!(!cli(&cmd)?.status.success());
    }
    assert_eq!(fs::read(history.join("HEAD"))?, head);
    assert!(
        cli(&[
            "pitr-prune",
            h,
            "--keep-segments",
            "1",
            "--before-ms",
            "0",
            "--apply"
        ])?
        .status
        .success()
    );
    assert_eq!(fs::read(history.join("HEAD"))?, head);
    assert!(
        cli(&["pitr-prune", h, "--keep-segments", "1", "--apply"])?
            .status
            .success()
    );
    assert!(
        cli(&["pitr-segments", h])?
            .stdout
            .starts_with(b"base_point=2 segment_points=1 segments=1")
    );
    assert!(
        !cli(&["pitr-restore", h, copy, "--point", "1"])?
            .status
            .success()
    );
    assert!(!dest.exists());
    assert!(
        cli(&["pitr-restore", h, copy, "--point", "2"])?
            .status
            .success()
    );
    assert_eq!(cli(&["get", copy, "order"])?.stdout, b"shipped\n");
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn pitr_prune_cli_rejects_stale_preview_and_accepts_fresh_fingerprint()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = root("pitr-stale-preview")?;
    let source = dir.join("db");
    let history = dir.join("history");
    let copy = dir.join("copy");
    let (db, archive, dest) = (as_text(&source), as_text(&history), as_text(&copy));

    assert!(cli(&["put", db, "key", "base", "--sync"])?.status.success());
    assert!(
        cli(&["pitr-init", db, archive, "--segment-points", "1"])?
            .status
            .success()
    );
    for value in ["one", "two", "three"] {
        let out = cli(&["put", db, "key", value, "--pitr", archive])?;
        assert!(out.status.success(), "{}", message(&out));
    }

    let preview = cli(&["pitr-prune", archive, "--keep-segments", "1"])?;
    assert!(preview.status.success(), "{}", message(&preview));
    let preview_text = std::str::from_utf8(&preview.stdout)?;
    let stale_fingerprint = preview_text
        .split_whitespace()
        .find_map(|field| field.strip_prefix("plan="))
        .ok_or("preview did not print a plan fingerprint")?
        .to_owned();

    // A committed batch changes HEAD after the preview. The old fingerprint
    // must be rejected before prune can publish a new base or remove segments.
    let append = cli(&["put", db, "key", "four", "--pitr", archive])?;
    assert!(append.status.success(), "{}", message(&append));
    let head_after_append = fs::read(history.join("HEAD"))?;
    let stale = cli(&[
        "pitr-prune",
        archive,
        "--keep-segments",
        "1",
        "--apply",
        "--expect-plan",
        &stale_fingerprint,
    ])?;
    assert!(!stale.status.success());
    assert_eq!(fs::read(history.join("HEAD"))?, head_after_append);

    let fresh_preview = cli(&["pitr-prune", archive, "--keep-segments", "1"])?;
    assert!(
        fresh_preview.status.success(),
        "{}",
        message(&fresh_preview)
    );
    let fresh_text = std::str::from_utf8(&fresh_preview.stdout)?;
    let fresh_fingerprint = fresh_text
        .split_whitespace()
        .find_map(|field| field.strip_prefix("plan="))
        .ok_or("fresh preview did not print a plan fingerprint")?
        .to_owned();
    assert_ne!(fresh_fingerprint, stale_fingerprint);

    let applied = cli(&[
        "pitr-prune",
        archive,
        "--keep-segments",
        "1",
        "--apply",
        "--expect-plan",
        &fresh_fingerprint,
    ])?;
    assert!(applied.status.success(), "{}", message(&applied));
    assert!(
        cli(&["pitr-segments", archive])?
            .stdout
            .starts_with(b"base_point=3 segment_points=1 segments=1")
    );

    for (point, expected) in [(3, b"three".as_slice()), (4, b"four".as_slice())] {
        let restored = dir.join(format!("copy-{point}"));
        let restored_path = as_text(&restored);
        let point_arg = point.to_string();
        let out = cli(&[
            "pitr-restore",
            archive,
            restored_path,
            "--point",
            &point_arg,
        ])?;
        assert!(out.status.success(), "{}", message(&out));
        assert_eq!(cli(&["get", restored_path, "key"])?.stdout, expected);
    }

    fs::remove_dir_all(dir)?;
    Ok(())
}
