use super::*;

/// Per-open counters of successful logical installations and file sizes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MaintenanceStats {
    /// Encoded user WriteBatch payload acknowledged since open (all durability modes).
    pub committed_payload_bytes: u64,
    /// Successful new SST bytes installed by flush.
    pub flush_output_bytes: u64,
    /// Physical SST input sizes of installed merge jobs (not device reads).
    pub compaction_input_bytes: u64,
    /// SST bytes newly written by installed compaction jobs.
    pub compaction_output_bytes: u64,
    /// SST bytes promoted without rewriting.
    pub promoted_bytes: u64,
    /// Physical sizes of verified replacement SSTs (without a merge).
    pub replacement_verify_bytes: u64,
    /// Physical sizes of obsolete SST fingerprinted before installed retirement.
    pub retirement_fingerprint_bytes: u64,
    /// Live SST footprint at sample time, excludes WAL/MANIFEST/retired files.
    pub live_sst_bytes: u64,
    /// Installed normal compactions and promotions.
    pub compactions: u64,
}

impl StorageEngine {
    pub fn maintenance_stats(&self) -> Result<MaintenanceStats> {
        let state = self.lock_state()?;
        let mut stats = state.maintenance_stats;
        stats.live_sst_bytes = state
            .version
            .files_in_read_order()?
            .iter()
            .fold(0u64, |sum, table| {
                sum.saturating_add(table.metadata().file_size)
            });
        Ok(stats)
    }

    /// Возвращает неразрушающий file inventory текущего VersionSet.
    pub fn file_inventory(&self) -> Result<FileInventory> {
        self.ensure_open()?;
        let (_lock_lease, manifest, version) = {
            let state = self.lock_state()?;
            (
                state.read_lock_lease()?,
                state.manifest.clone(),
                Arc::clone(&state.version),
            )
        };
        inventory_for(version.as_ref(), &manifest)
    }

    /// Выполняет quick или deep verification live state.
    pub fn verify(&self, verify_options: VerifyOptions) -> Result<VerifyReport> {
        self.ensure_open()?;
        let limits = self.options.limits()?;
        let (_lock_lease, manifest, version) = {
            let state = self.lock_state()?;
            if let Some(ranges) = &state.ranges {
                let disk = native_ranges::load_ranges(
                    &self.filesystem,
                    &self.directory,
                    self.identity,
                    ranges.generation,
                    &limits,
                    true,
                )?;
                if disk.version.block != ranges.version.block
                    || disk.version.frontier != ranges.version.frontier
                {
                    return Err(Error::corruption(
                        "native ranges",
                        "disk state differs from live range version",
                    ));
                }
            }
            (
                state.read_lock_lease()?,
                state.manifest.clone(),
                Arc::clone(&state.version),
            )
        };
        let inventory = inventory_for(version.as_ref(), &manifest)?;
        verify_version(
            version.as_ref(),
            self.identity,
            &limits,
            self.options.max_compaction_bytes,
            inventory,
            self.snapshots.oldest_active_sequence()?,
            verify_options,
        )
    }

    /// Счётчики point-lookup block cache этого open handle.
    pub fn cache_stats(&self) -> Result<CacheStats> {
        self.ensure_open()?;
        let version = Arc::clone(&self.lock_state()?.version);
        version.cache_stats()
    }

    /// Метрики общего resident SST read pool; WAL/MANIFEST/LOCK,
    /// temporary validation и output handles в budget не входят.
    pub fn table_handle_stats(&self) -> Result<TableHandleStats> {
        self.ensure_open()?;
        let version = Arc::clone(&self.lock_state()?.version);
        version.table_handle_stats()
    }

    /// Synchronously checkpoint MANIFEST V2 without changing WAL or SST layouts.
    pub fn checkpoint_manifest(&self) -> Result<u64> {
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let limits = self.options.limits()?;
        let mut state = self.lock_state()?;
        ensure_writer_healthy(&state)?;
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "checkpoint during flush/compaction".into(),
            });
        }
        let number = state.manifest.next_file_number;
        let next = number.checked_add(1).ok_or(Error::ResourceLimit {
            resource: "manifest_number",
            limit: u64::MAX,
            observed: u64::MAX,
        })?;
        // A failure after the CURRENT rename is ambiguous. Reserve first,
        // then fail closed on any error; never append to the old writer again.
        let reservation = VersionEdit {
            next_file_number: Some(next),
            last_sequence: Some(state.last_sequence),
            ..VersionEdit::default()
        };
        append_manifest_edit(&mut state, &reservation, &limits)?;
        let installed = checkpoint_manifest(
            &self.filesystem,
            &self.directory,
            &state.manifest,
            number,
            &limits,
        );
        match installed {
            Ok((writer, manifest)) => {
                state.manifest_writer = Some(writer);
                state.manifest = manifest;
                Ok(number)
            }
            Err(error) => {
                state.fatal_write_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Inspect journal-proven SST candidates without deletion.
    pub fn gc_plan(&self) -> Result<GcPlan> {
        let state = self.lock_state()?;
        if state.flush_in_progress {
            return Err(Error::Busy {
                reason: "GC запрещён во время flush/compaction".to_owned(),
            });
        }
        let journal = read_journal(&self.filesystem, &self.directory, self.identity)?;
        self.classify_gc(
            state.manifest.next_file_number,
            &state.version,
            &state.retired_sstables,
            &journal,
            None,
        )
    }

    pub(super) fn classify_gc(
        &self,
        frontier: u64,
        version: &VersionSet,
        retired: &[RetiredSstable],
        journal: &crate::retirement_journal::RetirementJournal,
        control: Option<&background::Control>,
    ) -> Result<GcPlan> {
        let mut plan = GcPlan::default();
        for (&number, expected) in journal {
            let name = sst_file_name(number);
            if number >= frontier {
                return Err(Error::corruption(
                    "retirement journal",
                    "record exceeds allocation frontier",
                ));
            }
            if version.is_live_file(number) {
                plan.still_live.push(name);
                continue;
            }
            if retired
                .iter()
                .any(|entry| entry.file_number == number && entry.reader.upgrade().is_some())
            {
                plan.deferred.push(name);
                continue;
            }
            if let Some(control) = control {
                control.charge(expected.size)?;
            }
            match fingerprint(&self.filesystem, &self.directory.join(&name), expected.size) {
                Ok(Some(actual)) if actual == *expected => plan.eligible.push(name),
                Ok(None) => plan.absent.push(name),
                Ok(Some(_)) => plan.blocked.push(format!("{name}: fingerprint mismatch")),
                Err(error) => plan.blocked.push(format!("{name}: {error}")),
            }
        }
        Ok(plan)
    }

    /// Reclaim only journal-proven non-live SSTs with no pinned reader.
    /// The journal survives restart; unknown or substituted files are preserved.
    pub fn cleanup_obsolete_sstables(&self) -> Result<CleanupReport> {
        self.cleanup_obsolete_controlled(None)
    }

    pub(super) fn cleanup_obsolete_controlled(
        &self,
        control: Option<&background::Control>,
    ) -> Result<CleanupReport> {
        self.ensure_open()?;
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        // The same maintenance exclusion protects the journal/topology, but
        // never hold state mutex while hashing/removing retired SSTs.
        let (frontier, version, retired) = {
            let mut state = self.lock_state()?;
            ensure_writer_healthy(&state)?;
            if state.flush_in_progress {
                return Err(Error::Busy {
                    reason: "cleanup запрещён во время flush/compaction".into(),
                });
            }
            state.flush_in_progress = true;
            (
                state.manifest.next_file_number,
                Arc::clone(&state.version),
                state.retired_sstables.clone(),
            )
        };
        let result = (|| -> Result<CleanupReport> {
            let mut journal = read_journal(&self.filesystem, &self.directory, self.identity)?;
            let plan = self.classify_gc(frontier, &version, &retired, &journal, control)?;
            if let Some(control) = control {
                control.check_cancel()?;
            }
            let mut report = CleanupReport {
                deferred: plan.deferred,
                failed: plan.blocked,
                absent: plan.absent,
                ..CleanupReport::default()
            };
            for name in plan.eligible {
                let number = forgedb_sstable::parse_sst_file_name(&name).ok_or_else(|| {
                    Error::corruption("retirement journal", "invalid canonical SST name")
                })?;
                if let Err(error) = version.evict_cached_table(number) {
                    report
                        .failed
                        .push(format!("{name}: cache eviction: {error}"));
                    continue;
                }
                match self.filesystem.remove_file(&self.directory.join(&name)) {
                    Ok(()) => report.removed.push(name),
                    Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                        report.absent.push(name)
                    }
                    Err(error) => report.failed.push(format!("{name}: {error}")),
                }
            }
            // Durably persist absence BEFORE removing evidence. No cancellation
            // between unlink and this boundary; old intent remains on error.
            if !report.removed.is_empty() || !report.absent.is_empty() {
                self.filesystem.sync_directory(&self.directory)?;
                for name in report.removed.iter().chain(&report.absent) {
                    if let Some(number) = forgedb_sstable::parse_sst_file_name(name) {
                        journal.remove(&number);
                    }
                }
                write_journal(&self.filesystem, &self.directory, self.identity, &journal)?;
                self.lock_state()?
                    .retired_sstables
                    .retain(|entry| journal.contains_key(&entry.file_number));
            }
            Ok(report)
        })();
        self.clear_flush_flag()?;
        result
    }
}

pub(super) fn inventory_for(
    version: &VersionSet,
    manifest: &ManifestState,
) -> Result<FileInventory> {
    let numbers = version
        .files_in_read_order()?
        .into_iter()
        .map(|table| table.metadata().file_number)
        .collect::<Vec<_>>();
    FileInventory::build_managed(version.directory(), manifest, numbers, version.filesystem())
}
