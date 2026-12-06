use forgedb_core::{Error, Limits, Result};

/// Конфигурация ForgeDB, проверяемая до открытия persisted-файлов.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Options {
    /// Создавать отсутствующий каталог базы при read-write открытии.
    pub create_if_missing: bool,
    /// Отклонять открытие уже существующей базы.
    pub error_if_exists: bool,
    /// Открывать базу без разрешения операций записи.
    pub read_only: bool,
    /// Максимальный размер user key в байтах.
    pub max_key_size: usize,
    /// Максимальный размер value в байтах.
    pub max_value_size: usize,
    /// Максимальный размер закодированного WriteBatch в байтах.
    pub max_batch_size: usize,
    /// Максимальное число операций в одном WriteBatch.
    pub max_batch_operations: usize,
    /// Максимальный объём mutable memtable до отклонения новых записей.
    pub memtable_size: usize,
    /// Мягкий порог WAL rotation в open_background; обычный open сохраняет прежнее поведение.
    pub wal_file_size: u64,
    /// Целевой размер SSTable.
    pub target_sst_size: u64,
    /// Целевой размер несжатого data block.
    pub data_block_size: usize,
    /// Интервал restart points для prefix compression.
    pub restart_interval: usize,
    /// Число бит Bloom filter на один ключ.
    pub bloom_bits_per_key: u16,
    /// Максимальный объём resident block cache в байтах при обычном open.
    /// При open_with_resources действует общий ResourceLimits::block_cache_bytes.
    pub block_cache_size: usize,
    /// Максимум resident SST handles в общем LRU GET, streaming scan и
    /// compaction input одного Database. Не глобальная FD квота процесса:
    /// начальная metadata validation, SST writes, WAL/MANIFEST/LOCK и другие
    /// именованные Column Families в budget не входят. При open_with_resources
    /// действует общий ResourceLimits::cached_sst_handles.
    pub table_cache_capacity: usize,
    /// Число уровней LSM.
    pub level_count: usize,
    /// Число L0-файлов, запускающее compaction.
    pub l0_compaction_trigger: usize,
    /// Число L0-файлов, замедляющее записи.
    pub l0_slowdown_trigger: usize,
    /// Число L0-файлов, останавливающее записи.
    pub l0_stop_trigger: usize,
    /// Целевой размер уровня 1.
    pub level1_target_size: u64,
    /// Множитель размера между уровнями.
    pub level_size_multiplier: u64,
    /// В open_background поддерживается только 1: одна immutable memtable и один maintenance slot.
    pub max_background_flushes: usize,
    /// В open_background поддерживается только 1: параллельные installations пока запрещены.
    pub max_background_compactions: usize,
    /// Максимальный объём данных одной compaction.
    pub max_compaction_bytes: u64,
    /// Legacy compatibility flag. Normal reads and compaction always verify CRC32C.
    pub verify_checksums: bool,
    /// Опция совместимости для дополнительных проверок; текущие mandatory checks всегда выполняются.
    pub paranoid_checks: bool,
}

/// Validated starting configurations, not automatic workload tuning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TuningProfile {
    LowMemory,
    ReadHeavy,
    WriteHeavy,
}

impl TuningProfile {
    /// Returns compatible local options and a shared governor configuration.
    /// The budgets describe engine-owned estimates, not process RSS or FD limits.
    pub fn configuration(self) -> Result<(Options, crate::ResourceLimits)> {
        const MIB: usize = 1024 * 1024;
        let (memtable, value, cache, target, compaction, handles, metadata, iterators) = match self
        {
            Self::LowMemory => (8, 4, 16, 8, 64, 32, 16, 24),
            Self::ReadHeavy => (32, 16, 512, 32, 256, 512, 128, 128),
            Self::WriteHeavy => (128, 64, 64, 64, 512, 128, 128, 256),
        };
        let options = Options {
            max_value_size: value * MIB,
            max_batch_size: memtable * MIB,
            memtable_size: memtable * MIB,
            block_cache_size: cache * MIB,
            table_cache_capacity: handles,
            target_sst_size: (target * MIB) as u64,
            wal_file_size: (memtable * MIB) as u64,
            max_compaction_bytes: (compaction * MIB) as u64,
            level1_target_size: (4 * target * MIB) as u64,
            ..Options::default()
        };
        let resources = crate::ResourceLimits {
            file_descriptors: handles + 32,
            cached_sst_handles: handles,
            reserved_descriptors: 8,
            memtable_bytes: 2 * memtable * MIB,
            block_cache_bytes: cache * MIB,
            table_metadata_bytes: metadata * MIB,
            iterator_bytes: iterators * MIB,
            maintenance_bytes: compaction * MIB,
        };
        options.validate_with_resources(&resources)?;
        Ok((options, resources))
    }
}

impl Options {
    /// Проверяет каждую опцию и межполевые инварианты без открытия файлов.
    pub fn validate(&self) -> Result<()> {
        self.limits()?.validate()?;
        require_non_zero_usize("memtable_size", self.memtable_size)?;
        require_non_zero_u64("wal_file_size", self.wal_file_size)?;
        require_non_zero_u64("target_sst_size", self.target_sst_size)?;
        require_range_usize(
            "data_block_size",
            self.data_block_size,
            1024,
            16 * 1024 * 1024,
        )?;
        require_non_zero_usize("restart_interval", self.restart_interval)?;
        if !(1..=64).contains(&self.bloom_bits_per_key) {
            return Err(Error::invalid_argument(
                "bloom_bits_per_key",
                "значение должно находиться в диапазоне 1..=64",
            ));
        }
        require_non_zero_usize("table_cache_capacity", self.table_cache_capacity)?;
        require_range_usize("level_count", self.level_count, 2, 64)?;
        require_non_zero_usize("l0_compaction_trigger", self.l0_compaction_trigger)?;
        if self.l0_slowdown_trigger < self.l0_compaction_trigger {
            return Err(Error::invalid_argument(
                "l0_slowdown_trigger",
                "значение должно быть не меньше l0_compaction_trigger",
            ));
        }
        if self.l0_stop_trigger < self.l0_slowdown_trigger {
            return Err(Error::invalid_argument(
                "l0_stop_trigger",
                "значение должно быть не меньше l0_slowdown_trigger",
            ));
        }
        require_non_zero_u64("level1_target_size", self.level1_target_size)?;
        if self.level_size_multiplier < 2 {
            return Err(Error::invalid_argument(
                "level_size_multiplier",
                "значение должно быть не меньше 2",
            ));
        }
        require_non_zero_usize("max_background_flushes", self.max_background_flushes)?;
        require_non_zero_usize(
            "max_background_compactions",
            self.max_background_compactions,
        )?;
        if self.max_compaction_bytes < self.target_sst_size {
            return Err(Error::invalid_argument(
                "max_compaction_bytes",
                "значение должно быть не меньше target_sst_size",
            ));
        }

        let mut level_target = self.level1_target_size;
        for _ in 1..self.level_count {
            level_target = level_target
                .checked_mul(self.level_size_multiplier)
                .ok_or_else(|| {
                    Error::invalid_argument(
                        "level_size_multiplier",
                        "рассчитанные размеры уровней переполняют u64",
                    )
                })?;
        }
        Ok(())
    }

    /// Optional strict admission check for a paired local and shared budget.
    /// Existing open_with_resources semantics remain unchanged.
    pub fn validate_with_resources(&self, resources: &crate::ResourceLimits) -> Result<()> {
        self.validate()?;
        resources.validate()?;
        if self.effective_max_value_size(self.max_key_size)? < self.max_value_size {
            return Err(Error::invalid_argument(
                "memtable_size/max_batch_size",
                "maximum key and value do not fit a fresh batch/memtable",
            ));
        }
        if resources.memtable_bytes < self.memtable_size.saturating_mul(2)
            || resources.maintenance_bytes < self.memtable_size
            || (resources.maintenance_bytes as u64) < self.max_compaction_bytes
        {
            return Err(Error::invalid_argument(
                "resource_limits",
                "require room for two memtables and one maintenance job",
            ));
        }
        if resources.iterator_bytes < self.memtable_size || resources.table_metadata_bytes == 0 {
            return Err(Error::invalid_argument(
                "resource_limits",
                "iterator and metadata budgets too small",
            ));
        }
        Ok(())
    }

    /// Conservative maximum value that fits a fresh memtable and the batch encoding for
    /// a key of this size. Existing small-memtable configurations remain valid;
    /// their per-write effective limit can be below max_value_size.
    pub fn effective_max_value_size(&self, key_size: usize) -> Result<usize> {
        self.validate()?;
        if key_size == 0 || key_size > self.max_key_size {
            return Err(Error::invalid_argument(
                "key_size",
                "outside configured key limits",
            ));
        }
        let key_charge = crate::mvcc_memtable::entry_charge(key_size, 0);
        let memory = self
            .memtable_size
            .checked_sub(key_charge)
            .ok_or(Error::ResourceLimit {
                resource: "memtable_memory",
                limit: self.memtable_size as u64,
                observed: key_charge as u64,
            })?;
        // WAL V1: two tag bytes and up to five bytes per length field.
        let batch = self
            .max_batch_size
            .saturating_sub(key_size.saturating_add(12));
        Ok(self.max_value_size.min(memory).min(batch))
    }

    /// Возвращает bounded core limits после проверки их согласованности.
    pub fn limits(&self) -> Result<Limits> {
        Limits::new(
            self.max_key_size,
            self.max_value_size,
            self.max_batch_size,
            self.max_batch_operations,
        )
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            create_if_missing: true,
            error_if_exists: false,
            read_only: false,
            max_key_size: 1024 * 1024,
            max_value_size: 64 * 1024 * 1024,
            max_batch_size: 128 * 1024 * 1024,
            max_batch_operations: 100_000,
            memtable_size: 66 * 1024 * 1024,
            wal_file_size: 64 * 1024 * 1024,
            target_sst_size: 64 * 1024 * 1024,
            data_block_size: 16 * 1024,
            restart_interval: 16,
            bloom_bits_per_key: 10,
            block_cache_size: 256 * 1024 * 1024,
            table_cache_capacity: 512,
            level_count: 7,
            l0_compaction_trigger: 4,
            l0_slowdown_trigger: 8,
            l0_stop_trigger: 12,
            level1_target_size: 256 * 1024 * 1024,
            level_size_multiplier: 10,
            max_background_flushes: 1,
            max_background_compactions: 1,
            max_compaction_bytes: 512 * 1024 * 1024,
            verify_checksums: true,
            paranoid_checks: false,
        }
    }
}

fn require_non_zero_usize(field: &'static str, value: usize) -> Result<()> {
    if value == 0 {
        return Err(Error::invalid_argument(
            field,
            "значение должно быть больше нуля",
        ));
    }
    Ok(())
}

fn require_non_zero_u64(field: &'static str, value: u64) -> Result<()> {
    if value == 0 {
        return Err(Error::invalid_argument(
            field,
            "значение должно быть больше нуля",
        ));
    }
    Ok(())
}

fn require_range_usize(
    field: &'static str,
    value: usize,
    minimum: usize,
    maximum: usize,
) -> Result<()> {
    if !(minimum..=maximum).contains(&value) {
        return Err(Error::invalid_argument(
            field,
            format!("значение должно находиться в диапазоне {minimum}..={maximum}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() -> Result<()> {
        Options::default().validate()
    }

    #[test]
    fn invalid_l0_threshold_order_is_rejected() {
        let options = Options {
            l0_slowdown_trigger: 3,
            ..Options::default()
        };
        assert!(options.validate().is_err());
    }

    #[test]
    fn overflowing_level_targets_are_rejected() {
        let options = Options {
            level_count: 64,
            level1_target_size: u64::MAX / 2,
            level_size_multiplier: 10,
            ..Options::default()
        };
        assert!(options.validate().is_err());
    }
}
