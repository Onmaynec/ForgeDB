use super::background::Control;
use super::*;
use crate::entry_cursor::EntryCursor;
use crate::sst_entry_cursor::SstEntryCursor;
use forgedb_core::{InternalKey, ValueType};
use forgedb_sstable::TableEntry;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Clone, Debug)]
struct CompactionPlan {
    target_level: usize,
    inputs: Vec<(usize, crate::version_set::TableHandle)>,
    bottommost: bool,
    relocate: bool,
    superseded: Vec<(usize, crate::version_set::TableHandle)>,
}

impl CompactionPlan {
    fn input_bytes(&self) -> Result<u64> {
        self.inputs.iter().try_fold(0_u64, |sum, (_, table)| {
            sum.checked_add(table.metadata().file_size)
                .ok_or(Error::ResourceLimit {
                    resource: "compaction_input_bytes",
                    limit: u64::MAX,
                    observed: u64::MAX,
                })
        })
    }
}

impl StorageEngine {
    fn compact_once(&self, start: Option<&[u8]>, end: Option<&[u8]>, force: bool) -> Result<bool> {
        self.compact_once_controlled(start, end, force, None)
    }

    pub(super) fn compact_once_controlled(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        force: bool,
        control: Option<&Control>,
    ) -> Result<bool> {
        check_cancel(control)?;
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        if let (Some(start), Some(end)) = (start, end)
            && start >= end
        {
            return Err(Error::invalid_argument(
                "compaction_range",
                "start должен быть строго меньше end",
            ));
        }

        let limits = self.options.limits()?;
        let (plan, oldest_snapshot, ranges) = {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            if state.flush_in_progress {
                return Err(Error::Busy {
                    reason: "flush или compaction уже выполняется".to_owned(),
                });
            }
            if state.pending_flush.is_some() {
                return Err(Error::Busy {
                    reason: "перед compaction требуется завершить pending flush".to_owned(),
                });
            }
            let oldest_snapshot = self.snapshots.oldest_active_horizon()?;
            let Some(plan) = pick_compaction(
                state.version.as_ref(),
                &self.options,
                start,
                end,
                force,
                oldest_snapshot,
            )?
            else {
                return Ok(false);
            };
            let input_bytes = plan.input_bytes()?;
            if input_bytes > self.options.max_compaction_bytes {
                return Err(Error::ResourceLimit {
                    resource: "compaction_input_bytes",
                    limit: self.options.max_compaction_bytes,
                    observed: input_bytes,
                });
            }
            state.flush_in_progress = true;
            (
                plan,
                oldest_snapshot,
                state.ranges.as_ref().map(|r| Arc::clone(&r.version)),
            )
        };

        let result = if plan.relocate {
            self.relocate_compaction(&plan, &limits, control)
        } else {
            self.execute_compaction(&plan, oldest_snapshot, ranges.as_deref(), &limits, control)
        };
        if result.is_err() {
            self.clear_flush_flag()?;
        }
        result.map(|()| true)
    }

    /// Metadata-only promotion of an already ordered, non-overlapping file.
    /// No retirement intent: the same reader, file number and bytes stay live.
    fn relocate_compaction(
        &self,
        plan: &CompactionPlan,
        limits: &Limits,
        control: Option<&Control>,
    ) -> Result<()> {
        check_cancel(control)?;
        let [(source, table)] = plan.inputs.as_slice() else {
            return Err(Error::InternalInvariant {
                invariant: "I-COMPACTION-RELOCATE",
                reason: "expected one source".into(),
            });
        };
        // When an entire single-key target is provably obsolete, verify the
        // replacement bytes first, then journal the exact retired fingerprint.
        // This is not a two-input merge: no values are copied to an output SST.
        if !plan.superseded.is_empty() {
            let _work = reserve(
                self.filesystem.0.as_ref().map(|r| &r.maintenance),
                self.options.max_compaction_bytes as usize,
            )?;
            charge(control, table.metadata().file_size)?;
            let pool = self.lock_state()?.version.handle_pool();
            let mut cursor = SstEntryCursor::open_pooled(
                table.path(),
                self.identity,
                table.metadata(),
                limits,
                self.options.max_compaction_bytes,
                true,
                pool,
                &self.filesystem,
            )?;
            while cursor.current().is_some() {
                check_cancel(control)?;
                check_merge_budget(
                    cursor.merge_resident_bytes(),
                    self.options.max_compaction_bytes,
                    control,
                )?;
                cursor.advance()?;
            }
            drop(cursor);
            let mut journal = read_journal(&self.filesystem, &self.directory, self.identity)?;
            for (_, retired) in &plan.superseded {
                charge(control, retired.metadata().file_size)?;
                let proof = fingerprint(
                    &self.filesystem,
                    retired.path(),
                    retired.metadata().file_size,
                )?
                .ok_or_else(|| Error::corruption("compaction retirement", "live input missing"))?;
                if journal
                    .get(&retired.metadata().file_number)
                    .is_some_and(|old| *old != proof)
                {
                    return Err(Error::corruption(
                        "compaction retirement",
                        "input fingerprint changed",
                    ));
                }
                journal.insert(retired.metadata().file_number, proof);
            }
            check_cancel(control)?;
            write_journal(&self.filesystem, &self.directory, self.identity, &journal)?;
        }
        #[cfg(test)]
        if let Some(control) = control {
            control.test_before_install()?;
        }
        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        validate_compaction_inputs(&state, plan)?;
        let number = table.metadata().file_number;
        let removed = plan
            .superseded
            .iter()
            .map(|(level, file)| (*level, file.metadata().file_number))
            .collect::<Vec<_>>();
        let version =
            state
                .version
                .with_relocation(*source, plan.target_level, number, &removed, limits)?;
        let mut edit = VersionEdit {
            last_sequence: Some(state.last_sequence),
            ..VersionEdit::default()
        };
        if *source == 0 {
            edit.deleted_files.push(number);
        } else {
            edit.deleted_level_files
                .push(forgedb_manifest::LevelFileRef::new(*source as u32, number)?);
        }
        for (level, file) in &removed {
            edit.deleted_level_files
                .push(forgedb_manifest::LevelFileRef::new(*level as u32, *file)?);
        }
        edit.added_level_files
            .push(forgedb_manifest::LevelFileMeta::new(
                plan.target_level as u32,
                table.metadata().clone(),
                limits,
            )?);
        check_cancel(control)?;
        append_manifest_edit(&mut state, &edit, limits)?;
        state
            .retired_sstables
            .extend(
                plan.superseded
                    .iter()
                    .map(|(_, table)| crate::obsolete::RetiredSstable {
                        file_number: table.metadata().file_number,
                        reader: table.reader_weak(),
                    }),
            );
        let stats = &mut state.maintenance_stats;
        stats.compactions = stats.compactions.saturating_add(1);
        if !plan.superseded.is_empty() {
            stats.replacement_verify_bytes = stats
                .replacement_verify_bytes
                .saturating_add(table.metadata().file_size);
        }
        stats.promoted_bytes = stats
            .promoted_bytes
            .saturating_add(table.metadata().file_size);
        stats.retirement_fingerprint_bytes = plan
            .superseded
            .iter()
            .fold(stats.retirement_fingerprint_bytes, |sum, (_, file)| {
                sum.saturating_add(file.metadata().file_size)
            });
        state.version = Arc::new(version);
        state.flush_in_progress = false;
        Ok(())
    }

    fn execute_compaction(
        &self,
        plan: &CompactionPlan,
        oldest_snapshot: Option<u64>,
        ranges: Option<&native_ranges::RangeVersion>,
        limits: &Limits,
        control: Option<&Control>,
    ) -> Result<()> {
        let _work = reserve(
            self.filesystem.0.as_ref().map(|r| &r.maintenance),
            usize::try_from(self.options.max_compaction_bytes).unwrap_or(usize::MAX),
        )?;
        let filesystem = self.filesystem.clone();
        let pool = self.lock_state()?.version.handle_pool();
        let temporary_directory = self.directory.join(TEMP_DIRECTORY_NAME);
        let mut cursors = Vec::with_capacity(plan.inputs.len());
        let mut cursor_bytes = 0_u64;
        for (_, table) in &plan.inputs {
            charge(control, table.metadata().file_size)?;
            let cursor = SstEntryCursor::open_pooled(
                table.path(),
                self.identity,
                table.metadata(),
                limits,
                self.options.max_compaction_bytes,
                true,
                Arc::clone(&pool),
                &filesystem,
            )?;
            cursor_bytes = cursor_bytes.saturating_add(cursor.merge_resident_bytes());
            check_merge_budget(cursor_bytes, self.options.max_compaction_bytes, control)?;
            cursors.push(cursor);
        }

        let mut outputs = Vec::<(forgedb_sstable::TableMeta, TableReader)>::new();
        merge_chunks(
            &mut cursors,
            oldest_snapshot,
            plan.bottommost,
            ranges,
            self.options.target_sst_size,
            self.options.max_compaction_bytes,
            control,
            |chunk, bytes| {
                charge(control, bytes)?;
                // Reserve each output before creating it. Existing outputs
                // remain orphans on cancellation/failure until full install.
                let file_number = {
                    let mut state = self.lock_state()?;
                    ensure_writer_healthy(&state)?;
                    validate_compaction_inputs(&state, plan)?;
                    check_cancel(control)?;
                    let number = state.manifest.next_file_number;
                    let next = number.checked_add(1).ok_or(Error::ResourceLimit {
                        resource: "file_number",
                        limit: u64::MAX,
                        observed: u64::MAX,
                    })?;
                    let reservation = VersionEdit {
                        next_file_number: Some(next),
                        last_sequence: Some(state.last_sequence),
                        ..VersionEdit::default()
                    };
                    append_manifest_edit(&mut state, &reservation, limits)?;
                    number
                };
                let path = self.directory.join(sst_file_name(file_number));
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => {
                        return Err(Error::corruption(
                            "compaction output",
                            "reserved SST path already exists",
                        ));
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(Error::io("stat_compaction_output", Some(path), error));
                    }
                }
                let metadata = build_table_with_compression(
                    &filesystem,
                    TableBuildRequest::new(
                        &self.directory,
                        &temporary_directory,
                        self.identity,
                        file_number,
                        chunk,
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
                    &filesystem,
                    &self.directory,
                    self.identity,
                    &metadata,
                    limits,
                    self.options.max_compaction_bytes,
                )?;
                outputs.push((metadata, reader.with_native_pool(Arc::clone(&pool))?));
                Ok(())
            },
        )?;
        drop(cursors);
        check_cancel(control)?;

        // Durable intent before installation. The whole-file fingerprint I/O
        // deliberately occurs OUTSIDE the state mutex: foreground writes can
        // proceed. flush_in_progress excludes another maintenance operation.
        let mut journal = read_journal(&filesystem, &self.directory, self.identity)?;
        for (_, table) in &plan.inputs {
            let metadata = table.metadata();
            charge(control, metadata.file_size)?;
            let proof = fingerprint(&filesystem, table.path(), metadata.file_size)?
                .ok_or_else(|| Error::corruption("compaction retirement", "live input missing"))?;
            if journal
                .get(&metadata.file_number)
                .is_some_and(|old| *old != proof)
            {
                return Err(Error::corruption(
                    "compaction retirement",
                    "input fingerprint changed",
                ));
            }
            journal.insert(metadata.file_number, proof);
        }
        check_cancel(control)?;
        write_journal(&filesystem, &self.directory, self.identity, &journal)?;
        #[cfg(test)]
        if let Some(control) = control {
            control.test_before_install()?;
        }

        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        validate_compaction_inputs(&state, plan)?;
        // Cancellation is cooperative until entry into the atomic durable edit.
        check_cancel(control)?;
        let deleted = plan
            .inputs
            .iter()
            .map(|(level, table)| (*level, table.metadata().file_number))
            .collect::<Vec<_>>();
        let added_for_version = outputs
            .iter()
            .map(|(metadata, reader)| (plan.target_level, metadata.clone(), reader.clone()))
            .collect::<Vec<_>>();
        let next_version = state
            .version
            .with_compaction(&deleted, added_for_version, limits)?;

        let last_sequence = state.last_sequence;
        let mut edit = VersionEdit {
            last_sequence: Some(last_sequence),
            ..VersionEdit::default()
        };
        for (level, table) in &plan.inputs {
            if *level == 0 {
                edit.deleted_files.push(table.metadata().file_number);
            } else {
                edit.deleted_level_files
                    .push(forgedb_manifest::LevelFileRef::new(
                        u32::try_from(*level).map_err(|_| Error::ResourceLimit {
                            resource: "lsm_level",
                            limit: u64::from(u32::MAX),
                            observed: u64::MAX,
                        })?,
                        table.metadata().file_number,
                    )?);
            }
        }
        for (metadata, _) in &outputs {
            edit.added_level_files
                .push(forgedb_manifest::LevelFileMeta::new(
                    u32::try_from(plan.target_level).map_err(|_| Error::ResourceLimit {
                        resource: "lsm_level",
                        limit: u64::from(u32::MAX),
                        observed: u64::MAX,
                    })?,
                    metadata.clone(),
                    limits,
                )?);
        }

        check_cancel(control)?;
        append_manifest_edit(&mut state, &edit, limits)?;

        // Только synced MANIFEST deletions ставим в очередь cleanup.
        // Пинним lifetime конкретного TableReader: он может разделяться несколькими
        // поколениями VersionSet, включая давно созданный streaming iterator.
        state
            .retired_sstables
            .extend(
                plan.inputs
                    .iter()
                    .map(|(_, table)| crate::obsolete::RetiredSstable {
                        file_number: table.metadata().file_number,
                        reader: table.reader_weak(),
                    }),
            );
        let stats = &mut state.maintenance_stats;
        stats.compactions = stats.compactions.saturating_add(1);
        stats.compaction_input_bytes = plan
            .inputs
            .iter()
            .fold(stats.compaction_input_bytes, |sum, (_, file)| {
                sum.saturating_add(file.metadata().file_size)
            });
        stats.retirement_fingerprint_bytes = plan
            .inputs
            .iter()
            .fold(stats.retirement_fingerprint_bytes, |sum, (_, file)| {
                sum.saturating_add(file.metadata().file_size)
            });
        stats.compaction_output_bytes = outputs
            .iter()
            .fold(stats.compaction_output_bytes, |sum, (meta, _)| {
                sum.saturating_add(meta.file_size)
            });
        state.version = Arc::new(next_version);
        state.flush_in_progress = false;
        Ok(())
    }

    pub(super) fn compact_native_bottom(&self) -> Result<()> {
        let limits = self.options.limits()?;
        let (level, candidates, ranges) = {
            let state = self.lock_state()?;
            if self.snapshots.oldest_active_horizon()?.is_some() {
                return Ok(());
            }
            let Some(ranges) = &state.ranges else {
                return Ok(());
            };
            let level = state.version.level_count() - 1;
            let ranges = Arc::clone(&ranges.version);
            let candidates = state.version.level_files(level)?.to_vec();
            (level, candidates, ranges)
        };
        for table in candidates {
            let meta = table.metadata();
            if meta.file_size > self.options.max_compaction_bytes
                || !ranges.block.entries().iter().any(|entry| {
                    entry.sequence() >= meta.smallest_sequence
                        && entry.start() <= meta.largest_user_key.as_slice()
                        && entry.end() > meta.smallest_user_key.as_slice()
                })
            {
                continue;
            }
            {
                let mut state = self.lock_state()?;
                ensure_writer_healthy(&state)?;
                if state.flush_in_progress || state.pending_flush.is_some() {
                    return Err(Error::Busy {
                        reason: "maintenance in progress during range compaction".into(),
                    });
                }
                // A snapshot opened since the first check is at the current
                // (post-range-deletion) horizon; capture it nonetheless.
                state.flush_in_progress = true;
            }
            let plan = CompactionPlan {
                target_level: level,
                inputs: vec![(level, table)],
                bottommost: true,
                relocate: false,
                superseded: Vec::new(),
            };
            // Same-level rewrite: only versions masked by the captured interval
            // plane are removed. A new snapshot is at the current horizon.
            let result = self.execute_compaction(&plan, None, Some(&ranges), &limits, None);
            if result.is_err() {
                self.clear_flush_flag()?;
            }
            result?;
        }
        Ok(())
    }

    pub(super) fn l0_file_count(&self) -> Result<usize> {
        let state = self.lock_state()?;
        Ok(state.version.level_files(0)?.len())
    }
}

impl StreamingDatabase {
    /// Выполняет ручную leveled compaction указанного half-open user-key range.
    ///
    /// `None, None` означает полный keyspace. Перед compaction выполняется flush,
    /// поэтому committed mutable state участвует в compaction.
    pub fn compact_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<()> {
        self.inner.ensure_open()?;
        if let Some(owner) = &self.background {
            let _write_guard = self.lock_write_gate()?;
            owner.control.ensure_healthy()?;
            let _maintenance = owner.lock_maintenance()?;
            self.flush_barrier()?;
            self.compact_series(start, end, true)
        } else {
            self.inner.flush()?;
            self.compact_series(start, end, true)
        }
    }

    pub(super) fn compact_if_needed(&self) -> Result<()> {
        self.compact_series(None, None, false)
    }

    fn compact_series(&self, start: Option<&[u8]>, end: Option<&[u8]>, force: bool) -> Result<()> {
        // A large flush can trigger thousands of consecutive promotions. Run
        // the existing pin-aware, journal-verified GC between installations.
        let mut installed = 0;
        while self.inner.compact_once(start, end, force)? {
            installed += 1;
            if installed == 16 {
                self.try_cleanup_retired();
                installed = 0;
            }
        }
        self.try_cleanup_retired();
        Ok(())
    }

    /// Очистка после durable MANIFEST installation не должна превращать уже
    /// завершённую compaction в ошибку публичной операции. Неудачные unlink
    /// остаются в очереди и доступны через явный cleanup с отчётом.
    fn try_cleanup_retired(&self) {
        let _ = self.inner.cleanup_obsolete_sstables();
    }

    pub(super) fn apply_write_stall(&self) -> Result<()> {
        self.inner.ensure_open()?;
        if let Some(owner) = &self.background {
            owner.control.ensure_healthy()?;
        }
        let l0_files = self.inner.l0_file_count()?;
        if l0_files >= self.inner.options.l0_stop_trigger {
            if let Some(owner) = &self.background {
                return owner.control.stall_compaction(&self.inner);
            }
            self.compact_if_needed()?;
            let remaining = self.inner.l0_file_count()?;
            if remaining >= self.inner.options.l0_stop_trigger {
                return Err(Error::Busy {
                    reason: format!(
                        "L0 stop threshold достигнут: {remaining} files при limit {}",
                        self.inner.options.l0_stop_trigger
                    ),
                });
            }
            return Ok(());
        }
        if l0_files >= self.inner.options.l0_slowdown_trigger {
            if let Some(owner) = &self.background {
                owner.control.request(false, true);
            }
            let excess = l0_files
                .saturating_sub(self.inner.options.l0_slowdown_trigger)
                .saturating_add(1);
            let delay_ms = u64::try_from(excess.min(10)).unwrap_or(10);
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        Ok(())
    }
}

fn pick_compaction(
    version: &VersionSet,
    options: &Options,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    force: bool,
    oldest_snapshot: Option<u64>,
) -> Result<Option<CompactionPlan>> {
    if version.level_count() < 2 {
        return Err(Error::InternalInvariant {
            invariant: "I-COMPACTION-LEVEL-COUNT",
            reason: "compaction требует минимум два уровня".to_owned(),
        });
    }

    let mut blocked: Option<u64> = None;
    let l0 = version.level_files(0)?;
    let l0_pressure = force || l0.len() >= options.l0_compaction_trigger;
    if l0_pressure {
        let mut visited = std::collections::BTreeSet::new();
        // Iterate oldest first. A full overlap component may exceed the cap.
        // Fall back to its oldest file only: leaving newer L0 files in place
        // does not change read precedence (L0 remains newer than L1).
        for seed in l0
            .iter()
            .filter(|file| table_intersects(file.metadata(), start, end))
        {
            if visited.contains(&seed.metadata().file_number) {
                continue;
            }
            let mut selected = vec![seed.clone()];
            let mut smallest = seed.metadata().smallest_user_key.clone();
            let mut largest = seed.metadata().largest_user_key.clone();
            loop {
                let before = selected.len();
                for candidate in l0 {
                    if selected.iter().any(|current| {
                        current.metadata().file_number == candidate.metadata().file_number
                    }) {
                        continue;
                    }
                    if candidate.metadata().smallest_user_key <= largest
                        && smallest <= candidate.metadata().largest_user_key
                    {
                        smallest = smallest.min(candidate.metadata().smallest_user_key.clone());
                        largest = largest.max(candidate.metadata().largest_user_key.clone());
                        selected.push(candidate.clone());
                    }
                }
                if selected.len() == before {
                    break;
                }
            }
            visited.extend(selected.iter().map(|file| file.metadata().file_number));
            selected.sort_by_key(|file| file.metadata().file_number);
            let oldest = selected[0].clone();
            let mut inputs = selected
                .into_iter()
                .map(|file| (0, file))
                .collect::<Vec<_>>();
            inputs.extend(
                version
                    .overlapping_files(1, &smallest, &largest)?
                    .into_iter()
                    .map(|file| (1, file)),
            );
            let bottommost = plan_bottommost(version, 1, &inputs)?;
            let mut plan = CompactionPlan {
                target_level: 1,
                inputs,
                bottommost,
                relocate: false,
                superseded: Vec::new(),
            };
            if plan.inputs.len() == 1 && plan.input_bytes()? > options.max_compaction_bytes / 2 {
                plan.relocate = true;
            }
            let bytes = plan.input_bytes()?;
            if bytes <= options.max_compaction_bytes {
                return Ok(Some(plan));
            }
            let partial = single_seed_plan(
                version,
                0,
                oldest,
                true,
                options.max_compaction_bytes,
                oldest_snapshot,
            )?;
            let bytes = partial.input_bytes()?;
            if bytes <= options.max_compaction_bytes {
                return Ok(Some(partial));
            }
            blocked = Some(blocked.map_or(bytes, |old| old.min(bytes)));
        }
    }

    // When L0 cannot fit, try clearing a path by pushing its overlapping
    // lower-level tables down first, even below their normal size trigger.
    // Every successful relocation moves strictly downward; no retry loop.
    for level in 1..version.level_count().saturating_sub(1) {
        let pressure = version.level_size(level)? >= level_target_size(options, level)?;
        if !force && !pressure && blocked.is_none() {
            continue;
        }
        let clear_path = blocked.is_some();
        for seed in version
            .level_files(level)?
            .iter()
            .filter(|file| clear_path || table_intersects(file.metadata(), start, end))
        {
            let plan = single_seed_plan(
                version,
                level,
                seed.clone(),
                // With no target overlap, automatic promotion to an intermediate
                // level can retain the original table. Final/manual merges
                // still rewrite for version and tombstone reclamation.
                clear_path || (!force && level + 2 < version.level_count()),
                options.max_compaction_bytes,
                oldest_snapshot,
            )?;
            let bytes = plan.input_bytes()?;
            if bytes <= options.max_compaction_bytes {
                return Ok(Some(plan));
            }
            blocked = Some(blocked.map_or(bytes, |old| old.min(bytes)));
        }
    }
    if let Some(observed) = blocked {
        return Err(Error::ResourceLimit {
            resource: "compaction_input_bytes",
            limit: options.max_compaction_bytes,
            observed,
        });
    }
    Ok(None)
}

fn single_seed_plan(
    version: &VersionSet,
    level: usize,
    seed: crate::version_set::TableHandle,
    pressure: bool,
    budget: u64,
    oldest_snapshot: Option<u64>,
) -> Result<CompactionPlan> {
    let target_level = level + 1;
    let smallest = seed.metadata().smallest_user_key.clone();
    let largest = seed.metadata().largest_user_key.clone();
    let mut inputs = vec![(level, seed)];
    inputs.extend(
        version
            .overlapping_files(target_level, &smallest, &largest)?
            .into_iter()
            .map(|file| (target_level, file)),
    );
    // A trivial move leaves every MVCC version and tombstone intact.
    let bottommost = plan_bottommost(version, target_level, &inputs)?;
    let relocate = inputs.len() == 1 && (pressure || inputs[0].1.metadata().file_size > budget / 2);
    let mut plan = CompactionPlan {
        target_level,
        relocate,
        inputs,
        bottommost,
        superseded: Vec::new(),
    };
    // Two physical files may exceed the merge cap. If the source and the
    // target contain precisely the same single user key and ALL snapshots
    // already see the source, the target cannot supply a visible version.
    // Preserve the full source including tombstones, retire only the target.
    if plan.input_bytes()? > budget && plan.inputs.len() == 2 && smallest == largest {
        let newer = plan.inputs[0].1.metadata();
        let older = plan.inputs[1].1.metadata();
        if older.smallest_user_key == smallest
            && older.largest_user_key == largest
            && older.largest_sequence < newer.smallest_sequence
            && oldest_snapshot.is_none_or(|snapshot| snapshot >= newer.smallest_sequence.get())
        {
            plan.superseded
                .push(plan.inputs.pop().ok_or(Error::InternalInvariant {
                    invariant: "I-COMPACTION-SUPERSEDE",
                    reason: "missing target input".into(),
                })?);
            plan.relocate = true;
        }
    }
    Ok(plan)
}

fn level_target_size(options: &Options, level: usize) -> Result<u64> {
    if level == 0 {
        return Err(Error::invalid_argument(
            "level",
            "L0 не использует byte-size target",
        ));
    }
    let mut target = options.level1_target_size;
    for _ in 1..level {
        target = target
            .checked_mul(options.level_size_multiplier)
            .ok_or(Error::ResourceLimit {
                resource: "level_target_size",
                limit: u64::MAX,
                observed: u64::MAX,
            })?;
    }
    Ok(target)
}

fn plan_bottommost(
    version: &VersionSet,
    target: usize,
    inputs: &[(usize, crate::version_set::TableHandle)],
) -> Result<bool> {
    let smallest = inputs
        .iter()
        .map(|(_, file)| file.metadata().smallest_user_key.as_slice())
        .min()
        .ok_or_else(|| Error::corruption("compaction plan", "empty inputs"))?;
    let largest = inputs
        .iter()
        .map(|(_, file)| file.metadata().largest_user_key.as_slice())
        .max()
        .ok_or_else(|| Error::corruption("compaction plan", "empty inputs"))?;
    is_bottommost(version, target, smallest, largest)
}

fn is_bottommost(
    version: &VersionSet,
    target_level: usize,
    smallest: &[u8],
    largest: &[u8],
) -> Result<bool> {
    for level in target_level.saturating_add(1)..version.level_count() {
        if !version
            .overlapping_files(level, smallest, largest)?
            .is_empty()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn table_intersects(
    metadata: &forgedb_sstable::TableMeta,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> bool {
    let after_start = start.is_none_or(|start| metadata.largest_user_key.as_slice() >= start);
    let before_end = end.is_none_or(|end| metadata.smallest_user_key.as_slice() < end);
    after_start && before_end
}

fn check_cancel(control: Option<&Control>) -> Result<()> {
    control.map_or(Ok(()), Control::check_cancel)
}

fn charge(control: Option<&Control>, bytes: u64) -> Result<()> {
    control.map_or(Ok(()), |control| control.charge(bytes))
}

/// Retain the newest visible version, all newer than the oldest snapshot,
/// and one version at/below that snapshot. Bottommost tombstone may vanish
/// only if every active snapshot sees it.
struct Retention {
    keep_more: bool,
    oldest: Option<u64>,
}

impl Retention {
    fn new(key: &InternalKey, oldest: Option<u64>, bottommost: bool) -> Self {
        Self {
            keep_more: !(bottommost
                && key.value_type() == ValueType::Deletion
                && oldest.is_none_or(|snapshot| key.sequence().get() <= snapshot)),
            oldest,
        }
    }

    fn keep(&mut self, key: &InternalKey) -> bool {
        let retain = self.keep_more;
        if self
            .oldest
            .is_none_or(|snapshot| key.sequence().get() <= snapshot)
        {
            self.keep_more = false;
        }
        retain
    }
}

/// One heap entry per source, one decoded block per SST, one output chunk.
/// A retained user-key group is never split between SSTables. Chunk emission
/// reserves and builds one output at a time; only output metadata survives.
#[allow(clippy::too_many_arguments)]
fn merge_chunks(
    cursors: &mut [SstEntryCursor],
    oldest_snapshot: Option<u64>,
    bottommost: bool,
    ranges: Option<&native_ranges::RangeVersion>,
    target: u64,
    budget: u64,
    control: Option<&Control>,
    mut emit: impl FnMut(&[TableEntry], u64) -> Result<()>,
) -> Result<()> {
    let mut heap = BinaryHeap::new();
    let mut resident = 0_u64;
    for (index, cursor) in cursors.iter().enumerate() {
        resident = resident.saturating_add(cursor.merge_resident_bytes());
        if let Some(entry) = cursor.current() {
            heap.push(Reverse((entry.internal_key.clone(), index)));
        }
    }
    let mut chunk = Vec::new();
    let mut chunk_bytes = 0_u64;
    let mut group = Vec::new();
    let mut group_bytes = 0_u64;
    let mut previous: Option<InternalKey> = None;
    let mut retention = Retention {
        keep_more: false,
        oldest: oldest_snapshot,
    };

    let horizon = SequenceNumber::new(oldest_snapshot.unwrap_or(u64::MAX)).ok();
    while let Some(Reverse((key, source))) = heap.pop() {
        check_cancel(control)?;
        if previous.as_ref().is_some_and(|old| old >= &key) {
            return Err(Error::corruption(
                "compaction merge",
                "duplicate/out-of-order internal key",
            ));
        }
        if previous
            .as_ref()
            .is_none_or(|old| old.user_key() != key.user_key())
        {
            if !group.is_empty() {
                chunk.append(&mut group);
                chunk_bytes = chunk_bytes.saturating_add(group_bytes);
                group_bytes = 0;
            }
            retention = Retention::new(&key, oldest_snapshot, bottommost);
        }
        let cursor = &mut cursors[source];
        if retention.keep(&key)
            && !horizon.is_some_and(|snapshot| {
                ranges.is_some_and(|ranges| {
                    ranges.hides_point(key.user_key(), key.sequence(), snapshot)
                })
            })
        {
            let entry = cursor.current().ok_or(Error::InternalInvariant {
                invariant: "I-COMPACTION-CURSOR",
                reason: "heap source exhausted".into(),
            })?;
            let bytes = estimated_entry_bytes(entry)?;
            let next_group = group_bytes.saturating_add(bytes);
            // Once a group would push the output beyond target/budget, emit
            // the previous keys first. Retained versions of this key stay together.
            if !chunk.is_empty()
                && (chunk_bytes.saturating_add(next_group) > target
                    || resident
                        .saturating_add(chunk_bytes)
                        .saturating_add(next_group)
                        > budget)
            {
                emit(&chunk, chunk_bytes)?;
                chunk.clear();
                chunk.shrink_to_fit();
                chunk_bytes = 0;
            }
            check_merge_budget(
                resident
                    .saturating_add(chunk_bytes)
                    .saturating_add(next_group),
                budget,
                control,
            )?;
            group.push(entry.clone());
            group_bytes = next_group;
        }
        resident = resident.saturating_sub(cursor.merge_resident_bytes());
        cursor.advance()?;
        resident = resident.saturating_add(cursor.merge_resident_bytes());
        if let Some(entry) = cursor.current() {
            heap.push(Reverse((entry.internal_key.clone(), source)));
        }
        check_merge_budget(
            resident
                .saturating_add(chunk_bytes)
                .saturating_add(group_bytes),
            budget,
            control,
        )?;
        previous = Some(key);
    }
    chunk.append(&mut group);
    chunk_bytes = chunk_bytes.saturating_add(group_bytes);
    if !chunk.is_empty() {
        emit(&chunk, chunk_bytes)?;
    }
    Ok(())
}

fn check_merge_budget(bytes: u64, limit: u64, control: Option<&Control>) -> Result<()> {
    if let Some(control) = control {
        control.observe_merge(bytes);
    }
    if bytes > limit {
        return Err(Error::ResourceLimit {
            resource: "compaction_resident_bytes",
            limit,
            observed: bytes,
        });
    }
    Ok(())
}

fn estimated_entry_bytes(entry: &forgedb_sstable::TableEntry) -> Result<u64> {
    let key =
        u64::try_from(entry.internal_key.user_key().len()).map_err(|_| Error::ResourceLimit {
            resource: "compaction_key_bytes",
            limit: u64::MAX,
            observed: u64::MAX,
        })?;
    let value = u64::try_from(entry.value.len()).map_err(|_| Error::ResourceLimit {
        resource: "compaction_value_bytes",
        limit: u64::MAX,
        observed: u64::MAX,
    })?;
    key.checked_add(value)
        .and_then(|bytes| bytes.checked_add(64))
        .ok_or(Error::ResourceLimit {
            resource: "compaction_entry_bytes",
            limit: u64::MAX,
            observed: u64::MAX,
        })
}

fn validate_compaction_inputs(state: &DatabaseState, plan: &CompactionPlan) -> Result<()> {
    for (level, expected) in plan.inputs.iter().chain(&plan.superseded) {
        let still_live = state
            .version
            .level_files(*level)?
            .iter()
            .any(|table| table.metadata().file_number == expected.metadata().file_number);
        if !still_live {
            return Err(Error::Busy {
                reason: format!(
                    "compaction input SST-{:06} изменился до installation",
                    expected.metadata().file_number
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod compaction_tests {
    use super::*;

    fn entry(
        key: &[u8],
        sequence: u64,
        value_type: forgedb_core::ValueType,
    ) -> Result<forgedb_sstable::TableEntry> {
        let limits = Limits::default();
        match value_type {
            forgedb_core::ValueType::Value => forgedb_sstable::TableEntry::value(
                key.to_vec(),
                SequenceNumber::new(sequence)?,
                vec![u8::try_from(sequence % 251).unwrap_or(0)],
                &limits,
            ),
            forgedb_core::ValueType::Deletion => forgedb_sstable::TableEntry::tombstone(
                key.to_vec(),
                SequenceNumber::new(sequence)?,
                &limits,
            ),
        }
    }

    #[test]
    fn retention_keeps_snapshot_boundary_version() -> Result<()> {
        let group = [
            entry(b"k", 10, forgedb_core::ValueType::Value)?,
            entry(b"k", 8, forgedb_core::ValueType::Value)?,
            entry(b"k", 5, forgedb_core::ValueType::Value)?,
            entry(b"k", 2, forgedb_core::ValueType::Value)?,
        ];
        let mut retention = Retention::new(&group[0].internal_key, Some(7), false);
        let sequences = group
            .iter()
            .filter(|entry| retention.keep(&entry.internal_key))
            .map(|item| item.internal_key.sequence().get())
            .collect::<Vec<_>>();
        assert_eq!(sequences, vec![10, 8, 5]);
        Ok(())
    }

    #[test]
    fn bottommost_tombstone_without_older_snapshot_is_dropped() -> Result<()> {
        let group = [
            entry(b"k", 10, forgedb_core::ValueType::Deletion)?,
            entry(b"k", 8, forgedb_core::ValueType::Value)?,
        ];
        let mut retention = Retention::new(&group[0].internal_key, None, true);
        assert!(
            group
                .iter()
                .all(|entry| !retention.keep(&entry.internal_key))
        );
        Ok(())
    }

    #[test]
    fn empty_snapshot_retains_newer_tombstone_at_bottommost() -> Result<()> {
        let group = [
            entry(b"k", 10, ValueType::Deletion)?,
            entry(b"k", 8, ValueType::Value)?,
        ];
        let mut retention = Retention::new(&group[0].internal_key, Some(0), true);
        assert!(
            group
                .iter()
                .all(|entry| retention.keep(&entry.internal_key))
        );
        Ok(())
    }

    #[test]
    fn retention_never_discards_versions_newer_than_snapshot() -> Result<()> {
        let entries = [
            entry(b"a", 3, ValueType::Value)?,
            entry(b"a", 2, ValueType::Value)?,
            entry(b"a", 1, ValueType::Value)?,
        ];
        let mut retention = Retention::new(&entries[0].internal_key, Some(1), false);
        assert!(
            entries
                .iter()
                .all(|entry| retention.keep(&entry.internal_key))
        );
        Ok(())
    }
}
