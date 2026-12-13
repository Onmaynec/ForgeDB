use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use forgedb_fs::{FileSystem, WritableFile};
use forgedb_wal::{WAL_FRAME_HEADER_SIZE, WalCodec};

use super::{Head, PitrLimits, PitrTarget, Timeline, advance, codec, corrupt, horizons, now_ms};
use crate::incremental::{directory, limit, regular_size};
use crate::managed_fs::{ManagedFile, ManagedFs, ManagedLock};
use crate::{
    ColumnFamilies, ColumnFamilyId, DatabaseId, Error, Limits, Options, Result, SequenceNumber,
    WriteBatch,
};

impl ColumnFamilies {
    /// Подключает непрерывное архивирование к существующему каталогу.
    /// Требуется архив от [crate::create_pitr_archive] и неизменный набор семейств.
    /// Все записи выполняются через этот handle с `WriteOptions::sync()`.
    /// Обычный open не архивирует и не возобновляет историю.
    pub fn open_with_pitr(
        source: impl AsRef<Path>,
        archive: impl AsRef<Path>,
        options: Options,
        limits: PitrLimits,
    ) -> Result<Self> {
        open(
            ManagedFs::default(),
            source.as_ref(),
            archive.as_ref(),
            options,
            limits,
        )
    }
}

pub(super) fn open(
    io: ManagedFs,
    source: &Path,
    archive: &Path,
    mut options: Options,
    limits: PitrLimits,
) -> Result<ColumnFamilies> {
    if options.read_only {
        return Err(Error::ReadOnly);
    }
    options.create_if_missing = false;
    options.error_if_exists = false;
    options.validate()?;
    let source = directory(source)?;
    let root = directory(archive)?;
    if source.starts_with(&root) || root.starts_with(&source) {
        return Err(Error::invalid_argument(
            "pitr",
            "источник и архив должны быть раздельными",
        ));
    }
    let path = root.join("PITR-LOCK");
    regular_size(&path)?;
    let lock = io.lock_exclusive(&path)?;
    let timeline = Timeline::open(&io, &root, limits)?;
    let wal_limits = options.limits()?;
    let mut report = timeline.walk(&wal_limits, PitrTarget::Latest, |_, _| Ok(()))?;
    let group = ColumnFamilies::open_managed(&source, options, io.clone())?;
    timeline.check_registry(&source)?;
    let snapshot = group.snapshot_all_bounded(limits.base.max_families)?;
    let actual = horizons(&snapshot)?;
    let mut head = timeline.head;
    let path = root.join("STREAM");
    if report.unsealed_bytes != 0 {
        // Only one batch can be in flight under the shared archive mutex.
        limit(
            "pitr_tail_bytes",
            codec::OVERHEAD + WAL_FRAME_HEADER_SIZE as u64 + wal_limits.max_batch_size as u64,
            report.unsealed_bytes,
        )?;
        if actual == report.families {
            // Crash before the local WAL made a complete batch durable.
            io.truncate_file(&path, head.bytes)?;
        } else {
            // A local WAL append can survive even if HEAD was never advanced.
            // Never infer its contents or timestamp from sequence numbers alone.
            let mut reader = io.open_sequential(&path)?;
            reader
                .seek(SeekFrom::Start(head.bytes))
                .map_err(|e| Error::io("seek_pitr_tail", Some(path.clone()), e))?;
            let (next, point, frame) = head.read_record(&mut reader, timeline.size, &wal_limits)?;
            limit("pitr_points", limits.max_points, next.point)?;
            advance(&mut report.families, point)?;
            if next.bytes != timeline.size || actual != report.families {
                return Err(corrupt("неподтверждённая запись расходится с источником"));
            }
            snapshot
                .entry(point.family)?
                .1
                .confirm_pending_pitr(&frame)?;
            next.publish(&io, &root)?;
            head = next;
        }
    }
    if actual != report.families {
        return Err(corrupt(
            "источник не совпадает с архивом по UUID или sequence, создайте новый архив",
        ));
    }
    let stream = io.open_appendable(&path)?;
    let writer = Arc::new(Mutex::new(Writer {
        io,
        root,
        stream,
        head,
        limits,
        failed: false,
        _lock: lock,
    }));
    group.pin_pitr_catalog()?;
    for family in actual {
        snapshot.entry(family.id)?.1.attach_pitr(Binding {
            family: family.id,
            id: family.database_id,
            writer: Arc::clone(&writer),
        })?;
    }
    drop(snapshot);
    Ok(group)
}

#[derive(Debug)]
struct Writer {
    io: ManagedFs,
    root: PathBuf,
    stream: ManagedFile,
    head: Head,
    limits: PitrLimits,
    failed: bool,
    _lock: ManagedLock,
}

#[derive(Debug)]
pub(crate) struct Binding {
    family: ColumnFamilyId,
    id: DatabaseId,
    writer: Arc<Mutex<Writer>>,
}

impl Binding {
    // Lock order: owning family's state -> shared archive. Do not enter
    // another family here. Only the local WAL callback may run under this lock.
    pub(crate) fn append(
        &self,
        start: SequenceNumber,
        batch: &WriteBatch,
        limits: &Limits,
        local: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| corrupt("ошибка блокировки архива"))?;
        if writer.failed {
            return Err(Error::BackgroundFailure {
                component: "PITR",
                reason: "закройте и повторно откройте архив".into(),
            });
        }
        let frame = WalCodec::encode_frame(start, batch, limits)?;
        let (next, prefix) =
            writer
                .head
                .prepare(now_ms()?, self.family, self.id, &frame, writer.limits)?;
        // Fail closed on any subsequent error until reopen reconciles STREAM
        // with the recovered local WAL. The live memtable is still unchanged.
        writer.failed = true;
        if regular_size(&writer.root.join("STREAM"))? != writer.head.bytes {
            return Err(corrupt("изменён размер открытого потока PITR"));
        }
        writer
            .stream
            .write_all(&prefix)
            .and_then(|_| writer.stream.write_all(&frame))
            .and_then(|_| writer.stream.write_all(&next.digest))
            .map_err(|e| Error::io("append_pitr", Some(writer.root.join("STREAM")), e))?;
        drop(frame);
        writer
            .stream
            .sync_all()
            .map_err(|e| Error::io("sync_pitr", Some(writer.root.join("STREAM")), e))?;
        local()?;
        next.publish(&writer.io, &writer.root)?;
        writer.head = next;
        writer.failed = false;
        Ok(())
    }
}
