//! Журнал предзаписи ForgeDB: формат WAL V1, строгий replay и numbered generations.

mod bootstrap;
mod checksum;
mod codec;
mod coordinator;
mod log;
mod prepared;

pub use bootstrap::create_wal;
pub use codec::{WAL_FRAME_HEADER_SIZE, WAL_HEADER_SIZE, WalBatch, WalCodec, WalHeader};
pub use coordinator::{
    CoordinatorJournal, CoordinatorParticipant, CoordinatorPayload, CoordinatorRecord,
    CoordinatorReplay, MAX_COORDINATOR_JOURNAL_BYTES, create_coordinator_journal,
    open_coordinator_journal, replay_coordinator_bytes,
};
pub use log::{
    ReplaySummary, WAL_FILE_NAME, WAL_FILE_NUMBER, WalWriter, open_wal, open_wal_numbered,
    parse_wal_file_name, replay_wal, replay_wal_numbered, wal_file_name,
};
pub use prepared::{
    PREPARED_WAL_HEADER_SIZE, PreparedWalBatch, PreparedWalCodec, PreparedWalFrame,
    PreparedWalIdentity,
};
