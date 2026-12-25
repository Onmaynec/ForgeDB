//! Fenced, immutable storage for a single prepared participant batch.
//!
//! This is an opt-in building block for catalog transactions, not an ordinary
//! WAL generation. Only a catalog coordinator may decide whether to install
//! its contents. Ordinary V1 WAL replay rejects the file header before it
//! reads any participant bytes, including incomplete prepared tails.

use std::io::{Read, Write};
use std::path::Path;

use forgedb_core::{Error, Limits, Result, SequenceNumber, WriteBatch};
use forgedb_fs::{FileSystem, WritableFile};

use crate::codec::PREPARED_WAL_VERSION;
use crate::{
    CoordinatorParticipant, PREPARED_WAL_HEADER_SIZE, PreparedWalBatch, PreparedWalCodec,
    PreparedWalIdentity, WAL_FRAME_HEADER_SIZE, WAL_HEADER_SIZE, WalHeader, wal_file_name,
};

/// Write one prepared participant to a fresh numbered WAL V2 file. A file is
/// never reused, overwritten, truncated or appended to, even after an uncertain
/// I/O error. The caller must hold the catalog/family locks, reserve a unique
/// generation and durably establish the catalog format fence before calling.
/// This function does not publish MANIFEST, make a commit decision or expose
/// the batch to ordinary database reads.
pub fn create_prepared_wal<F: FileSystem>(
    fs: &F,
    directory: &Path,
    identity: PreparedWalIdentity,
    sequence_start: SequenceNumber,
    batch: &WriteBatch,
    limits: &Limits,
) -> Result<CoordinatorParticipant> {
    let frame = PreparedWalCodec::encode_frame(identity, sequence_start, batch, limits)?;
    let length = u32::try_from(frame.bytes.len()).map_err(|_| corrupt("frame length overflow"))?;
    let operations = u32::try_from(batch.len()).map_err(|_| corrupt("operation count overflow"))?;
    let sequence_end = sequence_start.inclusive_end(batch.len())?;
    let path = directory.join(wal_file_name(identity.wal_number));
    let header = WalHeader::new(identity.database_id, identity.wal_number)
        .encode_version(PREPARED_WAL_VERSION);

    let mut file = fs.create_new_writable(&path)?;
    // The complete version fence must be present before any payload bytes.
    // Even an interrupted header is rejected by ordinary WAL replay.
    file.write_all(&header)
        .map_err(|source| Error::io("write_prepared_wal_header", Some(path.clone()), source))?;
    file.write_all(&frame.bytes)
        .map_err(|source| Error::io("write_prepared_wal_frame", Some(path.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_prepared_wal", Some(path), source))?;
    drop(file);
    fs.sync_directory(directory)?;
    Ok(CoordinatorParticipant {
        family_id: identity.family_id,
        database_id: identity.database_id,
        wal_number: identity.wal_number,
        offset: WAL_HEADER_SIZE as u64,
        length,
        operations,
        sequence_start,
        sequence_end,
        digest: frame.digest,
    })
}

/// Read exactly the immutable participant file identified by the coordinator
/// manifest. Missing, truncated, oversized, mismatched and trailing data are
/// errors; never repair or truncate a committed participant on this path.
/// The caller still needs a validated durable COMMIT before installing it.
pub fn read_prepared_wal<F: FileSystem>(
    fs: &F,
    directory: &Path,
    transaction_id: [u8; 16],
    participant: &CoordinatorParticipant,
    limits: &Limits,
) -> Result<PreparedWalBatch> {
    limits.validate()?;
    participant.validate()?;
    if participant.offset != WAL_HEADER_SIZE as u64 {
        return Err(corrupt("invalid immutable participant offset"));
    }
    let overhead = PREPARED_WAL_HEADER_SIZE + WAL_FRAME_HEADER_SIZE;
    let length = participant.length as usize;
    let payload_length = length
        .checked_sub(overhead)
        .ok_or_else(|| corrupt("invalid participant length"))?;
    if payload_length > limits.max_batch_size {
        return Err(Error::ResourceLimit {
            resource: "prepared_wal_payload",
            limit: limits.max_batch_size as u64,
            observed: payload_length as u64,
        });
    }
    if participant.operations as usize > limits.max_batch_operations {
        return Err(Error::ResourceLimit {
            resource: "prepared_wal_operations",
            limit: limits.max_batch_operations as u64,
            observed: u64::from(participant.operations),
        });
    }

    let path = directory.join(wal_file_name(participant.wal_number));
    let expected_length = participant.offset + u64::from(participant.length);
    // Cheap bound before allocating the manifest-declared frame; read_exact
    // and an EOF check below still validate the actual opened handle.
    if fs.file_size(&path)? != expected_length {
        return Err(corrupt("participant file length mismatch"));
    }
    let mut reader = fs.open_sequential(&path)?;
    let mut header = [0; WAL_HEADER_SIZE];
    reader
        .read_exact(&mut header)
        .map_err(|source| Error::io("read_prepared_wal_header", Some(path.clone()), source))?;
    WalHeader::decode_version(
        &header,
        participant.database_id,
        participant.wal_number,
        PREPARED_WAL_VERSION,
    )?;
    let mut bytes = vec![0; length];
    reader
        .read_exact(&mut bytes)
        .map_err(|source| Error::io("read_prepared_wal_frame", Some(path.clone()), source))?;
    let mut trailing = [0; 1];
    if reader
        .read(&mut trailing)
        .map_err(|source| Error::io("read_prepared_wal_eof", Some(path), source))?
        != 0
    {
        return Err(corrupt("trailing participant data"));
    }
    participant.decode_prepared(transaction_id, &bytes, limits)
}

fn corrupt(reason: &'static str) -> Error {
    Error::corruption("prepared WAL file", reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{open_wal_numbered, replay_wal_numbered};
    use forgedb_core::{ColumnFamilyId, DatabaseId};
    use forgedb_fs::NativeFileSystem;
    use std::{fs, path::PathBuf};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Result<Self> {
            let path =
                std::env::temp_dir().join(format!("forgedb-prepared-wal-{}", DatabaseId::random()));
            NativeFileSystem.create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn committed_recovery_validates_every_participant_before_returning_any() -> Result<()> {
        use crate::{
            CoordinatorPayload, CoordinatorRecord, create_coordinator_journal,
            open_coordinator_journal,
        };
        use forgedb_core::Sha256;

        let dir = TestDir::new()?;
        let fs = NativeFileSystem;
        let limits = Limits::default();
        let catalog_id = DatabaseId::random();
        let transaction_id = [7; 16];
        let first = dir.0.join("first");
        let second = dir.0.join("second");
        fs.create_dir_all(&first)?;
        fs.create_dir_all(&second)?;
        let first_id = DatabaseId::random();
        let second_id = DatabaseId::random();
        let mut batch = WriteBatch::new();
        batch.put(b"key", b"value")?;
        let mut descriptors = Vec::new();
        for (family_id, database_id, directory) in [
            (ColumnFamilyId::DEFAULT, first_id, &first),
            (ColumnFamilyId::new(1), second_id, &second),
        ] {
            descriptors.push(create_prepared_wal(
                &fs,
                directory,
                PreparedWalIdentity {
                    transaction_id,
                    family_id,
                    database_id,
                    wal_number: 1,
                },
                SequenceNumber::FIRST,
                &batch,
                &limits,
            )?);
        }
        let record = CoordinatorRecord {
            catalog_id,
            index: 1,
            transaction_id,
            payload: CoordinatorPayload::Prepare(descriptors.clone()),
        };
        let path = dir.0.join("COORDINATOR");
        let mut journal = create_coordinator_journal(&fs, &path, catalog_id, 2, 4096)?;
        let mut resolutions = 0;
        assert!(
            journal
                .read_committed(&fs, transaction_id, &limits, |_| {
                    resolutions += 1;
                    Err(corrupt("must not resolve unknown transaction"))
                })
                .is_err()
        );
        journal.append(record.clone())?;
        assert!(
            journal
                .read_committed(&fs, transaction_id, &limits, |_| {
                    resolutions += 1;
                    Err(corrupt("must not resolve pending transaction"))
                })
                .is_err()
        );
        assert_eq!(resolutions, 0);
        journal.append(CoordinatorRecord {
            index: 2,
            payload: CoordinatorPayload::Commit(Sha256::digest(&record.encode(2)?)),
            ..record
        })?;
        drop(journal);
        let journal = open_coordinator_journal(&fs, &path, catalog_id, 2, 4096)?;
        let resolve = |family| match family {
            ColumnFamilyId::DEFAULT => Ok((first_id, first.clone())),
            id if id == ColumnFamilyId::new(1) => Ok((second_id, second.clone())),
            _ => Err(corrupt("unknown test family")),
        };
        let batches = journal.read_committed(&fs, transaction_id, &limits, resolve)?;
        assert_eq!(batches.len(), 2);
        for (batch_result, descriptor) in batches.iter().zip(&descriptors) {
            assert_eq!(batch_result.identity.database_id, descriptor.database_id);
            assert_eq!(batch_result.batch.batch.operations(), batch.operations());
        }

        // Every aggregate preflight failure occurs before even resolving a
        // directory; it cannot allocate a partial transaction's data.
        let small = Limits {
            max_batch_operations: 1,
            ..limits
        };
        assert!(matches!(
            journal.read_committed(&fs, transaction_id, &small, |_| {
                resolutions += 1;
                Err(corrupt("must not resolve oversized transaction"))
            }),
            Err(Error::ResourceLimit {
                resource: "coordinator_transaction_operations",
                ..
            })
        ));
        assert_eq!(resolutions, 0);
        assert!(
            journal
                .read_committed(&fs, transaction_id, &limits, |_| {
                    Ok((DatabaseId::random(), first.clone()))
                })
                .is_err()
        );

        // Losing or damaging the last participant must not return the
        // first participant for installation or repair the last one's file.
        let last = second.join(wal_file_name(1));
        let original =
            fs::read(&last).map_err(|e| Error::io("test_read", Some(last.clone()), e))?;
        fs.remove_file(&last)?;
        assert!(
            journal
                .read_committed(&fs, transaction_id, &limits, resolve)
                .is_err()
        );
        let mut damaged = original;
        let end = damaged.len() - 1;
        damaged[end] ^= 1;
        fs::write(&last, &damaged).map_err(|e| Error::io("test_write", Some(last.clone()), e))?;
        assert!(
            journal
                .read_committed(&fs, transaction_id, &limits, resolve)
                .is_err()
        );
        assert_eq!(
            fs::read(&last).map_err(|e| Error::io("test_read", Some(last), e))?,
            damaged
        );
        Ok(())
    }

    #[test]
    fn durable_participant_round_trips_but_v1_never_replays_or_repairs_it() -> Result<()> {
        let dir = TestDir::new()?;
        let fs = NativeFileSystem;
        let identity = PreparedWalIdentity {
            transaction_id: [1; 16],
            database_id: DatabaseId::random(),
            family_id: ColumnFamilyId::new(1),
            wal_number: 3,
        };
        let limits = Limits::default();
        let mut batch = WriteBatch::new();
        batch.put(b"k", b"v")?;
        batch.delete(b"old")?;
        let descriptor = create_prepared_wal(
            &fs,
            &dir.0,
            identity,
            SequenceNumber::FIRST,
            &batch,
            &limits,
        )?;
        let decoded =
            read_prepared_wal(&fs, &dir.0, identity.transaction_id, &descriptor, &limits)?;
        assert_eq!(decoded.identity, identity);
        assert_eq!(decoded.batch.batch.operations(), batch.operations());
        let path = dir.0.join(wal_file_name(identity.wal_number));
        let original =
            fs::read(&path).map_err(|e| Error::io("test_read", Some(path.clone()), e))?;
        assert!(
            create_prepared_wal(
                &fs,
                &dir.0,
                identity,
                SequenceNumber::FIRST,
                &batch,
                &limits
            )
            .is_err()
        );
        for cut in 0..=original.len() {
            fs::write(&path, &original[..cut])
                .map_err(|e| Error::io("test_write", Some(path.clone()), e))?;
            let mut callbacks = 0;
            assert!(
                replay_wal_numbered(
                    &fs,
                    &path,
                    identity.database_id,
                    identity.wal_number,
                    &limits,
                    |_| {
                        callbacks += 1;
                        Ok(())
                    }
                )
                .is_err()
            );
            assert!(
                open_wal_numbered(
                    &fs,
                    &dir.0,
                    identity.database_id,
                    identity.wal_number,
                    &limits,
                    |_| {
                        callbacks += 1;
                        Ok(())
                    }
                )
                .is_err()
            );
            assert_eq!(callbacks, 0);
            assert_eq!(fs.file_size(&path)?, cut as u64);
            if cut < original.len() {
                assert!(
                    read_prepared_wal(&fs, &dir.0, identity.transaction_id, &descriptor, &limits)
                        .is_err()
                );
            }
        }
        let wrong = CoordinatorParticipant {
            digest: [0; 32],
            ..descriptor
        };
        assert!(read_prepared_wal(&fs, &dir.0, identity.transaction_id, &wrong, &limits).is_err());
        let wrong = CoordinatorParticipant {
            offset: descriptor.offset + 1,
            ..descriptor
        };
        assert!(read_prepared_wal(&fs, &dir.0, identity.transaction_id, &wrong, &limits).is_err());
        let wrong = CoordinatorParticipant {
            length: u32::MAX,
            ..descriptor
        };
        assert!(matches!(
            read_prepared_wal(&fs, &dir.0, identity.transaction_id, &wrong, &limits),
            Err(Error::ResourceLimit { .. })
        ));
        let mut trailing = original;
        trailing.push(0);
        fs::write(&path, trailing).map_err(|e| Error::io("test_write", Some(path.clone()), e))?;
        assert!(
            read_prepared_wal(&fs, &dir.0, identity.transaction_id, &descriptor, &limits).is_err()
        );
        Ok(())
    }
}
