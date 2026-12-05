use super::{NUM_CHUNKS, PLOT_SECTIONS, PLOT_WIDTH, Plot};
use anyhow::{Context, Result, anyhow};
use mchprs_save_data::plot_data::{PlotData, Tps, WorldSendRate};
use once_cell::sync::Lazy;
use std::path::Path;
use std::time::Duration;

pub fn sleep_time_for_tps(tps: Tps) -> Duration {
    match tps {
        Tps::Limited(tps) => {
            if tps > 10 {
                Duration::from_micros(1_000_000 / tps as u64)
            } else {
                Duration::from_millis(50)
            }
        }
        Tps::Unlimited => Duration::ZERO,
    }
}

pub fn load_plot(path: impl AsRef<Path>) -> Result<PlotData<PLOT_SECTIONS>> {
    let path = path.as_ref();
    super::git::recover_pending(path).context("Recovering interrupted plot Git checkout")?;
    if path.exists() {
        read_plot(path)
    } else {
        Ok(EMPTY_PLOT.as_ref().map_err(|error| anyhow!("{}", error))?.clone())
    }
}

fn read_plot(path: &Path) -> Result<PlotData<PLOT_SECTIONS>> {
    PlotData::load_with_chunk_count(path, true, Some(NUM_CHUNKS)).with_context(|| format!("error loading {}", path.display()))
}

pub fn empty_plot() -> PlotData<PLOT_SECTIONS> {
    EMPTY_PLOT.as_ref().expect("failed to read template plot").clone()
}

static EMPTY_PLOT: Lazy<Result<PlotData<PLOT_SECTIONS>, String>> = Lazy::new(|| {
    let template_path = Path::new("./world/plots/pTEMPLATE");
    if template_path.exists() {
        read_plot(template_path)
            .map(|mut plot| {
                plot.tps = Tps::Limited(crate::config::CONFIG.default_tps);
                plot
            })
            .map_err(|error| format!("failed to read template plot: {}", error))
    } else {
        let mut chunk_data = Vec::with_capacity(NUM_CHUNKS);
        for chunk_x in 0..PLOT_WIDTH {
            for chunk_z in 0..PLOT_WIDTH {
                chunk_data.push(Plot::generate_chunk(8, chunk_x, chunk_z).save());
            }
        }
        Ok(PlotData {
            tps: Tps::Limited(crate::config::CONFIG.default_tps),
            world_send_rate: WorldSendRate::default(),
            chunk_data,
            pending_ticks: Vec::new(),
            piston_state: Default::default(),
            piston_animation: Default::default(),
        })
    }
});

/// Upgrade every live plot save and the optional template while the server is stopped.
pub fn upgrade_plot_heights(plots: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in plots.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let coordinates = name.strip_prefix('p').and_then(|s| s.split_once(','));
        if name == "pTEMPLATE" || coordinates.is_some_and(|(x, z)| x.parse::<i32>().is_ok() && z.parse::<i32>().is_ok()) {
            read_plot(&entry.path())?;
            PlotData::load_with_chunk_count(entry.path(), false, Some(NUM_CHUNKS))?;
            count += 1;
        }
    }
    Ok(count)
}
