use super::*;
use crate::{TableMeta, ValueType, entry_cursor::EntryCursor, sst_entry_cursor::SstEntryCursor};

impl StreamingDatabase {
    /// Импорт отдельной неизменяемой SST с уникальными отсортированными Put.
    /// Первым проходом проверяется вся таблица, включая порядок, CRC и метаданные.
    /// Второй проход назначает локальные sequence через обычный WAL. Атомарен
    /// только отдельный пакет. Источник должен оставаться неизменным до возврата.
    pub fn import_sorted_sst(
        &self,
        directory: impl AsRef<Path>,
        source: DatabaseId,
        metadata: &TableMeta,
        options: WriteOptions,
    ) -> Result<usize> {
        self.inner.ensure_open()?;
        if self.inner.options.read_only {
            return Err(Error::ReadOnly);
        }
        if options.durability() == Durability::DisableWal {
            return Err(Error::invalid_argument(
                "durability",
                "для импорта нужен WAL",
            ));
        }
        let limits = self.inner.options.limits()?;
        metadata.validate(&limits)?;
        let path = directory.as_ref().join(sst_file_name(metadata.file_number));
        let open = || {
            SstEntryCursor::open_managed(
                &path,
                source,
                metadata,
                &limits,
                self.inner.options.max_compaction_bytes,
                true,
                &self.inner.filesystem,
                false,
                true,
                (None, None),
            )
        };
        let validate = |cursor: &mut SstEntryCursor, previous: &mut Vec<u8>| -> Result<()> {
            let Some(entry) = cursor.current() else {
                return Ok(());
            };
            let key = entry.internal_key.user_key();
            if entry.internal_key.value_type() != ValueType::Value
                || (!previous.is_empty() && key <= previous.as_slice())
            {
                return Err(Error::invalid_argument(
                    "source_sst",
                    "требуются строго возрастающие уникальные ключи без tombstones",
                ));
            }
            previous.clear();
            previous.extend_from_slice(key);
            Ok(())
        };
        let mut previous = Vec::new();
        {
            let mut cursor = open()?;
            while cursor.current().is_some() {
                validate(&mut cursor, &mut previous)?;
                cursor.advance()?;
            }
        }
        previous.clear();
        let mut cursor = open()?;
        let rows = std::iter::from_fn(|| {
            cursor.current()?;
            Some((|| {
                validate(&mut cursor, &mut previous)?;
                let entry = cursor
                    .current_mut()
                    .ok_or_else(|| Error::InternalInvariant {
                        invariant: "I-IMPORT-CURSOR",
                        reason: "нет текущей записи".into(),
                    })?;
                let row = (
                    entry.internal_key.user_key().to_vec(),
                    std::mem::take(&mut entry.value),
                );
                cursor.advance()?;
                Ok(row)
            })())
        });
        self.ingest(rows, options, WriteBatch::put_owned)
    }
}
