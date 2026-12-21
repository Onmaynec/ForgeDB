use super::*;

impl StorageEngine {
    /// Записывает или заменяет значение одного ключа.
    #[cfg(test)]
    pub fn put(
        &self,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
        write_options: WriteOptions,
    ) -> Result<()> {
        let mut batch = WriteBatch::with_limits(self.options.limits()?);
        batch.put(key, value)?;
        self.write(batch, write_options)
    }

    /// Добавляет MVCC tombstone.
    #[cfg(test)]
    pub fn delete(&self, key: impl AsRef<[u8]>, write_options: WriteOptions) -> Result<()> {
        let mut batch = WriteBatch::with_limits(self.options.limits()?);
        batch.delete(key)?;
        self.write(batch, write_options)
    }

    /// Применяет WriteBatch атомарно после выбранной WAL durability boundary.
    #[cfg(test)]
    pub fn write(&self, batch: WriteBatch, write_options: WriteOptions) -> Result<()> {
        self.write_ref(&batch, write_options)
    }

    /// Borrowed batch path lets the public wrapper flush and retry without cloning a large batch.
    pub(super) fn write_ref(&self, batch: &WriteBatch, write_options: WriteOptions) -> Result<()> {
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let limits = self.options.limits()?;
        batch.validate_against(&limits)?;
        if batch.is_empty() {
            return Err(Error::invalid_argument(
                "batch",
                "batch не должен быть пустым",
            ));
        }

        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.pitr.is_some() && write_options.durability() != Durability::Sync {
            return Err(Error::invalid_argument(
                "durability",
                "PITR требует WriteOptions::sync()",
            ));
        }
        let sequence_start = state.next_sequence;
        let sequence_end = sequence_start.inclusive_end(batch.len())?;
        let next_sequence = sequence_end.checked_next()?;
        let prepared =
            state
                .mutable
                .prepare(sequence_start, batch, &limits, self.options.memtable_size)?;

        let append_result = if write_options.durability() == Durability::DisableWal {
            Ok(())
        } else {
            let DatabaseState { wal, pitr, .. } = &mut *state;
            let wal = wal.as_mut().ok_or(Error::InternalInvariant {
                invariant: "I-WAL-WRITER-PRESENT",
                reason: "write path не содержит WAL writer".to_owned(),
            })?;
            let mut append = || {
                wal.append_batch(
                    sequence_start,
                    batch,
                    &limits,
                    write_options.durability() == Durability::Sync,
                )
                .map(|_| ())
            };
            if let Some(binding) = pitr {
                let result = binding.append(sequence_start, batch, &limits, append);
                // Admission failures precede all archive and local I/O.
                if matches!(
                    result,
                    Err(Error::ResourceLimit {
                        resource: "pitr_points" | "pitr_log_bytes",
                        ..
                    })
                ) {
                    return result;
                }
                result
            } else {
                append()
            }
        };
        if let Err(error) = append_result {
            state.fatal_write_error = Some(error.to_string());
            return Err(error);
        }

        state.mutable.apply(prepared)?;
        state.next_sequence = next_sequence;
        state.last_sequence = Some(sequence_end);
        state.maintenance_stats.committed_payload_bytes = state
            .maintenance_stats
            .committed_payload_bytes
            .saturating_add(batch.encoded_size() as u64);
        Ok(())
    }
}
