//! [`EngineMetrics`] implementation for [`Engine`].

use crate::engine::EngineMetrics;
use crate::hprof_accessor::HprofAccessor;
use crate::runtime_warning::RuntimeWarning;

use super::Engine;

impl EngineMetrics for Engine {
    fn memory_used(&self) -> usize {
        self.memory_counter.current()
            + hprof_api::fxhashmap_memory_size::<u64, u64>(self.hfile.index.offset_capacity())
    }

    fn memory_budget(&self) -> u64 {
        self.memory_counter.budget()
    }

    fn skeleton_bytes(&self) -> usize {
        self.index_memory_size()
    }

    fn cache_bytes(&self) -> usize {
        self.object_cache.total_bytes()
    }

    fn indexing_ratio(&self) -> f64 {
        if self.hfile.stats.records_attempted == 0 {
            return 100.0;
        }
        self.hfile.stats.records_indexed as f64 / self.hfile.stats.records_attempted as f64 * 100.0
    }

    fn is_fully_indexed(&self) -> bool {
        self.hfile.stats.warnings.is_empty()
            && (self.hfile.stats.records_attempted == 0
                || self.hfile.stats.records_indexed >= self.hfile.stats.records_attempted)
    }

    fn warnings(&self) -> &[String] {
        &self.hfile.stats.warnings
    }

    fn runtime_warnings(&self) -> Vec<RuntimeWarning> {
        self.runtime_warnings.snapshot()
    }

    fn runtime_warning_seq(&self) -> u64 {
        self.runtime_warnings.seq()
    }

    fn runtime_warnings_suppressed(&self) -> u64 {
        self.runtime_warnings.suppressed()
    }
}
