const MAX_RENDERED_PAYLOAD_BUDGET: usize = 16 * 1024 * 1024;
/// Text bytes of the records one window holds, whatever the viewport: a
/// window fills the viewport first and the rest only saves loads while
/// scrolling.
const RECORD_WINDOW_BUDGET: usize = 16 * 1024 * 1024;
const MIN_BUDGET: usize = 1024 * 1024;
/// Generous cache cost of one terminal cell of transcript content.
const BYTES_PER_CELL: usize = 16;
/// Screens of content the rendered-row cache keeps around the viewport.
const RENDERED_SCREENS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptMemoryBudget {
    /// Text bytes of the records the record window holds, beyond the records
    /// it needs to fill the viewport.
    pub(crate) record_window: usize,
    /// Bytes of rendered rows the projection caches.
    pub(crate) rendered_rows: usize,
}

impl TranscriptMemoryBudget {
    /// Budgets that stop memory growing with the session. The rendered rows
    /// keep a fixed number of screens of content around a `width` by `rows`
    /// viewport.
    pub(crate) fn for_viewport(width: u16, rows: u16) -> Self {
        let screen = usize::from(width.max(1))
            .saturating_mul(usize::from(rows.max(1)))
            .saturating_mul(BYTES_PER_CELL);
        Self {
            record_window: RECORD_WINDOW_BUDGET,
            rendered_rows: screen
                .saturating_mul(RENDERED_SCREENS)
                .clamp(MIN_BUDGET, MAX_RENDERED_PAYLOAD_BUDGET),
        }
    }
}

impl Default for TranscriptMemoryBudget {
    /// The largest budgets, used until a viewport is known.
    fn default() -> Self {
        Self {
            record_window: RECORD_WINDOW_BUDGET,
            rendered_rows: MAX_RENDERED_PAYLOAD_BUDGET,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TranscriptMemorySnapshot {
    /// Blocks in memory: the window and the blocks outside it that may change.
    pub(crate) resident_blocks: usize,
    /// Resident blocks outside the window.
    pub(crate) offstage_blocks: usize,
    pub(crate) window_records: usize,
    pub(crate) resident_bytes: usize,
    pub(crate) record_window_budget_bytes: usize,
    pub(crate) rendered_budget_bytes: usize,
    pub(crate) layout_bytes: usize,
    pub(crate) height_index_bytes: usize,
    pub(crate) height_index_cache_bytes: usize,
    pub(crate) visible_rows_bytes: usize,
    pub(crate) full_rows_bytes: usize,
    pub(crate) pinned_rendered_bytes: usize,
    pub(crate) rendered_oversize_debt_bytes: usize,
    pub(crate) window_loads: u64,
    pub(crate) window_load_duration_us: u64,
}
