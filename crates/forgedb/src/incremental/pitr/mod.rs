//! Восстановление по общему порядку подтверждённых пакетов нескольких семейств.
mod codec;
#[cfg(test)]
mod tests;
mod writer;
pub(crate) use writer::Binding;

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use forgedb_fs::{FileSystem, WritableFile};
use forgedb_wal::WalBatch;

use super::index::Index;
use super::{
    check_file, directory, limit, load_chain, readonly, regular_size, restore_into, stored_path,
};
use crate::column_families::{REGISTRY_NAME, family_path, registry_dir};
use crate::managed_fs::ManagedFs;
use crate::physical_checkpoint::{LiveFile, stage_directory};
use crate::{
    CheckpointFamily, CheckpointLimits, ColumnFamilies, ColumnFamilyId, DatabaseId, Error, Limits,
    Options, Result, SequenceNumber, VerifyOptions, WriteOptions,
};
use codec::Head;

/// Ограничения базового среза и отдельного журнала PITR.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PitrLimits {
    pub base: CheckpointLimits,
    pub max_points: u64,
    pub max_log_bytes: u64,
}

impl Default for PitrLimits {
    fn default() -> Self {
        Self {
            base: CheckpointLimits::default(),
            max_points: 10_000_000,
            max_log_bytes: 1 << 40,
        }
    }
}

/// Включительная граница восстановления. Нулевой точке соответствует базовый срез.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PitrTarget {
    Latest,
    Point(u64),
    /// Включить все пакеты с сохранённой меткой не позже заданной миллисекунды.
    UnixMillis(u64),
    /// Конец пакета конкретного семейства. Середина пакета запрещена.
    Sequence(ColumnFamilyId, u64),
}

/// Одна атомарная точка без ключей и значений.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PitrPoint {
    pub number: u64,
    pub unix_ms: u64,
    pub family: ColumnFamilyId,
    pub database_id: DatabaseId,
    pub first_sequence: u64,
    pub last_sequence: u64,
}

/// Проверенная граница и вектор sequence всех семейств.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PitrReport {
    pub point: u64,
    pub unix_ms: u64,
    pub base_unix_ms: u64,
    pub committed_bytes: u64,
    /// Данные после HEAD не входят в выбранный срез.
    pub unsealed_bytes: u64,
    pub families: Vec<CheckpointFamily>,
}

fn corrupt(reason: &str) -> Error {
    Error::corruption("PITR", reason)
}

fn now_ms() -> Result<u64> {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::invalid_argument("clock", "время до Unix epoch"))?
        .as_millis();
    u64::try_from(ms).map_err(|_| Error::invalid_argument("clock", "переполнение времени"))
}

/// Создаёт независимую полную копию закрытого источника и пустой архив.
/// Для последующих записей открывайте источник через [ColumnFamilies::open_with_pitr].
pub fn create_pitr_archive(
    source: impl AsRef<Path>,
    archive: impl AsRef<Path>,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrReport> {
    let io = ManagedFs::default();
    let source = directory(source.as_ref())?;
    stage_directory(&source, archive.as_ref(), &io, "pitr-init", |stage| {
        let report = super::create(&io, &source, &stage.join("BASE"), 1, options, limits.base)?;
        let stream = stage.join("STREAM");
        let file = io.create_new_writable(&stream)?;
        file.sync_all()
            .map_err(|e| Error::io("sync_pitr_stream", Some(stream), e))?;
        drop(file);
        let lock = stage.join("PITR-LOCK");
        io.create_new_writable(&lock)?
            .sync_all()
            .map_err(|e| Error::io("sync_pitr_lock", Some(lock), e))?;
        let head = Head::first(report.manifest_sha256, now_ms()?);
        head.publish(&io, stage)?;
        let timeline = Timeline::open(&io, stage, limits)?;
        if head != timeline.head {
            return Err(corrupt("изменился HEAD начального среза"));
        }
        Ok(timeline.report(head, timeline.base.families.clone()))
    })
}

/// Сверяет базовый срез и весь подтверждённый префикс журнала без открытия источника.
pub fn inspect_pitr(
    archive: impl AsRef<Path>,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrReport> {
    let io = ManagedFs::default();
    let timeline = Timeline::open(&io, archive.as_ref(), limits)?;
    timeline.walk(&options.limits()?, PitrTarget::Latest, |_, _| Ok(()))
}

/// Возвращает до 4096 следующих точек строго после `after`. Проверяет всю цепочку.
pub fn list_pitr_points(
    archive: impl AsRef<Path>,
    after: u64,
    count: usize,
    options: Options,
    limits: PitrLimits,
) -> Result<Vec<PitrPoint>> {
    if !(1..=4096).contains(&count) {
        return Err(Error::invalid_argument("count", "ожидается 1..=4096"));
    }
    let io = ManagedFs::default();
    let timeline = Timeline::open(&io, archive.as_ref(), limits)?;
    let mut points = Vec::with_capacity(count);
    timeline.walk(&options.limits()?, PitrTarget::Latest, |point, _| {
        if point.number > after && points.len() < count {
            points.push(point);
        }
        Ok(())
    })?;
    Ok(points)
}

/// Собирает базовый срез и воспроизводит целые пакеты в новом каталоге.
/// Публикует только после проверки всех семейств и повторного открытия.
pub fn restore_pitr(
    archive: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    target: PitrTarget,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrReport> {
    let io = ManagedFs::default();
    let timeline = Timeline::open(&io, archive.as_ref(), limits)?;
    let wal_limits = options.limits()?;
    let selected = timeline.walk(&wal_limits, target, |_, _| Ok(()))?;
    stage_directory(
        &timeline.root,
        destination.as_ref(),
        &io,
        "pitr-restore",
        |stage| {
            restore_into(
                &io,
                &timeline.root.join("BASE"),
                &timeline.base,
                stage,
                options.clone(),
                limits.base,
            )?;
            {
                let group = ColumnFamilies::open(
                    stage,
                    Options {
                        read_only: false,
                        create_if_missing: false,
                        error_if_exists: false,
                        ..options.clone()
                    },
                )?;
                timeline.walk(&wal_limits, target, |point, frame| {
                    group.write(point.family, frame.batch, WriteOptions::sync())
                })?;
                group.close()?;
            }
            let restored = ColumnFamilies::open(stage, readonly(options))?;
            let snapshot = restored.snapshot_all_bounded(limits.base.max_families)?;
            if horizons(&snapshot)? != selected.families {
                return Err(corrupt("расхождение UUID или sequence после replay"));
            }
            for info in snapshot.families() {
                restored.verify(info.id, VerifyOptions::deep())?;
                if info.id != ColumnFamilyId::DEFAULT {
                    io.sync_directory(&family_path(stage, info.id.get()))?;
                }
            }
            drop(snapshot);
            restored.close()?;
            if timeline
                .base
                .entry((ColumnFamilyId::DEFAULT, LiveFile::Registry))
                .is_some()
            {
                io.sync_directory(&registry_dir(stage))?;
            }
            Ok(selected)
        },
    )
}

fn horizons(snapshot: &crate::ColumnFamiliesSnapshot) -> Result<Vec<CheckpointFamily>> {
    snapshot
        .families()
        .map(|info| {
            let (_, _, view) = snapshot.entry(info.id)?;
            Ok(CheckpointFamily {
                id: info.id,
                database_id: view.database_id(),
                sequence: view.sequence(),
            })
        })
        .collect()
}

fn advance(families: &mut [CheckpointFamily], point: PitrPoint) -> Result<()> {
    let index = families
        .binary_search_by_key(&point.family, |f| f.id)
        .map_err(|_| corrupt("неизвестное семейство"))?;
    let family = &mut families[index];
    if family.database_id != point.database_id
        || family
            .sequence
            .map_or(0, SequenceNumber::get)
            .checked_add(1)
            != Some(point.first_sequence)
    {
        return Err(corrupt("UUID, разрыв или перекрытие sequence"));
    }
    family.sequence = Some(SequenceNumber::new(point.last_sequence)?);
    Ok(())
}

struct Timeline<'a> {
    io: &'a ManagedFs,
    root: PathBuf,
    base: Index,
    head: Head,
    size: u64,
}

impl<'a> Timeline<'a> {
    fn open(io: &'a ManagedFs, archive: &Path, limits: PitrLimits) -> Result<Self> {
        let root = directory(archive)?;
        let head = Head::load(io, &root, limits)?;
        let size = regular_size(&root.join("STREAM"))?;
        if size < head.bytes {
            return Err(corrupt("утрачены подтверждённые записи"));
        }
        limit("pitr_log_bytes", limits.max_log_bytes, size)?;
        let repo = directory(&root.join("BASE"))?;
        let base = load_chain(io, &repo, 1, limits.base)?;
        if base.digest != head.base {
            return Err(corrupt("чужой базовый срез"));
        }
        for entry in &base.files {
            check_file(io, &stored_path(&repo, entry), entry)?;
        }
        Ok(Self {
            io,
            root,
            base,
            head,
            size,
        })
    }

    fn report(&self, boundary: Head, families: Vec<CheckpointFamily>) -> PitrReport {
        PitrReport {
            point: boundary.point,
            unix_ms: boundary.time,
            base_unix_ms: boundary.start,
            committed_bytes: boundary.bytes,
            unsealed_bytes: self.size - self.head.bytes,
            families,
        }
    }

    // Validate the entire declared prefix, even when restoring an earlier point.
    // Keep at most two family vectors and one decoded batch at a time.
    fn walk(
        &self,
        limits: &Limits,
        target: PitrTarget,
        mut apply: impl FnMut(PitrPoint, WalBatch) -> Result<()>,
    ) -> Result<PitrReport> {
        limits.validate()?;
        let mut current = Head::first(self.base.digest, self.head.start);
        let mut families = self.base.families.clone();
        let mut selected = match target {
            PitrTarget::Point(n) if n > self.head.point => {
                return Err(Error::invalid_argument(
                    "point",
                    "точка за пределами архива",
                ));
            }
            PitrTarget::UnixMillis(ms) if !(current.start..=self.head.time).contains(&ms) => {
                return Err(Error::invalid_argument(
                    "time_ms",
                    "метка вне подтверждённого интервала",
                ));
            }
            PitrTarget::Point(0) => Some(self.report(current, families.clone())),
            PitrTarget::Sequence(id, seq)
                if families
                    .iter()
                    .any(|f| f.id == id && f.sequence.map_or(0, SequenceNumber::get) == seq) =>
            {
                Some(self.report(current, families.clone()))
            }
            _ => None,
        };
        let mut reader = BufReader::new(self.io.open_sequential(&self.root.join("STREAM"))?);
        while current.bytes < self.head.bytes {
            let (next, point, frame) = current.read_record(&mut reader, self.head.bytes, limits)?;
            if let PitrTarget::UnixMillis(ms) = target
                && point.unix_ms > ms
                && selected.is_none()
            {
                selected = Some(self.report(current, families.clone()));
            }
            advance(&mut families, point)?;
            if selected.is_none() {
                apply(point, frame)?;
                if target == PitrTarget::Point(point.number)
                    || target == PitrTarget::Sequence(point.family, point.last_sequence)
                {
                    selected = Some(self.report(next, families.clone()));
                }
            }
            current = next;
        }
        if current != self.head {
            return Err(corrupt("граница или хеш потока не совпадает с HEAD"));
        }
        match (selected, target) {
            (Some(report), _) => Ok(report),
            (None, PitrTarget::Sequence(..)) => Err(Error::invalid_argument(
                "sequence",
                "нужна граница полного пакета семейства",
            )),
            _ => Ok(self.report(current, families)),
        }
    }

    fn check_registry(&self, source: &Path) -> Result<()> {
        let path = registry_dir(source).join(REGISTRY_NAME);
        if let Some(entry) = self
            .base
            .entry((ColumnFamilyId::DEFAULT, LiveFile::Registry))
        {
            check_file(self.io, &path, entry)
        } else if path
            .try_exists()
            .map_err(|e| Error::io("pitr_registry", Some(path), e))?
        {
            Err(corrupt("изменён каталог семейств"))
        } else {
            Ok(())
        }
    }
}
