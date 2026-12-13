//! Политика применяется к целым сегментам.
use std::fs;
use std::path::Path;

use forgedb_fs::FileSystem;

use super::{Head, PitrLimits, PitrReport, PitrTarget, Timeline, codec::Layout, corrupt};
use crate::archive::temporary_path;
use crate::incremental::{
    create, directory, generation_dir, regular_size, sha256::Sha256, stored_path,
};
use crate::managed_fs::ManagedFs;
use crate::{DatabaseId, Error, Limits, Options, Result};

/// Один непустой сегмент. Номера точек сохраняются после очистки.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PitrSegment {
    pub first_point: u64,
    pub last_point: u64,
    pub first_unix_ms: u64,
    pub last_unix_ms: u64,
    /// Длина записей без заголовка сегмента.
    pub bytes: u64,
}

/// Описание проверенного архива с ротацией.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PitrSegments {
    pub base_point: u64,
    pub segment_points: u64,
    pub segments: Vec<PitrSegment>,
    pub report: PitrReport,
}

/// Оставить не менее keep_segments последних непустых сегментов.
/// При заданной дате удалять только сегменты строго старше неё.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PitrRetention {
    pub keep_segments: usize,
    pub before_unix_ms: Option<u64>,
}

/// План привязан к конкретному HEAD. При любом изменении нужна повторная проверка.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PitrPrunePlan {
    pub base_point: u64,
    pub new_base_point: u64,
    pub latest_point: u64,
    pub remove_segments: usize,
    pub keep_segments: usize,
    /// Объём записей без заголовков. Размер новой базовой копии сюда не входит.
    pub remove_log_bytes: u64,
    policy: PitrRetention,
    head: Head,
}

impl PitrPrunePlan {
    /// Отпечаток версии архива и обоих условий хранения для сверки с предварительным расчётом.
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"ForgeDB PITR prune V2");
        hash.update(&self.head.encode());
        hash.update(&(self.policy.keep_segments as u64).to_le_bytes());
        if let Some(ms) = self.policy.before_unix_ms {
            hash.update(&ms.to_le_bytes());
        }
        hash.finish()
    }
}

fn segmented(head: Head) -> Result<Layout> {
    head.layout.ok_or_else(|| {
        Error::invalid_argument(
            "archive",
            "для ротации создайте новый архив с --segment-points",
        )
    })
}

impl Timeline<'_> {
    fn inventory(&self, limits: &Limits) -> Result<PitrSegments> {
        let layout = segmented(self.head)?;
        let mut segments = Vec::with_capacity(self.streams.segments.len());
        let mut first = None;
        let mut previous_bytes = 0;
        let report = self.walk(limits, PitrTarget::Latest, |point, _| {
            let start = *first.get_or_insert(point);
            let segment = self
                .streams
                .segments
                .get(segments.len())
                .ok_or_else(|| corrupt("нет сегмента для точки"))?;
            if point.number == segment.end_point {
                segments.push(PitrSegment {
                    first_point: start.number,
                    last_point: point.number,
                    first_unix_ms: start.unix_ms,
                    last_unix_ms: point.unix_ms,
                    bytes: segment.end_bytes - previous_bytes,
                });
                first = None;
                previous_bytes = segment.end_bytes;
            }
            Ok(())
        })?;
        Ok(PitrSegments {
            base_point: layout.base_point,
            segment_points: layout.points,
            segments,
            report,
        })
    }

    fn plan(&self, policy: PitrRetention, limits: &Limits) -> Result<PitrPrunePlan> {
        if policy.keep_segments == 0 {
            return Err(Error::invalid_argument(
                "keep_segments",
                "нужно сохранить хотя бы один сегмент",
            ));
        }
        let inventory = self.inventory(limits)?;
        if inventory.report.unsealed_bytes != 0 {
            return Err(corrupt(
                "есть незавершённый пакет, откройте источник с --pitr для сверки",
            ));
        }
        let count = inventory.segments.len();
        let remove = inventory
            .segments
            .iter()
            .take(count.saturating_sub(policy.keep_segments))
            .take_while(|s| policy.before_unix_ms.is_none_or(|t| s.last_unix_ms < t))
            .count();
        let expired = &inventory.segments[..remove];
        Ok(PitrPrunePlan {
            base_point: inventory.base_point,
            new_base_point: expired
                .last()
                .map_or(inventory.base_point, |s| s.last_point),
            latest_point: inventory.report.point,
            remove_segments: remove,
            keep_segments: count - remove,
            remove_log_bytes: expired.iter().map(|s| s.bytes).sum(),
            policy,
            head: self.head,
        })
    }

    // Only delete paths derived from a checked INDEX and the verified prefix.
    // Unknown files in BASE, abandoned stages and unrelated root entries survive.
    fn reclaim(&self, count: usize) -> Result<()> {
        let old = self.head.base_path(&self.root);
        let generation = generation_dir(&old, 1);
        for segment in self.streams.segments.iter().take(count) {
            self.io.remove_file(&segment.path)?;
        }
        for entry in &self.base.files {
            self.io.remove_file(&stored_path(&old, entry))?;
        }
        self.io.remove_file(&generation.join("INDEX"))?;
        for dir in [generation, old] {
            match fs::remove_dir(&dir) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => (),
                Err(e) => return Err(Error::io("remove_old_pitr_base", Some(dir), e)),
            }
        }
        self.io.sync_directory(&self.root)
    }
}

/// Сверяет базовый срез, все подтверждённые сегменты и возвращает их границы.
pub fn list_pitr_segments(
    archive: impl AsRef<Path>,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrSegments> {
    let io = ManagedFs::default();
    Timeline::open(&io, archive.as_ref(), limits)?.inventory(&options.limits()?)
}

/// Рассчитывает очистку PITR V2 без изменения файлов.
pub fn plan_pitr_prune(
    archive: impl AsRef<Path>,
    policy: PitrRetention,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrPrunePlan> {
    let io = ManagedFs::default();
    Timeline::open(&io, archive.as_ref(), limits)?.plan(policy, &options.limits()?)
}

/// Под эксклюзивной блокировкой повторно проверяет сохранённый план, строит
/// новый срез и только после его публикации удаляет заменённые файлы.
pub fn apply_pitr_prune(
    archive: impl AsRef<Path>,
    plan: &PitrPrunePlan,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrReport> {
    prune(
        &ManagedFs::default(),
        archive.as_ref(),
        plan,
        options,
        limits,
    )
}

pub(super) fn prune(
    io: &ManagedFs,
    archive: &Path,
    plan: &PitrPrunePlan,
    options: Options,
    limits: PitrLimits,
) -> Result<PitrReport> {
    let root = directory(archive)?;
    let path = root.join("PITR-LOCK");
    regular_size(&path)?;
    let _lock = io.lock_exclusive(&path)?;
    let live = Timeline::open(io, &root, limits)?;
    let wal = options.limits()?;
    if &live.plan(plan.policy, &wal)? != plan {
        return Err(Error::invalid_argument(
            "plan",
            "план изменён или устарел, повторите расчёт",
        ));
    }
    let latest = live.walk(&wal, PitrTarget::Latest, |_, _| Ok(()))?;
    if plan.remove_segments == 0 {
        return Ok(latest);
    }
    let (cut, boundary) =
        live.select(&wal, PitrTarget::Point(plan.new_base_point), |_, _| Ok(()))?;
    let layout = segmented(cut)?;
    if cut.bytes != plan.remove_log_bytes || !cut.point.is_multiple_of(layout.points) {
        return Err(corrupt("очистка должна завершаться на границе сегмента"));
    }
    let mut next = Head {
        layout: Some(Layout {
            points: layout.points,
            base_point: cut.point,
            seed: cut.digest,
            id: DatabaseId::random(),
        }),
        start: cut.time,
        bytes: live.head.bytes - cut.bytes,
        ..live.head
    };
    let base = next.base_path(&root);
    let work = temporary_path(&base, "rebase")?;
    fs::create_dir(&work).map_err(|e| Error::io("create_rebase", Some(work.clone()), e))?;
    let result = (|| {
        live.assemble(&work, &boundary, options.clone(), limits, true)?;
        create(io, &work, &base, 1, options, limits.base)
    })();
    let cleanup = io.remove_stage(&work);
    next.base = result?.manifest_sha256;
    cleanup?;

    // Check both the new base and every retained record before making HEAD visible.
    let candidate = Timeline::from_head(io, root.clone(), next, limits)?;
    let report = candidate.walk(&wal, PitrTarget::Latest, |_, _| Ok(()))?;
    if candidate.base.families != boundary.families
        || report.families != latest.families
        || report.unsealed_bytes != 0
        || Head::load(io, &root, limits)? != live.head
    {
        return Err(corrupt("новая история не совпадает с исходной"));
    }
    next.publish(io, &root)?;
    // After rename even a directory-sync failure must never roll back HEAD.
    if let Err(error) = live.reclaim(plan.remove_segments) {
        return Err(Error::io(
            "reclaim_pitr",
            Some(root),
            std::io::Error::other(format!(
                "новый HEAD опубликован, старые файлы удалены не полностью. {error}"
            )),
        ));
    }
    Ok(report)
}
