use super::maintenance::inventory_for;
use super::*;

impl StorageEngine {
    /// Открывает базу, восстанавливает immutable VersionSet и оба допустимых WAL-поколения.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        Self::open_with_resources(path, options, None)
    }

    pub(super) fn open_with_resources(
        path: impl AsRef<Path>,
        options: Options,
        resources: Option<Arc<ResourceGovernor>>,
    ) -> Result<Self> {
        Self::open_with_filesystem(path, options, ManagedFs::new(resources))
    }

    pub(super) fn open_with_filesystem(
        path: impl AsRef<Path>,
        options: Options,
        filesystem: ManagedFs,
    ) -> Result<Self> {
        Self::open_with_catalog_mode(path, options, filesystem, false)
    }

    pub(super) fn open_with_catalog_mode(
        path: impl AsRef<Path>,
        options: Options,
        filesystem: ManagedFs,
        allow_catalog_fence: bool,
    ) -> Result<Self> {
        options.validate()?;
        let directory = std::path::absolute(path.as_ref()).map_err(|source| {
            Error::io(
                "absolute_database_path",
                Some(path.as_ref().to_path_buf()),
                source,
            )
        })?;
        let existed = directory.exists();
        let identity_path = directory.join(IDENTITY_FILE_NAME);
        let identity_existed = identity_path.exists();

        if !existed && !options.create_if_missing {
            return Err(Error::invalid_argument(
                "path",
                "каталог базы не существует и create_if_missing=false",
            ));
        }
        if options.error_if_exists && identity_existed {
            return Err(Error::invalid_argument(
                "path",
                "база уже существует и error_if_exists=true",
            ));
        }
        if options.read_only && !identity_existed {
            return Err(Error::invalid_argument(
                "read_only",
                "read-only открытие не создаёт новую базу",
            ));
        }

        filesystem.create_dir_all(&directory)?;
        // Все отложенные операции должны использовать один и тот же путь,
        // независимо от смены текущего рабочего каталога приложения.
        let directory = std::fs::canonicalize(&directory).map_err(|source| {
            Error::io("canonicalize_database", Some(directory.clone()), source)
        })?;
        let lock = filesystem.lock_exclusive(&directory.join(LOCK_FILE_NAME))?;
        if !directory.join(IDENTITY_FILE_NAME).exists() {
            for path in filesystem.list_dir(&directory)? {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if name == CURRENT_FILE_NAME
                    || name == crate::retirement_journal::JOURNAL_NAME
                    || forgedb_manifest::parse_manifest_file_name(name).is_some()
                    || forgedb_wal::parse_wal_file_name(name).is_some()
                    || forgedb_sstable::parse_sst_file_name(name).is_some()
                {
                    return Err(Error::corruption(
                        "IDENTITY",
                        "IDENTITY отсутствует при существующем persisted storage",
                    ));
                }
            }
        }
        let storage_identity = if directory.join(IDENTITY_FILE_NAME).exists() {
            let identity = forgedb_fs::read_storage_identity(&filesystem, &directory)?;
            if identity.catalog_transaction.is_some() {
                if !allow_catalog_fence {
                    return Err(Error::UnsupportedFormat {
                        component: "catalog transaction fence",
                        found: 2,
                        minimum_supported: 1,
                        maximum_supported: 1,
                    });
                }
                if options.read_only {
                    return Err(Error::Busy {
                        reason: "catalog recovery requires a writable open".to_owned(),
                    });
                }
            }
            identity
        } else {
            forgedb_fs::StorageIdentity {
                database: if options.read_only {
                    read_identity(&filesystem, &directory)?
                } else {
                    load_or_create_identity(&filesystem, &directory)?
                },
                catalog_transaction: None,
                range_generation: None,
            }
        };
        let identity = storage_identity.database;
        let limits = options.limits()?;
        let ranges = storage_identity
            .range_generation
            .map(|generation| {
                native_ranges::load_ranges(
                    &filesystem,
                    &directory,
                    identity,
                    generation,
                    &limits,
                    options.read_only,
                )
            })
            .transpose()?;
        let journal = read_journal(&filesystem, &directory, identity)?;

        let current_exists = directory.join(CURRENT_FILE_NAME).exists();
        let (manifest_writer, manifest, _) = if current_exists {
            let opened = open_manifest(
                &filesystem,
                &directory,
                identity,
                &limits,
                options.read_only,
            )?;
            (opened.writer, opened.state, opened.replay)
        } else if options.read_only {
            return Err(Error::UnsupportedFormat {
                component: "CURRENT/MANIFEST",
                found: 0,
                minimum_supported: 1,
                maximum_supported: 1,
            });
        } else {
            let (writer, state) = create_manifest(&filesystem, &directory, identity, 1, &limits)?;
            (Some(writer), state, Default::default())
        };

        if journal
            .keys()
            .any(|number| *number >= manifest.next_file_number)
        {
            return Err(Error::corruption(
                "retirement journal",
                "record exceeds MANIFEST allocation frontier",
            ));
        }
        require_manifest_wal(&filesystem, &directory, manifest.log_number, "current WAL")?;
        if let Some(previous_log_number) = manifest.previous_log_number {
            require_manifest_wal(&filesystem, &directory, previous_log_number, "previous WAL")?;
        }

        let mut recovered_last = manifest.last_sequence;
        let mut wal_floor = crate::recovery_plan::sst_sequence_floor(&manifest);
        let pending_flush = recover_previous_wal(
            &filesystem,
            &directory,
            identity,
            &manifest,
            &limits,
            options.memtable_size,
            &mut wal_floor,
        )?;
        recovered_last = maximum_sequence(recovered_last, wal_floor);

        let mut mutable =
            MvccMemTable::with_budget(filesystem.0.as_ref().map(|r| Arc::clone(&r.memtables)));
        let (wal, current_summary) = if options.read_only {
            let current_path = directory.join(wal_file_name(manifest.log_number));
            let summary = replay_wal_numbered(
                &filesystem,
                &current_path,
                identity,
                manifest.log_number,
                &limits,
                |batch| {
                    crate::recovery_plan::check_wal_sequence(&batch, wal_floor)?;
                    apply_replayed_batch(&mut mutable, batch, &limits, options.memtable_size)
                },
            )?;
            (None, summary)
        } else {
            let (writer, summary) = open_wal_numbered(
                &filesystem,
                &directory,
                identity,
                manifest.log_number,
                &limits,
                |batch| {
                    crate::recovery_plan::check_wal_sequence(&batch, wal_floor)?;
                    apply_replayed_batch(&mut mutable, batch, &limits, options.memtable_size)
                },
            )?;
            (Some(writer), summary)
        };
        recovered_last = maximum_sequence(recovered_last, current_summary.last_sequence);

        let version = Arc::new(VersionSet::open_managed(
            &directory,
            identity,
            &manifest,
            &limits,
            options.level_count,
            options.max_compaction_bytes,
            (options.block_cache_size, options.table_cache_capacity),
            &filesystem,
        )?);
        let inventory = inventory_for(version.as_ref(), &manifest)?;
        if !inventory.blockers.is_empty() {
            return Err(Error::corruption(
                "file inventory",
                inventory.blockers.join("; "),
            ));
        }
        recovered_last = maximum_sequence(
            recovered_last,
            ranges.as_ref().and_then(|ranges| ranges.version.frontier),
        );
        let next_sequence = match recovered_last {
            Some(last) => last.checked_next()?,
            None => SequenceNumber::FIRST,
        };

        Ok(Self {
            directory,
            filesystem,
            identity,
            handle_id: DatabaseId::random(),
            options,
            compress_tables: AtomicBool::new(false),
            state: Mutex::new(DatabaseState {
                mutable,
                ranges,
                pending_flush,
                flush_in_progress: false,
                wal,
                pitr: None,
                manifest_writer,
                manifest,
                version,
                retired_sstables: Vec::new(),
                maintenance_stats: MaintenanceStats::default(),
                next_sequence,
                last_sequence: recovered_last,
                fatal_write_error: None,
                lock: Some(Arc::new(lock)),
            }),
            snapshots: Arc::new(SnapshotRegistry::default()),
            closed: AtomicBool::new(false),
            recovery_required: AtomicBool::new(false),
        })
    }
}

fn recover_previous_wal(
    filesystem: &ManagedFs,
    directory: &Path,
    identity: DatabaseId,
    manifest: &ManifestState,
    limits: &Limits,
    memory_limit: usize,
    wal_floor: &mut Option<SequenceNumber>,
) -> Result<Option<PendingFlush>> {
    let Some(previous_log_number) = manifest.previous_log_number else {
        return Ok(None);
    };
    let table_file_number = manifest
        .log_number
        .checked_sub(1)
        .filter(|number| *number != 0)
        .ok_or_else(|| {
            Error::corruption(
                "flush recovery",
                "current WAL не позволяет восстановить table file number",
            )
        })?;
    if table_file_number <= previous_log_number {
        return Err(Error::corruption(
            "flush recovery",
            "table file number не новее previous WAL",
        ));
    }

    let mut immutable =
        MvccMemTable::with_budget(filesystem.0.as_ref().map(|r| Arc::clone(&r.memtables)));
    let previous_path = directory.join(wal_file_name(previous_log_number));
    let summary = replay_wal_numbered(
        filesystem,
        &previous_path,
        identity,
        previous_log_number,
        limits,
        |batch| {
            crate::recovery_plan::check_wal_sequence(&batch, *wal_floor)?;
            apply_replayed_batch(&mut immutable, batch, limits, memory_limit)
        },
    )?;
    *wal_floor = maximum_sequence(*wal_floor, summary.last_sequence);
    Ok(Some(PendingFlush {
        memtable: Arc::new(immutable),
        old_log_number: previous_log_number,
        table_file_number,
    }))
}

fn apply_replayed_batch(
    memtable: &mut MvccMemTable,
    wal_batch: WalBatch,
    limits: &Limits,
    memory_limit: usize,
) -> Result<()> {
    let prepared = memtable.prepare(
        wal_batch.sequence_start,
        &wal_batch.batch,
        limits,
        memory_limit,
    )?;
    memtable.apply(prepared)?;
    Ok(())
}

fn maximum_sequence(
    left: Option<SequenceNumber>,
    right: Option<SequenceNumber>,
) -> Option<SequenceNumber> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn require_manifest_wal(
    filesystem: &ManagedFs,
    directory: &Path,
    file_number: u64,
    role: &'static str,
) -> Result<()> {
    let path = directory.join(wal_file_name(file_number));
    match filesystem.open_sequential(&path) {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            Err(Error::corruption(
                role,
                format!("MANIFEST ссылается на отсутствующий WAL {}", path.display()),
            ))
        }
        Err(error) => Err(error),
    }
}
