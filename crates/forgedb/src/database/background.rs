//! Ограниченный планировщик обслуживания. Один worker на writable open:
//! persisted MANIFEST поддерживает только current/previous WAL и одну установку.
use super::*;
use std::num::NonZeroU64;
use std::sync::Condvar;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CANCELLED: &str = "фоновая задача отменена до установки результата";

/// Дополнительные параметры явно включаемого фонового режима.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BackgroundOptions {
    /// Логический бюджет фонового I/O в байтах/с; None отключает ограничение.
    /// Это pacing оценок input/output bytes, а не лимит физического диска.
    pub io_bytes_per_second: Option<NonZeroU64>,
}

/// Вид выполняемой фоновой работы.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackgroundTask {
    /// Установка immutable memtable.
    Flush,
    /// Один leveled compaction plan.
    Compaction,
}

/// Моментальный снимок очереди и накопленные счётчики одного open handle.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BackgroundStats {
    /// Не более одного coalesced flush request.
    pub queued_flush: bool,
    /// Не более одного coalesced compaction request.
    pub queued_compaction: bool,
    /// Текущая задача; одновременно выполняется не более одной.
    pub running: Option<BackgroundTask>,
    /// Число завершённых flush jobs.
    pub completed_flushes: u64,
    /// Число установленных compaction plans.
    pub completed_compactions: u64,
    /// Отменённые задачи (включая снятые с очереди).
    pub cancelled_tasks: u64,
    /// Ошибки worker, после которых новые записи отклоняются до retry/reopen.
    pub failures: u64,
    /// Число ожиданий записи из-за hard pressure.
    pub write_stalls: u64,
    /// Сумма допущенных оценок I/O bytes (не physical bytes).
    pub io_bytes_charged: u64,
    /// Максимальная оценка resident merge entries/indices/chunk в байтах.
    pub peak_merge_bytes: u64,
    /// Число best-effort GC ошибок; compaction при этом уже установлена.
    pub cleanup_failures: u64,
    /// Последняя ошибка best-effort GC.
    pub last_cleanup_error: Option<String>,
    /// Последняя ошибка незавершённой фоновой работы.
    pub last_error: Option<String>,
    /// Worker остановлен либо запрошен shutdown.
    pub stopped: bool,
}

#[derive(Debug, Default)]
struct QueueState {
    stats: BackgroundStats,
    pausing: bool,
    #[cfg(test)]
    pause_before_install: bool,
    #[cfg(test)]
    reached_before_install: bool,
}

/// Worker не удерживает Arc<BackgroundOwner>, поэтому drop последнего
/// публичного/transaction handle всегда останавливает и join-ит поток.
#[derive(Debug)]
pub(super) struct Control {
    state: Mutex<QueueState>,
    changed: Condvar,
    cancelled: AtomicBool,
    options: BackgroundOptions,
}

impl Control {
    fn new(options: BackgroundOptions) -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            changed: Condvar::new(),
            cancelled: AtomicBool::new(false),
            options,
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, QueueState>) -> MutexGuard<'a, QueueState> {
        self.changed
            .wait(guard)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn check_cancel(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::Busy {
                reason: CANCELLED.into(),
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn test_pause_before_install(&self) {
        let mut state = self.lock();
        state.pause_before_install = true;
        state.reached_before_install = false;
    }

    #[cfg(test)]
    pub(super) fn test_install_reached(&self) -> bool {
        self.lock().reached_before_install
    }

    #[cfg(test)]
    pub(super) fn test_before_install(&self) -> Result<()> {
        let mut state = self.lock();
        if state.pause_before_install {
            state.reached_before_install = true;
            self.changed.notify_all();
            while !self.cancelled.load(Ordering::Acquire) {
                state = self.wait(state);
            }
            state.pause_before_install = false;
        }
        self.check_cancel()
    }

    /// Pacing выполняется вне state mutex базы и прерывается shutdown/cancel.
    /// Ожидание перед I/O резервирует оценку bytes, не держит mutex DB state.
    pub(super) fn charge(&self, bytes: u64) -> Result<()> {
        self.check_cancel()?;
        if let Some(rate) = self.options.io_bytes_per_second {
            let rate = rate.get();
            let delay = Duration::new(
                bytes / rate,
                ((u128::from(bytes % rate) * 1_000_000_000) / u128::from(rate)) as u32,
            );
            let started = Instant::now();
            let mut state = self.lock();
            loop {
                self.check_cancel()?;
                let remaining = delay.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                let (next, _) = self
                    .changed
                    .wait_timeout(state, remaining.min(Duration::from_millis(50)))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state = next;
            }
        }
        self.check_cancel()?;
        let mut state = self.lock();
        state.stats.io_bytes_charged = state.stats.io_bytes_charged.saturating_add(bytes);
        Ok(())
    }

    pub(super) fn observe_merge(&self, bytes: u64) {
        let mut state = self.lock();
        state.stats.peak_merge_bytes = state.stats.peak_merge_bytes.max(bytes);
    }

    pub(super) fn request(&self, flush: bool, compaction: bool) {
        let mut state = self.lock();
        if state.stats.stopped || state.pausing || state.stats.last_error.is_some() {
            return;
        }
        state.stats.queued_flush |= flush;
        state.stats.queued_compaction |= compaction;
        self.changed.notify_all();
    }

    fn health(state: &QueueState) -> Result<()> {
        if let Some(reason) = &state.stats.last_error {
            return Err(Error::BackgroundFailure {
                component: "maintenance",
                reason: reason.clone(),
            });
        }
        if state.stats.stopped {
            return Err(Error::Closed);
        }
        if state.pausing {
            return Err(Error::Busy {
                reason: "background cancellation in progress".into(),
            });
        }
        Ok(())
    }

    pub(super) fn ensure_healthy(&self) -> Result<()> {
        Self::health(&self.lock())
    }

    /// Под public write gate: новые writers не могут непрерывно добавлять jobs.
    pub(super) fn wait_idle(&self) -> Result<()> {
        let mut state = self.lock();
        loop {
            Self::health(&state)?;
            if !state.stats.queued_flush
                && !state.stats.queued_compaction
                && state.stats.running.is_none()
            {
                return Ok(());
            }
            state = self.wait(state);
        }
    }

    pub(super) fn wait_flush(&self) -> Result<()> {
        let mut state = self.lock();
        Self::health(&state)?;
        state.stats.write_stalls = state.stats.write_stalls.saturating_add(1);
        state.stats.queued_flush = true;
        self.changed.notify_all();
        loop {
            Self::health(&state)?;
            if !state.stats.queued_flush && state.stats.running != Some(BackgroundTask::Flush) {
                return Ok(());
            }
            state = self.wait(state);
        }
    }

    pub(super) fn stall_compaction(&self, db: &StorageEngine) -> Result<()> {
        let mut state = self.lock();
        Self::health(&state)?;
        state.stats.write_stalls = state.stats.write_stalls.saturating_add(1);
        state.stats.queued_compaction = true;
        self.changed.notify_all();
        // Не держать queue mutex при обращении к storage state (worker
        // использует queue после завершения storage lock).
        drop(state);
        loop {
            let count = db.l0_file_count()?;
            if count < db.options.l0_stop_trigger {
                return self.ensure_healthy();
            }
            let state = self.lock();
            Self::health(&state)?;
            if state.stats.running.is_none()
                && !state.stats.queued_flush
                && !state.stats.queued_compaction
            {
                drop(state);
                if db.l0_file_count()? < db.options.l0_stop_trigger {
                    return self.ensure_healthy();
                }
                return Err(Error::Busy {
                    reason: "L0 достиг stop threshold; compaction не снизила давление".into(),
                });
            }
            // Timed recheck исключает потерянное уведомление между чтением L0 и ожиданием.
            drop(
                self.changed
                    .wait_timeout(state, Duration::from_millis(20))
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }

    fn cancel_queued(state: &mut QueueState) {
        let count = u64::from(state.stats.queued_flush) + u64::from(state.stats.queued_compaction);
        state.stats.cancelled_tasks = state.stats.cancelled_tasks.saturating_add(count);
        state.stats.queued_flush = false;
        state.stats.queued_compaction = false;
    }

    /// Останавливает приём работы и отменяет активный compaction до installation.
    pub(super) fn pause(&self, stop: bool) {
        let mut state = self.lock();
        state.pausing = true;
        state.stats.stopped |= stop;
        self.cancelled.store(true, Ordering::Release);
        Self::cancel_queued(&mut state);
        self.changed.notify_all();
    }

    pub(super) fn cancel_pending(&self) -> Result<()> {
        self.pause(false);
        let mut state = self.lock();
        while state.stats.running.is_some() {
            state = self.wait(state);
        }
        state.pausing = false;
        self.cancelled.store(false, Ordering::Release);
        self.changed.notify_all();
        Self::health(&state)
    }

    pub(super) fn retry(&self, db: &StorageEngine) -> Result<()> {
        let pressure = db.background_pressure()?;
        let mut state = self.lock();
        if state.stats.stopped {
            return Err(Error::Closed);
        }
        state.stats.last_error = None;
        state.stats.queued_flush |= pressure.flush;
        state.stats.queued_compaction = true;
        self.changed.notify_all();
        Ok(())
    }

    pub(super) fn stats(&self) -> BackgroundStats {
        self.lock().stats.clone()
    }
}

#[derive(Debug)]
pub(super) struct BackgroundOwner {
    pub(super) control: Arc<Control>,
    /// Один gate для worker и явных maintenance методов. Writer не берёт
    /// этот mutex на обычном append; порядок manual: write_gate -> maintenance.
    pub(super) maintenance: Arc<Mutex<()>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl BackgroundOwner {
    pub(super) fn start(db: Arc<StorageEngine>, options: BackgroundOptions) -> Result<Arc<Self>> {
        let pressure = db.background_pressure()?;
        let control = Arc::new(Control::new(options));
        let maintenance = Arc::new(Mutex::new(()));
        // Recovery pending/pressure и уже существующий compaction debt.
        control.request(pressure.flush, true);
        let c = Arc::clone(&control);
        let gate = Arc::clone(&maintenance);
        let worker = thread::Builder::new()
            .name("forgedb-maintenance".into())
            .spawn(move || {
                let runner =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&db, &c, &gate)));
                if runner.is_err() {
                    let mut state = c.lock();
                    state.stats.last_error =
                        Some("worker завершился panic; требуется reopen".into());
                    state.stats.failures = state.stats.failures.saturating_add(1);
                    state.stats.running = None;
                    state.stats.stopped = true;
                    Control::cancel_queued(&mut state);
                    c.changed.notify_all();
                }
            })
            .map_err(|err| Error::io("spawn_maintenance_worker", None, err))?;
        Ok(Arc::new(Self {
            control,
            maintenance,
            worker: Mutex::new(Some(worker)),
        }))
    }

    pub(super) fn request_after_write(&self, db: &StorageEngine) {
        // WAL append уже подтверждён. Ошибка планировщика не превращает
        // успешную запись в неопределённый отказ. Следующая запись увидит health.
        if let Ok(pressure) = db.background_pressure() {
            self.control.request(
                pressure.flush,
                pressure.l0 >= db.options.l0_compaction_trigger,
            );
        }
    }

    pub(super) fn lock_maintenance(&self) -> Result<MutexGuard<'_, ()>> {
        self.maintenance
            .lock()
            .map_err(|_| Error::InternalInvariant {
                invariant: "I-MAINTENANCE-GATE",
                reason: "maintenance gate poisoned".into(),
            })
    }

    pub(super) fn stop(&self) -> Result<()> {
        self.control.pause(true);
        let mut handle = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(worker) = handle.take() {
            worker.join().map_err(|_| Error::BackgroundFailure {
                component: "maintenance",
                reason: "worker panic во время shutdown".into(),
            })?;
        }
        Ok(())
    }
}

impl Drop for BackgroundOwner {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run(db: &StorageEngine, control: &Control, maintenance: &Mutex<()>) {
    loop {
        // Wait for coalesced work, then claim it under the maintenance gate.
        // A queued request remains visible to barriers until it is claimed.
        {
            let mut state = control.lock();
            while !state.stats.stopped
                && (state.pausing
                    || state.stats.last_error.is_some()
                    || (!state.stats.queued_flush && !state.stats.queued_compaction))
            {
                state = control.wait(state);
            }
            if state.stats.stopped {
                return;
            }
        }
        let gate = match maintenance.lock() {
            Ok(gate) => gate,
            Err(_) => {
                let mut state = control.lock();
                state.stats.last_error = Some("maintenance gate poisoned".into());
                state.stats.stopped = true;
                state.stats.failures = state.stats.failures.saturating_add(1);
                Control::cancel_queued(&mut state);
                control.changed.notify_all();
                return;
            }
        };
        let pressure = db.background_pressure();
        let task = {
            let mut state = control.lock();
            if state.stats.stopped {
                return;
            }
            if state.pausing
                || state.stats.last_error.is_some()
                || (!state.stats.queued_flush && !state.stats.queued_compaction)
            {
                continue;
            }
            // Pending recovery flush must precede compaction. Otherwise L0
            // stop prioritizes compaction over further SST installation.
            let prefer_compaction = pressure
                .as_ref()
                .is_ok_and(|p| !p.pending && p.l0 >= db.options.l0_stop_trigger);
            let task = if state.stats.queued_compaction
                && (prefer_compaction || !state.stats.queued_flush)
            {
                state.stats.queued_compaction = false;
                BackgroundTask::Compaction
            } else {
                state.stats.queued_flush = false;
                BackgroundTask::Flush
            };
            state.stats.running = Some(task);
            task
        };
        let result = pressure.and_then(|pressure| {
            control.check_cancel()?;
            match task {
                BackgroundTask::Flush => {
                    db.flush_controlled(Some(control))?;
                    // Если job начат с recovered previous WAL, установим и
                    // mutable поколение: hard-pressure waiter получает барьер.
                    if pressure.pending && !control.cancelled.load(Ordering::Acquire) {
                        db.flush_controlled(Some(control))?;
                    }
                    Ok(true)
                }
                BackgroundTask::Compaction => {
                    // Pending WAL мог быть восстановлен, либо ручной flush
                    // завершился ошибкой. Не начинаем compaction до flush.
                    if pressure.pending {
                        control.request(true, true);
                        return Ok(false);
                    }
                    let installed = db.compact_once_controlled(None, None, false, Some(control))?;
                    if installed && control.check_cancel().is_ok() {
                        let failure = match db.cleanup_obsolete_controlled(Some(control)) {
                            Ok(report) if !report.failed.is_empty() => {
                                Some(report.failed.join("; "))
                            }
                            Err(Error::Busy { reason }) if reason == CANCELLED => None,
                            Err(error) => Some(error.to_string()),
                            _ => None,
                        };
                        if let Some(reason) = failure {
                            let mut state = control.lock();
                            state.stats.cleanup_failures =
                                state.stats.cleanup_failures.saturating_add(1);
                            state.stats.last_cleanup_error = Some(reason);
                        }
                    }
                    Ok(installed)
                }
            }
        });
        let mut state = control.lock();
        state.stats.running = None;
        match result {
            Ok(work) => match task {
                BackgroundTask::Flush => {
                    state.stats.completed_flushes = state.stats.completed_flushes.saturating_add(1);
                    if !state.pausing && !state.stats.stopped {
                        state.stats.queued_compaction = true;
                    }
                }
                BackgroundTask::Compaction if work => {
                    state.stats.completed_compactions =
                        state.stats.completed_compactions.saturating_add(1);
                    if !state.pausing && !state.stats.stopped {
                        state.stats.queued_compaction = true;
                    }
                }
                _ => {}
            },
            Err(Error::Busy { reason }) if reason == CANCELLED => {
                state.stats.cancelled_tasks = state.stats.cancelled_tasks.saturating_add(1);
            }
            Err(error) => {
                state.stats.failures = state.stats.failures.saturating_add(1);
                state.stats.last_error = Some(error.to_string());
                Control::cancel_queued(&mut state);
            }
        }
        control.changed.notify_all();
        drop(state);
        drop(gate);
    }
}
