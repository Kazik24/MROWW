//! Migrate supported plot formats using frozen historical layouts.
//! Validate converted data before saving, and keep a backup of the original.

use super::{LEGACY_PLOT_SECTIONS, PLOT_SECTIONS, PlotData, PlotLoadError};
use bincode::Options;

pub mod legacy_1_18;
pub mod legacy_1_21_5;

pub(super) fn decode(version: u32, payload: &[u8]) -> Result<PlotData<PLOT_SECTIONS>, PlotLoadError> {
    let decoder = bincode::DefaultOptions::new().with_fixint_encoding().reject_trailing_bytes();
    let data: PlotData<LEGACY_PLOT_SECTIONS> = match version {
        5 => decoder.deserialize(payload)?,
        4 => {
            #[derive(serde::Deserialize)]
            struct PlotV4 {
                tps: super::Tps,
                world_send_rate: super::WorldSendRate,
                chunk_data: Vec<super::ChunkData<LEGACY_PLOT_SECTIONS>>,
                pending_ticks: Vec<mchprs_world::TickEntry>,
                piston_state: mchprs_world::PistonState,
            }
            let old: PlotV4 = decoder.deserialize(payload)?;
            PlotData {
                tps: old.tps,
                world_send_rate: old.world_send_rate,
                chunk_data: old.chunk_data,
                pending_ticks: old.pending_ticks,
                piston_state: old.piston_state,
                piston_animation: Default::default(),
            }
        }
        3 => legacy_1_21_5::decode(payload)?,
        1 => legacy_1_18::decode(payload)?,
        0 => legacy_1_18::decode_v0(payload)?,
        _ => return Err(PlotLoadError::ConversionUnavailable(version)),
    };
    data.validate()?;
    Ok(data.into())
}
