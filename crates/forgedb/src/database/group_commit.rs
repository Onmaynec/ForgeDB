//! Bounded caller-led grouping of overlapping Sync writes.
//! No maintenance thread, no asynchronous acknowledgement, no new WAL format.

use super::*;
use std::collections::VecDeque;
use std::sync::{Condvar, mpsc};
use std::time::Duration;

/// Настройки opt-in группового WAL commit.
#[derive(Clone, Copy, Debug)]
pub struct GroupCommitOptions {
    pub max_requests: usize,
    pub max_bytes: usize,
    pub max_delay: Duration,
}

impl Default for GroupCommitOptions {
    fn default() -> Self {
        Self {
            max_requests: 32,
            max_bytes: 1024 * 1024,
            max_delay: Duration::from_micros(100),
        }
    }
}

/// Настройки конвейера Sync-записей. Здесь нет асинхронных подтверждений.
#[derive(Clone, Copy, Debug)]
pub struct WritePipelineOptions {
    /// Верхняя граница одной группы и следующей очереди.
    pub group: GroupCommitOptions,
    /// Число неизменяемых таблиц внутри одного WAL, от 0 до 8.
    pub immutable_memtables: usize,
    /// Вернуть ResourceLimit до приёма в переполненную очередь.
    /// При false сохраняется прямой путь через общий write gate.
    pub reject_on_full: bool,
}

impl Default for WritePipelineOptions {
    fn default() -> Self {
        Self {
            group: GroupCommitOptions::default(),
            immutable_memtables: 2,
            reject_on_full: true,
        }
    }
}

/// Счётчики только объединённых успешно записанных WAL batches.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GroupCommitStats {
    pub groups: u64,
    pub grouped_requests: u64,
    pub avoided_syncs: u64,
    pub bypassed_requests: u64,
    pub queued_requests: usize,
    pub queued_bytes: usize,
}

#[derive(Debug)]
struct Request {
    batch: WriteBatch,
    reply: mpsc::Sender<Result<()>>,
}

#[derive(Debug, Default)]
struct Queue {
    requests: VecDeque<Request>,
    active: bool,
    previous_size: usize,
    overlap: bool,
    bytes: usize,
    stats: GroupCommitStats,
}

/// All callers wait for their own result. A caller owns leadership only until
/// one bounded group finishes; the next waiting caller can become leader.
#[derive(Debug)]
pub(super) struct GroupCommit {
    options: GroupCommitOptions,
    queue: Mutex<Queue>,
    changed: Condvar,
    arrivals: Condvar,
    adaptive: bool,
    reject_on_full: bool,
}

impl GroupCommit {
    pub(super) fn new(options: GroupCommitOptions) -> Result<Self> {
        if !(2..=1024).contains(&options.max_requests)
            || options.max_bytes == 0
            || options.max_delay > Duration::from_millis(10)
        {
            return Err(Error::invalid_argument(
                "group_commit",
                "max_requests: 2..1024, max_bytes > 0, max_delay <= 10 ms",
            ));
        }
        Ok(Self {
            options,
            queue: Mutex::new(Queue::default()),
            changed: Condvar::new(),
            arrivals: Condvar::new(),
            adaptive: false,
            reject_on_full: false,
        })
    }

    pub(super) fn pipeline(options: WritePipelineOptions) -> Result<Self> {
        let mut group = Self::new(options.group)?;
        group.adaptive = true;
        group.reject_on_full = options.reject_on_full;
        Ok(group)
    }

    pub(super) fn exceeds_queue_size(&self, bytes: usize) -> bool {
        self.reject_on_full && bytes > self.options.max_bytes
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn stats(&self) -> GroupCommitStats {
        let state = self.lock();
        GroupCommitStats {
            queued_requests: state.requests.len(),
            queued_bytes: state.bytes,
            ..state.stats
        }
    }

    pub(super) fn submit(&self, db: &StreamingDatabase, batch: WriteBatch) -> Result<()> {
        // Invalid requests must not poison valid neighbours.
        db.inner.ensure_open()?;
        batch.validate_against(&db.inner.options.limits()?)?;
        if batch.is_empty() {
            return Err(Error::invalid_argument(
                "batch",
                "batch не должен быть пустым",
            ));
        }
        let (tx, rx) = mpsc::channel();
        let mut state = self.lock();
        let bytes = batch.encoded_size();
        if state.requests.len() >= self.options.max_requests
            || bytes > self.options.max_bytes.saturating_sub(state.bytes)
        {
            if self.reject_on_full {
                let (resource, limit, observed) =
                    if state.requests.len() >= self.options.max_requests {
                        (
                            "group_commit_requests",
                            self.options.max_requests,
                            state.requests.len() + 1,
                        )
                    } else {
                        (
                            "group_commit_bytes",
                            self.options.max_bytes,
                            state.bytes.saturating_add(bytes),
                        )
                    };
                return Err(Error::ResourceLimit {
                    resource,
                    limit: limit as u64,
                    observed: observed as u64,
                });
            }
            state.stats.bypassed_requests = state.stats.bypassed_requests.saturating_add(1);
            drop(state);
            return db.write_direct(&batch, WriteOptions::sync());
        }
        state.bytes += bytes;
        state.requests.push_back(Request { batch, reply: tx });
        if state.active {
            state.overlap = true;
            self.arrivals.notify_one();
        }
        loop {
            match rx.try_recv() {
                Ok(result) => return result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(Error::InternalInvariant {
                        invariant: "I-GROUP-COMMIT-REPLY",
                        reason: "group leader потерял результат".into(),
                    });
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if !state.active && !state.requests.is_empty() {
                state.active = true;
                // While the previous group syncs, followers can validate and
                // enqueue the next group without acquiring the database gate.
                // No sleep for an isolated adaptive writer or a ready backlog.
                let target = if !self.adaptive {
                    self.options.max_requests
                } else if !state.overlap && state.requests.len() == 1 {
                    1
                } else {
                    // Grow with sustained concurrency. An underfilled group
                    // lowers the next target; a quiet queue skips waiting.
                    state
                        .previous_size
                        .saturating_mul(2)
                        .clamp(2, self.options.max_requests)
                };
                let (mut pending, _) = self
                    .arrivals
                    .wait_timeout_while(state, self.options.max_delay, |q| {
                        q.requests.len() < target && q.bytes < self.options.max_bytes
                    })
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pending.previous_size = pending.requests.len();
                pending.overlap = false;
                let leader = Leader(self);
                let requests = std::mem::take(&mut pending.requests);
                pending.bytes = 0;
                drop(pending);
                self.execute(db, requests);
                drop(leader);
                state = self.lock();
            } else {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }

    fn execute(&self, db: &StreamingDatabase, requests: VecDeque<Request>) {
        if requests.len() > 1 {
            let combined = db.inner.options.limits().and_then(|limits| {
                let mut combined = WriteBatch::with_limits(limits);
                for request in &requests {
                    combined.append(&request.batch)?;
                }
                Ok(combined)
            });
            if let Ok(combined) = combined {
                match db.write_direct(&combined, WriteOptions::sync()) {
                    Ok(()) => {
                        let count = requests.len() as u64;
                        let mut state = self.lock();
                        state.stats.groups = state.stats.groups.saturating_add(1);
                        state.stats.grouped_requests =
                            state.stats.grouped_requests.saturating_add(count);
                        state.stats.avoided_syncs =
                            state.stats.avoided_syncs.saturating_add(count - 1);
                        drop(state);
                        for request in requests {
                            let _ = request.reply.send(Ok(()));
                        }
                        return;
                    }
                    // This exact limit is detected before WAL append. Individually
                    // retry when an aggregate cannot fit the current memtable.
                    Err(Error::ResourceLimit {
                        resource: "memtable_memory" | "shared_memtable_bytes",
                        ..
                    }) => {}
                    Err(error) => {
                        // Never retry an uncertain WAL write. All callers receive
                        // the same failure (I/O source reconstructed as needed).
                        for request in requests {
                            let _ = request.reply.send(Err(copy_error(&error)));
                        }
                        return;
                    }
                }
            }
        }
        for request in requests {
            let result = db.write_direct(&request.batch, WriteOptions::sync());
            let _ = request.reply.send(result);
        }
    }
}

struct Leader<'a>(&'a GroupCommit);
impl Drop for Leader<'_> {
    fn drop(&mut self) {
        self.0.lock().active = false;
        self.0.changed.notify_all();
    }
}

// Error has non-Clone std::io::Error; keep the original variant and OS code.
fn copy_error(error: &Error) -> Error {
    match error {
        Error::Io {
            operation,
            path,
            source,
        } => Error::io(
            operation,
            path.clone(),
            source.raw_os_error().map_or_else(
                || std::io::Error::new(source.kind(), source.to_string()),
                std::io::Error::from_raw_os_error,
            ),
        ),
        Error::Corruption {
            file,
            offset,
            component,
            reason,
        } => Error::Corruption {
            file: file.clone(),
            offset: *offset,
            component,
            reason: reason.clone(),
        },
        Error::UnsupportedFormat {
            component,
            found,
            minimum_supported,
            maximum_supported,
        } => Error::UnsupportedFormat {
            component,
            found: *found,
            minimum_supported: *minimum_supported,
            maximum_supported: *maximum_supported,
        },
        Error::InvalidArgument { field, reason } => Error::InvalidArgument {
            field,
            reason: reason.clone(),
        },
        Error::Busy { reason } => Error::Busy {
            reason: reason.clone(),
        },
        Error::Conflict { keys } => Error::Conflict { keys: keys.clone() },
        Error::ResourceLimit {
            resource,
            limit,
            observed,
        } => Error::ResourceLimit {
            resource,
            limit: *limit,
            observed: *observed,
        },
        Error::ReadOnly => Error::ReadOnly,
        Error::Closed => Error::Closed,
        Error::BackgroundFailure { component, reason } => Error::BackgroundFailure {
            component,
            reason: reason.clone(),
        },
        Error::InternalInvariant { invariant, reason } => Error::InternalInvariant {
            invariant,
            reason: reason.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fault::{Action, Faults, Op};

    #[test]
    fn aggregate_memtable_limit_falls_back_to_individual_writes() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("forgedb-group-limit-{}", DatabaseId::random()));
        let options = Options {
            memtable_size: 1024,
            ..Options::default()
        };
        let db = StreamingDatabase::open(&path, options.clone())?;
        let group = GroupCommit::new(GroupCommitOptions::default())?;
        let mut requests = VecDeque::new();
        let mut replies = Vec::new();
        for key in [b"a", b"b", b"c"] {
            let mut batch = WriteBatch::new();
            batch.put(key, vec![4; 600])?;
            let (reply, rx) = mpsc::channel();
            requests.push_back(Request { batch, reply });
            replies.push(rx);
        }
        group.execute(&db, requests);
        for reply in replies {
            assert!(matches!(reply.try_recv(), Ok(Ok(()))));
        }
        assert_eq!(group.stats().groups, 0);
        db.close()?;
        drop(db);
        let db = StreamingDatabase::open(&path, options)?;
        for key in [b"a", b"b", b"c"] {
            assert_eq!(db.get(key)?, Some(vec![4; 600]));
        }
        db.close()?;
        drop(db);
        std::fs::remove_dir_all(&path)
            .map_err(|e| Error::io("remove_group_limit_test", Some(path), e))
    }

    #[test]
    fn group_sync_failure_is_atomic_and_never_retried() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("forgedb-group-fault-{}", DatabaseId::random()));
        let faults = Arc::new(Faults::default());
        let settings = Options::default();
        let db = StreamingDatabase::from_test_inner(StorageEngine::open_with_filesystem(
            &path,
            settings.clone(),
            ManagedFs(None, Some(Arc::clone(&faults))),
        )?);
        let group = GroupCommit::new(GroupCommitOptions::default())?;
        type TestGroup = (VecDeque<Request>, Vec<mpsc::Receiver<Result<()>>>);
        let make_group = || -> Result<TestGroup> {
            let mut requests = VecDeque::new();
            let mut replies = Vec::new();
            for key in [b"a", b"b", b"c"] {
                let mut batch = WriteBatch::new();
                batch.put(key, b"value")?;
                let (reply, rx) = mpsc::channel();
                requests.push_back(Request { batch, reply });
                replies.push(rx);
            }
            Ok((requests, replies))
        };
        // First successful group consumes precisely one WAL sync: skip one,
        // then the next Sync fails. This also checks shared acknowledgement.
        faults.arm(Op::Sync, "WAL-", 1, Action::Fail(ErrorKind::Other));
        let (requests, replies) = make_group()?;
        group.execute(&db, requests);
        for reply in replies {
            assert!(matches!(reply.try_recv(), Ok(Ok(()))));
        }
        assert_eq!(group.stats().avoided_syncs, 2);
        let mut requests = VecDeque::new();
        let mut replies = Vec::new();
        for key in [b"x", b"y", b"z"] {
            let mut batch = WriteBatch::new();
            batch.put(key, b"unconfirmed")?;
            let (reply, rx) = mpsc::channel();
            requests.push_back(Request { batch, reply });
            replies.push(rx);
        }
        group.execute(&db, requests);
        for reply in replies {
            assert!(matches!(reply.try_recv(), Ok(Err(Error::Io { .. }))));
        }
        for key in [b"x", b"y", b"z"] {
            assert_eq!(db.get(key)?, None);
        }
        assert!(matches!(
            db.put(b"blocked", b"value", WriteOptions::sync()),
            Err(Error::BackgroundFailure { .. })
        ));
        drop(db);
        let db = StreamingDatabase::open(&path, settings)?;
        for key in [b"a", b"b", b"c"] {
            assert_eq!(db.get(key)?, Some(b"value".to_vec()));
        }
        let present = db.get(b"x")?.is_some();
        assert_eq!(db.get(b"y")?.is_some(), present);
        assert_eq!(db.get(b"z")?.is_some(), present);
        db.close()?;
        drop(db);
        std::fs::remove_dir_all(&path).map_err(|e| Error::io("remove_group_test", Some(path), e))
    }
}
