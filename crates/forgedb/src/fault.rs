//! Test-only fault injection on actual database write/sync/rename paths.
//! Never selected by production environment variables.
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Op {
    Write,
    Sync,
    Rename,
    DirectorySync,
    Remove,
    Truncate,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Action {
    Fail(ErrorKind),
    PartialThenFail(usize, ErrorKind),
    ExitAfter,
}

#[derive(Debug)]
pub(crate) struct Rule {
    pub op: Op,
    pub prefix: String,
    pub skip: usize,
    pub action: Action,
}

#[derive(Debug, Default)]
pub(crate) struct Faults(Mutex<Option<Rule>>);

impl Faults {
    pub(crate) fn arm(&self, op: Op, prefix: &str, skip: usize, action: Action) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Rule {
            op,
            prefix: prefix.into(),
            skip,
            action,
        });
    }

    fn take(&self, op: Op, path: &Path) -> Option<Action> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rule = guard.as_mut()?;
        if rule.op != op
            || !path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .starts_with(&rule.prefix)
        {
            return None;
        }
        if rule.skip > 0 {
            rule.skip -= 1;
            return None;
        }
        let action = rule.action;
        if let Action::PartialThenFail(_, kind) = action {
            rule.action = Action::Fail(kind);
        } else {
            *guard = None;
        }
        Some(action)
    }

    pub(crate) fn io<T>(
        &self,
        op: Op,
        path: &Path,
        operation: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        match self.take(op, path) {
            Some(Action::Fail(kind) | Action::PartialThenFail(_, kind)) => {
                Err(io::Error::new(kind, "injected I/O failure"))
            }
            Some(Action::ExitAfter) => {
                operation()?;
                std::process::exit(91);
            }
            None => operation(),
        }
    }

    pub(crate) fn write(
        &self,
        path: &Path,
        file: &mut impl Write,
        bytes: &[u8],
    ) -> io::Result<usize> {
        match self.take(Op::Write, path) {
            Some(Action::PartialThenFail(n, _)) => file.write(&bytes[..n.min(bytes.len())]),
            Some(Action::Fail(kind)) => Err(io::Error::new(kind, "injected write failure")),
            Some(Action::ExitAfter) => {
                file.write_all(bytes)?;
                std::process::exit(91);
            }
            None => file.write(bytes),
        }
    }

    pub(crate) fn fs<T>(
        &self,
        op: Op,
        path: &Path,
        operation: impl FnOnce() -> forgedb_core::Result<T>,
    ) -> forgedb_core::Result<T> {
        match self.take(op, path) {
            Some(Action::Fail(kind) | Action::PartialThenFail(_, kind)) => {
                Err(forgedb_core::Error::io(
                    "injected_fs",
                    Some(path.to_path_buf()),
                    io::Error::new(kind, "injected FS failure"),
                ))
            }
            Some(Action::ExitAfter) => {
                operation()?;
                std::process::exit(91);
            }
            None => operation(),
        }
    }
}
