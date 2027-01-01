pub(crate) mod bootstrap;
pub(crate) mod starter_line;
pub(crate) mod byproduct_sink;
pub(crate) mod lab_spoilage_sink;
pub(crate) mod bots;
mod character;
mod chemical_manifold;
mod chemical_network;
pub(crate) mod defense;
pub(crate) mod demolish;
pub(crate) mod district;
mod direct_feed;
mod district_plan;
pub(crate) mod electrify;
pub(crate) mod evolution;
pub(crate) mod fluid_step;
pub(crate) mod gas_sink;
mod mall;
mod meters;
pub(crate) mod hooks;
pub(crate) mod placement;
pub(crate) mod plan_run;
pub(crate) mod planning;
pub(crate) mod research_projection;
pub(crate) mod power;
mod power_site;
mod lightning_storage;
pub mod lane_feed;
pub mod lane_link;
pub mod lane_measure;
mod lane_refeed;
pub mod lane_selection;
mod mining_crossing;
mod mining_rail;
pub(crate) mod rail_supply;
pub(crate) mod recycler_repair;
mod retrofits;
mod repair;
mod producer_repair;
pub(crate) mod terrain;
pub use crate::world::journal;
pub mod mining_exec;
pub mod mining_step;
pub mod plan_supply;
pub(crate) mod mining;

use crate::core::{Bridge, FactorioBridge, Settings};
use crate::logistics::LogisticsContext;
use crate::perception::{EventWatcher, PerceptionEngine};
use crate::rules::surface_ctx::state_root_from_file;
use crate::world::WorldStore;
use std::sync::{Arc, RwLock};

pub struct Runtime {
    pub logistics: LogisticsContext,
    pub watcher: Arc<EventWatcher>,
    pub(crate) agent_mode: bool,
}

impl Runtime {
    pub fn new(settings: Settings) -> Self {
        Self::create(settings, false)
    }

    pub(crate) fn create(settings: Settings, agent_mode: bool) -> Self {
        let bridge: Arc<dyn Bridge> = Arc::new(FactorioBridge::new(settings.rcon.clone()));
        let watch = Arc::new(FactorioBridge::new(settings.rcon.clone()));
        let watcher = Arc::new(EventWatcher::new(watch, settings.watch.clone()));
        let store = WorldStore::new(&state_root_from_file(&settings.state_file), &settings.surface);
        let settings = Arc::new(RwLock::new(settings));
        let perception = Arc::new(PerceptionEngine::new(settings.clone(), bridge, None, None));
        let logistics = LogisticsContext::new(settings, perception, Some(store), None, None);
        if agent_mode { watcher.start(); }
        Self { logistics, watcher, agent_mode }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.watcher.stop();
    }
}
pub mod site_plan;
