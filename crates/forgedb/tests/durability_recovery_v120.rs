use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use forgedb::{
    Database, DatabaseId, Error, Options, ReadOptions, RecoveryPlan, Result, SequenceNumber,
    VerifyOptions, WriteBatch, WriteOptions,
};
use forgedb_wal::WalCodec;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("forgedb-recovery-{}", DatabaseId::random()));
        fs::create_dir(&path)
            .map_err(|source| Error::io("test_directory", Some(path.clone()), source))?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|source| Error::io("test_read", Some(path.to_path_buf()), source))
}
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)
        .map_err(|source| Error::io("test_write", Some(path.to_path_buf()), source))
}
fn remove(path: &Path) -> Result<()> {
    fs::remove_file(path)
        .map_err(|source| Error::io("test_remove", Some(path.to_path_buf()), source))
}
fn options() -> Options {
    Options {
        l0_compaction_trigger: 8,
        l0_slowdown_trigger: 9,
        l0_stop_trigger: 16,
        ..Options::default()
    }
}
fn readonly() -> Options {
    Options {
        read_only: true,
        create_if_missing: false,
        ..options()
    }
}

#[test]
fn missing_current_or_identity_never_reinitializes_existing_storage() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"durable", b"value", WriteOptions::sync())?;
    db.flush()?;
    db.close()?;
    drop(db);
    let current = dir.0.join("CURRENT");
    let original = read(&current)?;
    remove(&current)?;
    assert!(matches!(
        Database::open(&dir.0, options()),
        Err(Error::Corruption { .. })
    ));
    assert!(!current.exists());
    write(&current, &original)?;

    let identity = dir.0.join("IDENTITY");
    let original = read(&identity)?;
    remove(&identity)?;
    assert!(matches!(
        Database::open(&dir.0, options()),
        Err(Error::Corruption { .. })
    ));
    assert!(!identity.exists());
    write(&identity, &original)?;
    let db = Database::open(&dir.0, readonly())?;
    assert_eq!(db.get(b"durable")?, Some(b"value".to_vec()));
    db.close()
}

#[test]
fn overlapping_wal_sequences_are_corruption_even_with_valid_frame_crc() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"first", b"original", WriteOptions::sync())?;
    db.flush()?;
    db.close()?;
    let diagnostics = RecoveryPlan::inspect_diagnostics(&dir.0)?;
    let current = dir.0.join(&diagnostics.wals[0].name);
    let mut bytes = read(&current)?;
    let mut batch = WriteBatch::new();
    batch.put(b"first", b"replayed-overlap")?;
    bytes.extend_from_slice(&WalCodec::encode_frame(
        SequenceNumber::FIRST,
        &batch,
        &options().limits()?,
    )?);
    write(&current, &bytes)?;
    assert!(matches!(
        RecoveryPlan::inspect(&dir.0),
        Err(Error::Corruption { .. })
    ));
    assert!(matches!(
        Database::open(&dir.0, readonly()),
        Err(Error::Corruption { .. })
    ));
    assert!(matches!(
        Database::open(&dir.0, options()),
        Err(Error::Corruption { .. })
    ));
    assert_eq!(read(&current)?, bytes);
    Ok(())
}

#[test]
fn retired_gc_restarts_without_removing_user_or_substituted_file() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"key", b"old", WriteOptions::sync())?;
    db.flush()?;
    let iterator = db.scan(.., ReadOptions::default())?;
    db.put(b"key", b"new", WriteOptions::sync())?;
    db.flush()?;
    db.compact_range(None, None)?;
    let plan = db.gc_plan()?;
    assert!(!plan.deferred.is_empty());
    let name = plan.deferred[0].clone();
    db.close()?;
    drop(iterator);
    drop(db);

    let orphan = dir.0.join("SST-999999.sst");
    let user = dir.0.join("user.bin");
    write(&orphan, b"user orphan")?;
    write(&user, b"user data")?;
    let db = Database::open(&dir.0, readonly())?;
    let eligible = db.gc_plan()?.eligible;
    assert!(eligible.contains(&name));
    assert!(matches!(
        db.cleanup_obsolete_sstables(),
        Err(Error::ReadOnly)
    ));
    db.close()?;
    let path = dir.0.join(&name);
    let mut bytes = read(&path)?;
    bytes[0] ^= 0x80;
    write(&path, &bytes)?;
    let db = Database::open(&dir.0, options())?;
    assert!(!db.gc_plan()?.blocked.is_empty());
    assert!(!db.cleanup_obsolete_sstables()?.failed.is_empty());
    assert_eq!(read(&path)?, bytes);
    assert_eq!(read(&orphan)?, b"user orphan");
    assert_eq!(read(&user)?, b"user data");
    assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
    db.close()
}

#[test]
fn checkpoint_reduces_manifest_to_one_snapshot_and_preserves_wal_and_snapshots() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"key", b"old", WriteOptions::sync())?;
    db.flush()?;
    let snapshot = db.snapshot()?;
    db.put(b"key", b"new", WriteOptions::sync())?;
    let number = db.checkpoint_manifest()?;
    assert_eq!(
        db.get_with_options(b"key", ReadOptions::from_snapshot(&snapshot))?,
        Some(b"old".to_vec())
    );
    db.close()?;
    let diag = RecoveryPlan::inspect_diagnostics(&dir.0)?;
    assert_eq!(
        diag.plan.selected_manifest,
        forgedb_manifest::manifest_file_name(number)
    );
    assert_eq!(diag.manifest_edits, 1);
    assert_eq!(diag.wals.len(), 1);
    assert_eq!(diag.wals[0].frames, 1);
    let db = Database::open(&dir.0, readonly())?;
    assert_eq!(db.get(b"key")?, Some(b"new".to_vec()));
    assert!(matches!(db.checkpoint_manifest(), Err(Error::ReadOnly)));
    db.close()?;
    let db = Database::open(&dir.0, options())?;
    assert!(db.checkpoint_manifest()? > number);
    db.flush()?;
    db.close()
}

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

#[test]
fn seeded_recovery_model_matches_every_confirmed_batch_after_reopen() -> Result<()> {
    for mut seed in [0x5eed_u64, 42, 0xdeadbeef] {
        let dir = Directory::new()?;
        let mut expected = BTreeMap::<Vec<u8>, Vec<u8>>::new();
        let mut db = Database::open(&dir.0, options())?;
        for i in 0..120_u64 {
            let key = vec![(next(&mut seed) % 19) as u8];
            let mut batch = WriteBatch::new();
            if next(&mut seed).is_multiple_of(4) {
                batch.delete(&key)?;
                expected.remove(&key);
            } else {
                let value = i.to_le_bytes().to_vec();
                batch.put(&key, &value)?;
                expected.insert(key, value);
            }
            let second = vec![255, (next(&mut seed) % 13) as u8];
            batch.put(&second, i.to_be_bytes())?;
            expected.insert(second, i.to_be_bytes().to_vec());
            db.write(batch, WriteOptions::sync())?;
            match next(&mut seed) % 7 {
                0 => db.flush()?,
                1 => {
                    db.checkpoint_manifest()?;
                }
                2 => db.compact_range(None, None)?,
                3 => {
                    drop(db); // no close/fsync of unneeded writes
                    db = Database::open(&dir.0, options())?;
                    assert_eq!(
                        db.scan(.., ReadOptions::default())?
                            .collect::<Result<BTreeMap<_, _>>>()?,
                        expected
                    );
                }
                _ => {}
            }
        }
        db.close()?;
        let db = Database::open(&dir.0, readonly())?;
        assert_eq!(
            db.scan(.., ReadOptions::default())?
                .collect::<Result<BTreeMap<_, _>>>()?,
            expected
        );
        db.verify(VerifyOptions::deep())?;
        db.close()?;
    }
    Ok(())
}

#[test]
fn seeded_parser_mutations_reject_invalid_complete_bytes_and_allow_only_recognized_tails()
-> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"sst", b"stored", WriteOptions::sync())?;
    db.flush()?;
    db.put(b"wal", b"stored", WriteOptions::sync())?;
    db.close()?;
    let diagnostics = RecoveryPlan::inspect_diagnostics(&dir.0)?;
    let manifest = dir.0.join(diagnostics.plan.selected_manifest);
    let wal = dir.0.join(&diagnostics.wals[0].name);
    let sst = dir.0.join(&diagnostics.plan.live_sstables[0]);
    let mut seed = 0xf022;
    for path in [&manifest, &wal, &sst] {
        let original = read(path)?;
        for n in 0..32 {
            let mut mutated = original.clone();
            let offset = (next(&mut seed) as usize) % mutated.len();
            if n % 2 == 0 {
                mutated[offset] ^= 1 << (next(&mut seed) % 8);
            } else {
                mutated.truncate(offset);
            }
            write(path, &mutated)?;
            if let Ok(db) = Database::open(&dir.0, readonly()) {
                // Deep validation is mandatory before accepting any SST bytes.
                if db.verify(VerifyOptions::deep()).is_ok() {
                    assert_eq!(db.get(b"sst")?, Some(b"stored".to_vec()));
                    // A physical tail may lose the final WAL frame, but never change its value.
                    let value = db.get(b"wal")?;
                    assert!(value.is_none() || value == Some(b"stored".to_vec()));
                }
                db.close()?;
            }
            assert_eq!(
                read(path)?,
                mutated,
                "read-only parser must not repair bytes"
            );
            write(path, &original)?;
        }
    }
    let db = Database::open(&dir.0, readonly())?;
    db.verify(VerifyOptions::deep())?;
    db.close()
}

#[test]
fn corrupt_retirement_metadata_blocks_open_without_deletion() -> Result<()> {
    let dir = Directory::new()?;
    let db = Database::open(&dir.0, options())?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    db.close()?;
    let journal = dir.0.join(".forgedb-retired");
    write(&journal, b"corrupt")?;
    assert!(matches!(
        Database::open(&dir.0, readonly()),
        Err(Error::Corruption { .. })
    ));
    assert!(matches!(
        RecoveryPlan::inspect(&dir.0),
        Err(Error::Corruption { .. })
    ));
    assert_eq!(read(&journal)?, b"corrupt");
    remove(&journal)?;
    let db = Database::open(&dir.0, readonly())?;
    assert_eq!(db.get(b"key")?, Some(b"value".to_vec()));
    db.close()
}
