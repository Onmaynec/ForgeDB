use super::*;

impl StorageEngine {
    /// Синхронно переводит immutable memtable в установленный L0 SSTable.
    pub fn flush(&self) -> Result<()> {
        self.flush_controlled(None)
    }

    pub(super) fn flush_controlled(&self, control: Option<&background::Control>) -> Result<()> {
        if let Some(control) = control {
            control.check_cancel()?;
        }
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let filesystem = self.filesystem.clone();
        let limits = self.options.limits()?;
        let work = self.prepare_flush(&filesystem, &limits)?;

        match work {
            FlushWork::Noop => Ok(()),
            FlushWork::EmptyPending {
                old_log_number,
                table_file_number,
            } => self.finish_empty_pending(old_log_number, table_file_number, &limits),
            FlushWork::BuildTable {
                memtable,
                charged_bytes,
                _work,
                old_log_number,
                table_file_number,
            } => {
                let _work_lease = _work;
                // Rotate/freeze before pacing output: foreground writes can
                // use the new mutable generation during the background wait.
                // Cancellation here keeps previous WAL + immutable authoritative.
                if let Some(control) = control
                    && let Err(error) = control.charge(charged_bytes)
                {
                    self.clear_flush_flag()?;
                    return Err(error);
                }
                // Immutable generation is pinned by Arc. Materialize the
                // builder entries without the database state mutex.
                let entries = memtable.table_entries();
                drop(memtable);
                self.build_and_install_table(
                    &filesystem,
                    &limits,
                    entries,
                    old_log_number,
                    table_file_number,
                )
            }
        }
    }

    pub(super) fn prepare_flush(
        &self,
        filesystem: &ManagedFs,
        limits: &Limits,
    ) -> Result<FlushWork> {
        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "другой flush уже выполняется".to_owned(),
            });
        }

        let work = reserve(
            self.filesystem.0.as_ref().map(|r| &r.maintenance),
            state
                .pending_flush
                .as_ref()
                .map_or(state.mutable.memory_usage(), |p| p.memtable.memory_usage()),
        )?;
        if state.pending_flush.is_none() {
            if state.mutable.is_empty() {
                return Ok(FlushWork::Noop);
            }
            state
                .wal
                .as_ref()
                .ok_or(Error::InternalInvariant {
                    invariant: "I-WAL-WRITER-PRESENT",
                    reason: "flush не содержит current WAL writer".to_owned(),
                })?
                .sync()?;
            let table_file_number = state.manifest.next_file_number;
            let new_log_number = table_file_number
                .checked_add(1)
                .ok_or(Error::ResourceLimit {
                    resource: "file_number",
                    limit: u64::MAX,
                    observed: u64::MAX,
                })?;
            let next_file_number = new_log_number.checked_add(1).ok_or(Error::ResourceLimit {
                resource: "file_number",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
            let old_log_number = state.manifest.log_number;
            let new_wal = create_wal(filesystem, &self.directory, self.identity, new_log_number)?;
            let rotation = VersionEdit {
                log_number: Some(new_log_number),
                previous_log_number: Some(Some(old_log_number)),
                next_file_number: Some(next_file_number),
                last_sequence: Some(state.last_sequence),
                ..VersionEdit::default()
            };
            append_manifest_edit(&mut state, &rotation, limits)?;
            let replacement = MvccMemTable::with_budget(
                self.filesystem.0.as_ref().map(|r| Arc::clone(&r.memtables)),
            );
            let frozen = std::mem::replace(&mut state.mutable, replacement);
            state.pending_flush = Some(PendingFlush {
                memtable: Arc::new(frozen),
                old_log_number,
                table_file_number,
            });
            state.wal = Some(new_wal);
        }

        state.flush_in_progress = true;
        let pending = state
            .pending_flush
            .as_ref()
            .ok_or(Error::InternalInvariant {
                invariant: "I-PENDING-FLUSH-PRESENT",
                reason: "flush не содержит immutable memtable".to_owned(),
            })?;
        if pending.memtable.is_empty() {
            return Ok(FlushWork::EmptyPending {
                old_log_number: pending.old_log_number,
                table_file_number: pending.table_file_number,
            });
        }
        Ok(FlushWork::BuildTable {
            memtable: Arc::clone(&pending.memtable),
            charged_bytes: pending.memtable.memory_usage() as u64,
            _work: work,
            old_log_number: pending.old_log_number,
            table_file_number: pending.table_file_number,
        })
    }

    pub(super) fn finish_empty_pending(
        &self,
        old_log_number: u64,
        table_file_number: u64,
        limits: &Limits,
    ) -> Result<()> {
        let result = (|| -> Result<()> {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            validate_pending(&state, old_log_number, table_file_number)?;
            let edit = VersionEdit {
                previous_log_number: Some(None),
                last_sequence: Some(state.last_sequence),
                ..VersionEdit::default()
            };
            append_manifest_edit(&mut state, &edit, limits)?;
            state.pending_flush = None;
            state.flush_in_progress = false;
            Ok(())
        })();
        if let Err(error) = result {
            self.clear_flush_flag()?;
            return Err(error);
        }
        self.remove_obsolete_wal(old_log_number)
    }

    pub(super) fn build_and_install_table(
        &self,
        filesystem: &ManagedFs,
        limits: &Limits,
        entries: Vec<forgedb_sstable::TableEntry>,
        old_log_number: u64,
        table_file_number: u64,
    ) -> Result<()> {
        if let Err(error) = remove_if_exists(
            filesystem,
            &self.directory.join(sst_file_name(table_file_number)),
            &self.directory,
        ) {
            self.clear_flush_flag()?;
            return Err(error);
        }

        let build_result = (|| -> Result<_> {
            let temporary_directory = self.directory.join(TEMP_DIRECTORY_NAME);
            let metadata = build_table_with_compression(
                filesystem,
                TableBuildRequest::new(
                    &self.directory,
                    &temporary_directory,
                    self.identity,
                    table_file_number,
                    &entries,
                    limits,
                    TableBuildOptions {
                        data_block_size: self.options.data_block_size,
                        restart_interval: self.options.restart_interval,
                        bloom_bits_per_key: self.options.bloom_bits_per_key,
                    },
                ),
                self.table_compression(),
            )?;
            let reader = TableReader::open(
                filesystem,
                &self.directory,
                self.identity,
                &metadata,
                limits,
                self.options.max_compaction_bytes,
            )?;
            Ok((metadata, reader))
        })();
        let (metadata, reader) = match build_result {
            Ok(result) => result,
            Err(error) => {
                self.clear_flush_flag()?;
                return Err(error);
            }
        };

        let installation_result = (|| -> Result<()> {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            validate_pending(&state, old_log_number, table_file_number)?;
            let next_version = state.version.with_l0(metadata.clone(), reader, limits)?;
            let output_bytes = metadata.file_size;
            let installation = VersionEdit {
                previous_log_number: Some(None),
                last_sequence: Some(state.last_sequence),
                added_files: vec![metadata],
                ..VersionEdit::default()
            };
            append_manifest_edit(&mut state, &installation, limits)?;
            state.maintenance_stats.flush_output_bytes = state
                .maintenance_stats
                .flush_output_bytes
                .saturating_add(output_bytes);
            state.version = Arc::new(next_version);
            state.pending_flush = None;
            state.flush_in_progress = false;
            Ok(())
        })();
        if let Err(error) = installation_result {
            self.clear_flush_flag()?;
            return Err(error);
        }
        self.remove_obsolete_wal(old_log_number)
    }

    pub(super) fn remove_obsolete_wal(&self, old_log_number: u64) -> Result<()> {
        let filesystem = self.filesystem.clone();
        remove_if_exists(
            &filesystem,
            &self.directory.join(wal_file_name(old_log_number)),
            &self.directory,
        )
    }
}

fn validate_pending(
    state: &DatabaseState,
    old_log_number: u64,
    table_file_number: u64,
) -> Result<()> {
    let pending = state
        .pending_flush
        .as_ref()
        .ok_or(Error::InternalInvariant {
            invariant: "I-PENDING-FLUSH-PRESENT",
            reason: "immutable memtable исчезла до installation".to_owned(),
        })?;
    if pending.old_log_number != old_log_number || pending.table_file_number != table_file_number {
        return Err(Error::InternalInvariant {
            invariant: "I-FLUSH-GENERATION-STABLE",
            reason: "поколение flush изменилось во время построения SSTable".to_owned(),
        });
    }
    Ok(())
}
