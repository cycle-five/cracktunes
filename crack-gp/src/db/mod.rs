pub mod gp;
pub mod stats;

pub use gp::{
    gp_mark_finished, gp_touch_live, GpGameRow, GpOutcome, GpPlayerRow, GpRoundRow, GpSaved,
    GpTrackRow,
};
