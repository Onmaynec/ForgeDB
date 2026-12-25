use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use forgedb_core::{DatabaseId, Error, Result};

use crate::{FileSystem, WritableFile};

/// Стабильное имя файла database identity.
pub const IDENTITY_FILE_NAME: &str = "IDENTITY";
const IDENTITY_PREFIX: &str = "FORGEDB-IDENTITY-V1\n";
const CATALOG_FENCE_PREFIX: &str = "FORGEDB-IDENTITY-V2\n";
const RANGE_PREFIX: &str = "FORGEDB-IDENTITY-V3\n";
const RANGE_CATALOG_PREFIX: &str = "FORGEDB-IDENTITY-V4\n";
const MAX_IDENTITY_BYTES: u64 = 256;

/// Complete feature identity for the storage engine. Legacy identity readers
/// deliberately reject every feature-bearing version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageIdentity {
    pub database: DatabaseId,
    pub catalog_transaction: Option<DatabaseId>,
    pub range_generation: Option<DatabaseId>,
}

/// Загружает существующий database identity или устанавливает новый случайный identity.
///
/// Caller обязан удерживать `LOCK` базы до вызова этой операции.
pub fn load_or_create_identity<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
) -> Result<DatabaseId> {
    filesystem.create_dir_all(directory)?;
    let path = directory.join(IDENTITY_FILE_NAME);
    match filesystem.open_sequential(&path) {
        Ok(reader) => read_identity_from_reader(reader),
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            create_identity(filesystem, directory, &path)
        }
        Err(error) => Err(error),
    }
}

/// Читает и полностью проверяет существующий файл identity.
pub fn read_identity<F: FileSystem>(filesystem: &F, directory: &Path) -> Result<DatabaseId> {
    let path = directory.join(IDENTITY_FILE_NAME);
    let reader = filesystem.open_sequential(&path)?;
    read_identity_from_reader(reader)
}

fn create_identity<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
    path: &Path,
) -> Result<DatabaseId> {
    let identity = DatabaseId::random();
    let contents = format!("{IDENTITY_PREFIX}{identity}\n");
    let temporary = directory.join(format!("IDENTITY-{identity}.tmp"));
    let mut file = filesystem.create_new_writable(&temporary)?;
    file.write_all(contents.as_bytes())
        .map_err(|source| Error::io("write_identity", Some(temporary.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_identity", Some(temporary.clone()), source))?;
    drop(file);
    // The caller owns LOCK. Only a complete synced IDENTITY is published.
    filesystem.rename_atomic(&temporary, path)?;
    filesystem.sync_directory(directory)?;
    Ok(identity)
}

/// Catalog-only identity inspection. The second value is the transaction
/// whose recovery must finish before the database can be opened ordinarily.
/// The caller must own the database LOCK; never use this to bypass recovery.
pub fn read_catalog_identity<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
) -> Result<(DatabaseId, Option<DatabaseId>)> {
    let identity = read_storage_identity(filesystem, directory)?;
    Ok((identity.database, identity.catalog_transaction))
}

/// Read an identity including feature fences. Call only under database LOCK.
pub fn read_storage_identity<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
) -> Result<StorageIdentity> {
    parse_identity(
        filesystem.open_sequential(&directory.join(IDENTITY_FILE_NAME))?,
        true,
    )
}

/// Atomically replace identity under LOCK with an exact compare-and-publish.
/// Feature activation is irreversible unless a separately verified migration
/// supplies a new database identity. Catalog fences preserve range generations.
pub fn replace_storage_identity<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
    expected: StorageIdentity,
    next: StorageIdentity,
) -> Result<()> {
    if read_storage_identity(filesystem, directory)? != expected
        || expected.database != next.database
        || expected.range_generation.is_some() && expected.range_generation != next.range_generation
    {
        return Err(Error::corruption(
            "storage identity",
            "identity or generation mismatch",
        ));
    }
    let identity = next.database;
    let contents = match (next.catalog_transaction, next.range_generation) {
        (None, None) => format!("{IDENTITY_PREFIX}{identity}\n"),
        (Some(transaction), None) => format!("{CATALOG_FENCE_PREFIX}{identity}\n{transaction}\n"),
        (None, Some(range)) => format!("{RANGE_PREFIX}{identity}\n{range}\n"),
        (Some(transaction), Some(range)) => {
            format!("{RANGE_CATALOG_PREFIX}{identity}\n{transaction}\n{range}\n")
        }
    };
    let temporary = directory.join(format!("IDENTITY-fence-{}.tmp", DatabaseId::random()));
    let mut file = filesystem.create_new_writable(&temporary)?;
    file.write_all(contents.as_bytes())
        .map_err(|source| Error::io("write_storage_identity", Some(temporary.clone()), source))?;
    file.sync_all()
        .map_err(|source| Error::io("sync_storage_identity", Some(temporary.clone()), source))?;
    drop(file);
    filesystem.rename_atomic(&temporary, &directory.join(IDENTITY_FILE_NAME))?;
    filesystem.sync_directory(directory)
}

/// Atomically change the temporary catalog fence, retaining any range feature.
pub fn replace_catalog_fence<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
    identity: DatabaseId,
    expected: Option<DatabaseId>,
    next: Option<DatabaseId>,
) -> Result<()> {
    let previous = read_storage_identity(filesystem, directory)?;
    if previous.database != identity || previous.catalog_transaction != expected {
        return Err(Error::corruption(
            "catalog fence",
            "identity or transaction mismatch",
        ));
    }
    replace_storage_identity(
        filesystem,
        directory,
        previous,
        StorageIdentity {
            catalog_transaction: next,
            ..previous
        },
    )
}

fn read_identity_from_reader<R: Read>(reader: R) -> Result<DatabaseId> {
    parse_identity(reader, false).map(|identity| identity.database)
}

fn parse_identity<R: Read>(reader: R, allow_features: bool) -> Result<StorageIdentity> {
    let mut bytes = Vec::new();
    let mut bounded = reader.take(MAX_IDENTITY_BYTES + 1);
    bounded
        .read_to_end(&mut bytes)
        .map_err(|source| Error::io("read_identity", None, source))?;
    if bytes.len() as u64 > MAX_IDENTITY_BYTES {
        return Err(Error::ResourceLimit {
            resource: "identity_file_size",
            limit: MAX_IDENTITY_BYTES,
            observed: bytes.len() as u64,
        });
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Error::corruption("database identity", "invalid UTF-8"))?;
    if let Some(identifier) = text
        .strip_prefix(IDENTITY_PREFIX)
        .and_then(|rest| rest.strip_suffix('\n'))
    {
        return Ok(StorageIdentity {
            database: DatabaseId::parse(identifier)?,
            catalog_transaction: None,
            range_generation: None,
        });
    }
    if allow_features {
        for (prefix, has_transaction, has_range) in [
            (CATALOG_FENCE_PREFIX, true, false),
            (RANGE_PREFIX, false, true),
            (RANGE_CATALOG_PREFIX, true, true),
        ] {
            if let Some(rest) = text
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix('\n'))
            {
                let mut fields = rest.split('\n');
                let mut next = || -> Result<DatabaseId> {
                    let value = DatabaseId::parse(fields.next().ok_or_else(|| {
                        Error::corruption("database identity", "missing feature field")
                    })?)?;
                    if *value.as_bytes() == [0; 16] {
                        return Err(Error::corruption(
                            "database identity",
                            "zero feature identity",
                        ));
                    }
                    Ok(value)
                };
                let database = next()?;
                let catalog_transaction = if has_transaction { Some(next()?) } else { None };
                let range_generation = if has_range { Some(next()?) } else { None };
                if fields.next().is_some() {
                    return Err(Error::corruption(
                        "database identity",
                        "extra feature field",
                    ));
                }
                return Ok(StorageIdentity {
                    database,
                    catalog_transaction,
                    range_generation,
                });
            }
        }
    }
    if text.starts_with("FORGEDB-IDENTITY-V") {
        return Err(Error::UnsupportedFormat {
            component: "database identity",
            found: parse_version(text).unwrap_or(u32::MAX),
            minimum_supported: 1,
            maximum_supported: 1,
        });
    }
    Err(Error::corruption(
        "database identity",
        "invalid header or newline",
    ))
}

fn parse_version(text: &str) -> Option<u32> {
    let tail = text.strip_prefix("FORGEDB-IDENTITY-V")?;
    let digits = tail.split_once('\n')?.0;
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::NativeFileSystem;

    use super::*;

    fn temporary_directory(name: &str) -> Result<PathBuf> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("forgedb-{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|source| Error::io("create_test_directory", Some(path.clone()), source))?;
        Ok(path)
    }

    #[test]
    fn identity_is_stable_across_loads() -> Result<()> {
        let directory = temporary_directory("identity")?;
        let filesystem = NativeFileSystem;
        let first = load_or_create_identity(&filesystem, &directory)?;
        let second = load_or_create_identity(&filesystem, &directory)?;
        assert_eq!(first, second);
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }

    #[test]
    fn future_identity_version_is_rejected() -> Result<()> {
        let directory = temporary_directory("identity-future")?;
        let path = directory.join(IDENTITY_FILE_NAME);
        fs::write(
            &path,
            b"FORGEDB-IDENTITY-V2\n00000000-0000-4000-8000-000000000000\n",
        )
        .map_err(|source| Error::io("write_test_identity", Some(path), source))?;
        assert!(matches!(
            read_identity(&NativeFileSystem, &directory),
            Err(Error::UnsupportedFormat { found: 2, .. })
        ));
        fs::remove_dir_all(&directory)
            .map_err(|source| Error::io("remove_test_directory", Some(directory), source))?;
        Ok(())
    }
}
