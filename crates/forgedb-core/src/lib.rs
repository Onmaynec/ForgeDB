//! Storage-neutral примитивы ForgeDB.
//!
//! Crate содержит модель ошибок, bounded limits, идентификаторы, sequence numbers,
//! internal keys и атомарный `WriteBatch`. Он не зависит от файловой системы,
//! WAL или публичной orchestration базы.

mod batch;
mod checksum;
mod error;
mod ids;
mod internal_key;
mod limits;
mod range_tombstone;
mod sha256;

pub use batch::{BatchOperation, WriteBatch};
pub use checksum::{crc32c, extend_crc32c};
pub use error::{Error, Result};
pub use ids::{ColumnFamilyId, DatabaseId, SequenceNumber, ValueType};
pub use internal_key::{InternalKey, InternalKeyCodec, InternalKeyComparator};
pub use limits::Limits;
pub use range_tombstone::{RangeTombstone, RangeTombstoneBlock};
pub use sha256::Sha256;
